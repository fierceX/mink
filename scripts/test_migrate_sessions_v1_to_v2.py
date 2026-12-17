#!/usr/bin/env python3
"""Unit tests for scripts/migrate_sessions_v1_to_v2.py."""

from __future__ import annotations

import json
import os
import stat
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import migrate_sessions_v1_to_v2 as mig  # noqa: E402


def write_jsonl(path: Path, rows: list[dict], *, trailing_nl: bool = True) -> None:
    text = "\n".join(json.dumps(r, ensure_ascii=False, separators=(",", ":")) for r in rows)
    if trailing_nl and rows:
        text += "\n"
    path.write_text(text, encoding="utf-8")


class MigrateV1ToV2Tests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)

    def tearDown(self) -> None:
        for dirpath, dirnames, filenames in os.walk(self.root):
            for name in dirnames + filenames:
                p = Path(dirpath) / name
                if not p.is_symlink():
                    try:
                        p.chmod(0o700 if p.is_dir() else 0o600)
                    except OSError:
                        pass
        self._tmp.cleanup()

    def make_v1_session(self, rel: str = "sess1") -> Path:
        sdir = self.root / rel
        sdir.mkdir(parents=True, exist_ok=True)
        (sdir / "session.json").write_text(
            json.dumps({"id": sdir.name, "cwd": "/tmp", "created_at": "2026-01-01T00:00:00Z"}),
            encoding="utf-8",
        )
        (sdir / "session-format.json").write_text(
            json.dumps({"version": 1, "required_features": []}),
            encoding="utf-8",
        )
        return sdir

    def test_unicode_line_separators_not_split(self) -> None:
        sdir = self.make_v1_session("u2028")
        write_jsonl(
            sdir / "conversation.jsonl",
            [
                {"role": "user", "content": "line1\u2028line2\u2029para\u0085nel"},
                {"role": "assistant", "content": "ok\u2028done"},
            ],
        )
        write_jsonl(
            sdir / "turns.jsonl",
            [{"turn_id": "t1", "start_seq": 0, "end_seq": 2, "preview": "x\u2028y"}],
        )
        res = mig.migrate_session(sdir, apply=True, backup_root=None, strip_unknown_compaction=False)
        self.assertEqual(res.status, "upgraded", res.detail)
        self.assertEqual(res.turns_backfilled, 1)

    def test_input_id_with_internal_true_classifies_as_human(self) -> None:
        sdir = self.make_v1_session("internal-human")
        write_jsonl(
            sdir / "conversation.jsonl",
            [
                {"role": "user", "content": "first"},
                {"role": "assistant", "content": "a1"},
                {
                    "role": "user",
                    "content": "second",
                    "internal": True,
                    "_mink": {"input_id": "in_1", "guidance": False},
                },
            ],
        )
        res = mig.migrate_session(sdir, apply=True, backup_root=None, strip_unknown_compaction=False)
        self.assertEqual(res.status, "upgraded", res.detail)
        rows = [json.loads(line) for line in (sdir / "conversation.jsonl").read_text("utf-8").splitlines()]
        self.assertEqual(rows[2]["_mink"]["turn_seq"], 2)
        self.assertEqual(rows[2]["_mink"]["step_seq"], 0)

    def test_compaction_state_allows_trailing_open_tool_use_and_rejects_bad_schema(self) -> None:
        sdir = self.make_v1_session("ctx-open")
        write_jsonl(
            sdir / "conversation.jsonl",
            [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "done"},
                {"role": "user", "content": "next"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_1", "name": "Read", "input": {}}]},
            ],
        )
        (sdir / "context-state.json").write_text(
            json.dumps({"active_start": 2, "summary": "earlier"}),
            encoding="utf-8",
        )
        res = mig.migrate_session(sdir, apply=False, backup_root=None, strip_unknown_compaction=False)
        self.assertEqual(res.status, "would_upgrade", res.detail)

        # Missing active_start or summary must fail.
        for bad in (
            {"summary": "missing active_start"},
            {"active_start": 0},
            {"active_start": 0, "summary": "s", "omitted_ranges": [{"start": 1, "end": 99}]},
        ):
            (sdir / "context-state.json").write_text(json.dumps(bad), encoding="utf-8")
            bad_res = mig.migrate_session(sdir, apply=False, backup_root=None, strip_unknown_compaction=False)
            self.assertEqual(bad_res.status, "error", bad)

        # Omitting only half of a tool pair must fail.
        sdir_split = self.make_v1_session("ctx-split")
        write_jsonl(
            sdir_split / "conversation.jsonl",
            [
                {"role": "user", "content": "u1"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "c1", "name": "Read", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c1", "content": "ok"}]},
                {"role": "assistant", "content": "a1"},
            ],
        )
        (sdir_split / "context-state.json").write_text(
            json.dumps({"active_start": 0, "summary": "", "omitted_ranges": [{"start": 1, "end": 2}]}),
            encoding="utf-8",
        )
        split_res = mig.migrate_session(
            sdir_split, apply=False, backup_root=None, strip_unknown_compaction=False
        )
        self.assertEqual(split_res.status, "error", split_res.detail)

    def test_non_object_mink_metadata_rejected(self) -> None:
        sdir = self.make_v1_session("bad-mink")
        write_jsonl(
            sdir / "conversation.jsonl",
            [{"role": "user", "content": "hi", "_mink": "corrupt"}],
        )
        res = mig.migrate_session(sdir, apply=False, backup_root=None, strip_unknown_compaction=False)
        self.assertEqual(res.status, "error")
        self.assertIn("non-object _mink", res.detail)

    def test_invalid_utf8_in_turns_does_not_abort_batch(self) -> None:
        bad = self.make_v1_session("01_bad_turns")
        write_jsonl(bad / "conversation.jsonl", [{"role": "user", "content": "hi"}])
        (bad / "turns.jsonl").write_bytes(b"\xff\xfe\xfd\n")

        good = self.make_v1_session("02_good")
        write_jsonl(good / "conversation.jsonl", [{"role": "user", "content": "hi"}])

        exit_code = mig.main([str(self.root), "--apply"])
        self.assertEqual(exit_code, 1)
        self.assertEqual(json.loads((good / "session-format.json").read_text("utf-8"))["version"], 2)
        self.assertEqual(json.loads((bad / "session-format.json").read_text("utf-8"))["version"], 1)

    def test_retry_preserves_original_backup_and_discovers_deepest_first(self) -> None:
        parent = self.make_v1_session("parent")
        write_jsonl(parent / "conversation.jsonl", [{"role": "user", "content": "p"}])
        child = self.make_v1_session("parent/subagents/sub_1")
        write_jsonl(child / "conversation.jsonl", [{"role": "user", "content": "c"}])

        discovered = mig.discover_session_dirs([self.root], include_subagents=True)
        self.assertEqual(discovered[0], child.resolve())
        self.assertEqual(discovered[1], parent.resolve())

        backup_dir = self.root / "backups"
        bdest = mig.unique_backup_dir(backup_dir, parent)
        bdest.mkdir(parents=True, exist_ok=True)
        (bdest / "conversation.jsonl").write_text("original-v1-backup\n", encoding="utf-8")

        res = mig.migrate_session(parent, apply=True, backup_root=backup_dir, strip_unknown_compaction=False)
        self.assertEqual(res.status, "upgraded", res.detail)
        self.assertEqual((bdest / "conversation.jsonl").read_text("utf-8"), "original-v1-backup\n")

    def test_dry_run_works_on_read_only_lock_file(self) -> None:
        sdir = self.make_v1_session("ro-dry")
        write_jsonl(sdir / "conversation.jsonl", [{"role": "user", "content": "hi"}])
        lock = sdir / "session.lock"
        lock.write_text("", encoding="utf-8")
        lock.chmod(stat.S_IRUSR)
        res = mig.migrate_session(sdir, apply=False, backup_root=None, strip_unknown_compaction=False)
        self.assertEqual(res.status, "would_upgrade", res.detail)


if __name__ == "__main__":
    unittest.main()
