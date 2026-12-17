#!/usr/bin/env python3
"""Batch-upgrade Mink v1 (or unversioned legacy) session directories to v2.

Matches `mink-core` v2 invariants (`session/format.rs`, `session/compaction_cut.rs`,
`session/projection.rs`, `session/turns.rs`, `session/compaction/types.rs`,
`runtime/integrity.rs`):

1. Acquires the session advisory lock first (on Unix; fails closed on `--apply`
   if non-blocking locking is unavailable), then rejects symlinks/non-regular
   files via `O_NOFOLLOW | O_NONBLOCK` + `S_ISREG` and validates `session.json`,
   `session-format.json`, `todos.json`, `plan-transaction.json`, and
   `context-state.json`.
2. Recomputes deterministic `_mink.turn_seq` / `_mink.step_seq` addresses for
   `conversation.jsonl` (split strictly on `\n`) using the exact v2
   `MessageKind::classify` + FIFO `TurnAddressTracker` state machine.
3. Backfills `addressed_turn` on `turns.jsonl` records from physical ranges
   `(start_seq, end_seq]`.
4. Recurses into `subagents/` deepest-first by default (matching
   `runtime/integrity.rs`) so child subagent sessions upgrade before parents.
5. Atomically writes updated files with parent-directory fsync and stamps
   `session-format.json` v2 last.

Dry-run by default; pass `--apply` to modify files on disk.
"""

from __future__ import annotations

import argparse
import collections
import hashlib
import json
import os
import shutil
import stat
import sys
import tempfile
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

try:
    import fcntl
except ImportError:  # Windows
    fcntl = None  # type: ignore[assignment]

TARGET_FORMAT_VERSION = 2
EXPECTED_SUB_HEADERS = {
    "todos.json": 1,
    "plan-transaction.json": 1,
}
COMPACTION_STATE_ALLOWED_KEYS = frozenset(
    {
        "active_start",
        "summary",
        "omitted_ranges",
        "omitted_labels",
        "view_generation",
        "frozen_header",
    }
)
SENSITIVE_SESSION_FILES = (
    "session.json",
    "session-format.json",
    "conversation.jsonl",
    "turns.jsonl",
    "context-state.json",
    "todos.json",
    "plan-transaction.json",
)


def is_exact_int(val: Any) -> bool:
    """True for JSON integers, False for booleans (which subclass int in Python)."""
    return type(val) is int


def split_jsonl_lines(raw_text: str) -> tuple[list[str], bool]:
    """Split JSONL strictly on ASCII LF (`\\n`), preserving U+2028/U+2029/U+0085."""
    if not raw_text:
        return [], False
    ends_nl = raw_text.endswith("\n")
    body = raw_text[:-1] if ends_nl else raw_text
    return body.split("\n"), ends_nl


def read_regular_bytes(path: Path) -> bytes:
    """Open `path` with O_NOFOLLOW | O_NONBLOCK and verify S_ISREG before reading."""
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    fd = os.open(path, flags)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise OSError(f"not a regular file: {path.name}")
        chunks: list[bytes] = []
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                break
            chunks.append(chunk)
        return b"".join(chunks)
    finally:
        os.close(fd)


def fsync_dir(dir_path: Path) -> None:
    """Best-effort parent directory fsync after atomic rename/unlink."""
    if not hasattr(os, "O_RDONLY"):
        return
    try:
        fd = os.open(dir_path, os.O_RDONLY)
    except OSError:
        return
    try:
        try:
            os.fsync(fd)
        except OSError:
            pass
    finally:
        os.close(fd)


def classify_message(row: dict[str, Any]) -> str:
    """Mirror `session::compaction_cut::MessageKind::classify`."""
    role = row.get("role")
    if role == "assistant":
        return "assistant"
    if role == "user":
        meta = row.get("_mink")
        if not isinstance(meta, dict):
            meta = {}
        content = row.get("content")
        if isinstance(content, list) and any(
            isinstance(block, dict) and block.get("type") == "tool_result"
            for block in content
        ):
            return "tool_result"
        if (
            isinstance(meta.get("input_id"), str)
            and meta.get("guidance") is False
            and meta.get("internal") is not True
        ):
            return "human"
        if (
            row.get("internal") is True
            or "todo_state_kind" in meta
            or "plan_transaction_id" in meta
        ):
            return "runtime"
        if meta.get("internal") is True:
            return "internal_turn"
        if meta.get("guidance") is True:
            return "guidance"
        return "human"
    return "other"


def opens_addressed_turn(row: dict[str, Any]) -> bool:
    """Mirror `session::projection::opens_addressed_turn`."""
    if classify_message(row) != "human":
        return False
    content = row.get("content")
    if isinstance(content, str):
        return len(content) > 0
    if isinstance(content, list):
        return len(content) > 0
    return False


class TurnAddressTracker:
    """Mirror `session::projection::TurnAddressTracker`."""

    def __init__(self) -> None:
        self.current_turn: int = 0
        self.next_step: int = 0
        self.pending_tool_ids: dict[str, collections.deque[tuple[int, int]]] = {}

    def _match_pending_tool_result(self, msg: dict[str, Any]) -> tuple[int, int] | None:
        blocks = msg.get("content")
        if not isinstance(blocks, list):
            return None
        for block in blocks:
            if not isinstance(block, dict):
                continue
            if block.get("type") == "tool_result":
                tool_use_id = block.get("tool_use_id")
                if isinstance(tool_use_id, str):
                    pending = self.pending_tool_ids.get(tool_use_id)
                    if pending:
                        return pending[0]
        return None

    def _record_tool_blocks(self, msg: dict[str, Any], addr: tuple[int, int]) -> None:
        blocks = msg.get("content")
        if not isinstance(blocks, list):
            return
        for block in blocks:
            if not isinstance(block, dict):
                continue
            btype = block.get("type")
            if btype == "tool_use":
                tool_id = block.get("id")
                if isinstance(tool_id, str) and tool_id:
                    self.pending_tool_ids.setdefault(tool_id, collections.deque()).append(addr)
            elif btype == "tool_result":
                tool_id = block.get("tool_use_id")
                if isinstance(tool_id, str) and tool_id:
                    pending = self.pending_tool_ids.get(tool_id)
                    if pending:
                        pending.popleft()
                        if not pending:
                            del self.pending_tool_ids[tool_id]

    def allocate(self, msg: dict[str, Any]) -> tuple[int, int]:
        if opens_addressed_turn(msg):
            self.current_turn += 1
            self.next_step = 1
            addr = (self.current_turn, 0)
        else:
            paired = self._match_pending_tool_result(msg)
            if paired is not None:
                addr = paired
            else:
                step = self.next_step
                self.next_step += 1
                addr = (self.current_turn, step)
        self._record_tool_blocks(msg, addr)
        return addr

    def stamp_message(self, msg: dict[str, Any]) -> tuple[tuple[int, int], bool]:
        addr = self.allocate(msg)
        meta = msg.get("_mink")
        changed = False
        if not isinstance(meta, dict):
            meta = {}
            msg["_mink"] = meta
            changed = True
        if not is_exact_int(meta.get("turn_seq")) or meta.get("turn_seq") != addr[0]:
            meta["turn_seq"] = addr[0]
            changed = True
        if not is_exact_int(meta.get("step_seq")) or meta.get("step_seq") != addr[1]:
            meta["step_seq"] = addr[1]
            changed = True
        return addr, changed


def check_tool_exchanges(
    messages: list[dict[str, Any]], *, allow_trailing_open: bool
) -> str | None:
    """Mirror `session::exchange::Exchanges` FIFO validation."""
    pending: dict[str, int] = {}
    for idx, msg in enumerate(messages):
        content = msg.get("content")
        if not isinstance(content, list):
            continue
        for block in content:
            if not isinstance(block, dict):
                continue
            btype = block.get("type")
            if btype == "tool_use":
                tid = block.get("id")
                if not isinstance(tid, str) or not tid:
                    return f"tool_use without id at message {idx}"
                pending[tid] = pending.get(tid, 0) + 1
            elif btype == "tool_result":
                tid = block.get("tool_use_id")
                if not isinstance(tid, str) or not tid:
                    return f"tool_result without tool_use_id at message {idx}"
                count = pending.get(tid, 0)
                if count == 0:
                    return f"orphaned tool_result '{tid}' at message {idx}"
                if count == 1:
                    del pending[tid]
                else:
                    pending[tid] = count - 1
    if pending and not allow_trailing_open:
        sample = next(iter(pending))
        return f"unmatched tool_use '{sample}' ({len(pending)} id(s) open)"
    return None


def validate_compaction_state(
    ctx_obj: dict[str, Any], parsed_messages: list[dict[str, Any]]
) -> str | None:
    """Validate `CompactionState` schema, bounds, and projection tool pairing."""
    msg_count = len(parsed_messages)
    if "active_start" not in ctx_obj or not is_exact_int(ctx_obj["active_start"]):
        return "context-state.json missing integer active_start"
    active_start = ctx_obj["active_start"]
    if active_start < 0 or active_start > msg_count:
        return f"context-state.json active_start={active_start} out of range (len={msg_count})"

    if "summary" not in ctx_obj or not isinstance(ctx_obj["summary"], str):
        return "context-state.json missing string summary"

    omitted_ranges: list[tuple[int, int]] = []
    if "omitted_ranges" in ctx_obj:
        raw_ranges = ctx_obj["omitted_ranges"]
        if not isinstance(raw_ranges, list):
            return "context-state.json omitted_ranges must be a list"
        for idx, item in enumerate(raw_ranges):
            if not isinstance(item, dict):
                return f"context-state.json omitted_ranges[{idx}] must be an object"
            start = item.get("start")
            end = item.get("end")
            if not is_exact_int(start) or not is_exact_int(end):
                return f"context-state.json omitted_ranges[{idx}] bounds must be integers"
            if start < 0 or start >= end or end > msg_count:
                return (
                    f"context-state.json omitted_ranges[{idx}]=[{start},{end}) "
                    f"out of range (len={msg_count})"
                )
            omitted_ranges.append((start, end))

    if "omitted_labels" in ctx_obj:
        raw_labels = ctx_obj["omitted_labels"]
        if not isinstance(raw_labels, list):
            return "context-state.json omitted_labels must be a list"
        for idx, item in enumerate(raw_labels):
            if not isinstance(item, dict):
                return f"context-state.json omitted_labels[{idx}] must be an object"
            rng = item.get("range")
            label = item.get("label")
            if not isinstance(rng, dict) or not isinstance(label, str):
                return f"context-state.json omitted_labels[{idx}] invalid entry"
            start = rng.get("start")
            end = rng.get("end")
            if not is_exact_int(start) or not is_exact_int(end) or start < 0 or start >= end:
                return f"context-state.json omitted_labels[{idx}] has invalid range"

    if "view_generation" in ctx_obj:
        vg = ctx_obj["view_generation"]
        if not is_exact_int(vg) or vg < 0:
            return "context-state.json view_generation must be a non-negative integer"

    if "frozen_header" in ctx_obj and ctx_obj["frozen_header"] is not None:
        fh = ctx_obj["frozen_header"]
        if not isinstance(fh, dict):
            return "context-state.json frozen_header must be an object or null"
        gen = fh.get("generation")
        rendered = fh.get("rendered")
        if not is_exact_int(gen) or gen < 0 or not isinstance(rendered, str):
            return "context-state.json frozen_header invalid"

    # Mirror `integrity.rs` projection_split check (allowing trailing open tool_use
    # that init repairs before `compaction.validate_startup`).
    calls: dict[str, collections.deque[bool]] = {}
    for idx, msg in enumerate(parsed_messages):
        active = idx >= active_start and not any(s <= idx < e for s, e in omitted_ranges)
        content = msg.get("content")
        if not isinstance(content, list):
            continue
        for block in content:
            if not isinstance(block, dict):
                continue
            btype = block.get("type")
            if btype == "tool_use":
                tid = block.get("id")
                if isinstance(tid, str) and tid:
                    calls.setdefault(tid, collections.deque()).append(active)
            elif btype == "tool_result":
                tid = block.get("tool_use_id")
                if isinstance(tid, str) and tid:
                    queue = calls.get(tid)
                    if not queue:
                        return f"context-state.json projection has unmatched result '{tid}' at message {idx}"
                    if queue.popleft() != active:
                        return f"context-state.json projection splits tool pair '{tid}' at message {idx}"
                    if not queue:
                        del calls[tid]

    # Active tail after repair must satisfy tool exchange invariants; allow trailing
    # open tool_uses because core runs `repair_dangling_tool_uses` before `load_state`.
    tail_err = check_tool_exchanges(parsed_messages[active_start:], allow_trailing_open=True)
    if tail_err is not None:
        return f"context-state.json active tail has {tail_err}"
    return None


def atomic_write_bytes(path: Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=path.parent)
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp_path, path)
        fsync_dir(path.parent)
    except BaseException:
        tmp_path.unlink(missing_ok=True)
        raise


def read_format_header(path: Path) -> tuple[int | None, list[str], str | None]:
    try:
        raw = read_regular_bytes(path)
    except FileNotFoundError:
        return None, [], None
    except OSError as exc:
        return None, [], f"failed to read {path.name}: {exc}"
    try:
        data = json.loads(raw.decode("utf-8"))
    except Exception as exc:
        return None, [], f"invalid JSON in {path.name}: {exc}"
    if not isinstance(data, dict) or not is_exact_int(data.get("version")):
        return None, [], f"missing integer version in {path.name}"
    req = data.get("required_features", [])
    if not isinstance(req, list) or not all(isinstance(x, str) for x in req):
        return None, [], f"invalid required_features in {path.name}"
    return data["version"], req, None


def unique_backup_dir(backup_root: Path, session_dir: Path) -> Path:
    digest = hashlib.sha256(str(session_dir).encode("utf-8")).hexdigest()[:10]
    return backup_root / f"{session_dir.name}-{digest}"


@dataclass
class MigrationResult:
    session_dir: Path
    status: str  # "upgraded", "would_upgrade", "already_v2", "skipped", "error"
    detail: str = ""
    rows_restamped: int = 0
    turns_backfilled: int = 0
    warnings: list[str] = field(default_factory=list)


def discover_session_dirs(roots: list[Path], include_subagents: bool) -> list[Path]:
    found: set[Path] = set()
    for root in roots:
        if not root.exists():
            continue
        if (root / "session.json").is_file() and not (root / ".mink-initializing").exists():
            found.add(root.resolve())
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames[:] = [
                d
                for d in dirnames
                if (d == ".mink" or not d.startswith("."))
                and (include_subagents or d != "subagents")
            ]
            if ".mink-initializing" in filenames:
                continue
            if "session.json" in filenames:
                found.add(Path(dirpath).resolve())
    # Deepest-first so child subagents migrate before their parent session.
    return sorted(found, key=lambda p: (-len(p.parts), str(p)))


def migrate_session(
    session_dir: Path,
    *,
    apply: bool,
    backup_root: Path | None,
    strip_unknown_compaction: bool,
) -> MigrationResult:
    if (session_dir / ".mink-initializing").exists():
        return MigrationResult(session_dir, "skipped", "unpublished (.mink-initializing)")

    # Reject symlink on session.lock before opening it; fail closed if locking is unavailable.
    lock_file = None
    lock_path = session_dir / "session.lock"
    if lock_path.is_symlink():
        return MigrationResult(session_dir, "error", "refusing symlink: session.lock")

    if fcntl is None:
        if apply:
            return MigrationResult(
                session_dir,
                "error",
                "non-blocking session locking unavailable on this platform; refusing --apply",
            )
    elif apply or lock_path.exists():
        flags = (
            (os.O_RDWR | os.O_CREAT if apply else os.O_RDONLY)
            | getattr(os, "O_NOFOLLOW", 0)
            | getattr(os, "O_NONBLOCK", 0)
        )
        fd = None
        try:
            fd = os.open(lock_path, flags, 0o600)
            st = os.fstat(fd)
            if not stat.S_ISREG(st.st_mode):
                os.close(fd)
                return MigrationResult(session_dir, "error", "session.lock is not a regular file")
            lock_file = os.fdopen(fd, "r+b" if apply else "rb")
            fd = None
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            if lock_file:
                lock_file.close()
            return MigrationResult(session_dir, "skipped", "session is currently locked/active")
        except OSError as exc:
            if fd is not None:
                os.close(fd)
            if lock_file:
                lock_file.close()
            return MigrationResult(session_dir, "error", f"cannot lock session: {exc}")

    try:
        return _migrate_locked(
            session_dir,
            apply=apply,
            backup_root=backup_root,
            strip_unknown_compaction=strip_unknown_compaction,
        )
    finally:
        if lock_file is not None:
            try:
                if fcntl is not None:
                    fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)
            finally:
                lock_file.close()


def _migrate_locked(
    session_dir: Path,
    *,
    apply: bool,
    backup_root: Path | None,
    strip_unknown_compaction: bool,
) -> MigrationResult:
    warnings: list[str] = []

    if (session_dir / ".mink-initializing").exists():
        return MigrationResult(session_dir, "skipped", "unpublished (.mink-initializing)")

    # 1. Reject symlinks on core session files under lock.
    for fname in SENSITIVE_SESSION_FILES:
        fpath = session_dir / fname
        if fpath.is_symlink():
            return MigrationResult(session_dir, "error", f"refusing symlink: {fname}")

    # 2. Validate session.json
    meta_path = session_dir / "session.json"
    try:
        meta_raw = read_regular_bytes(meta_path)
        meta_obj = json.loads(meta_raw.decode("utf-8"))
    except FileNotFoundError:
        return MigrationResult(session_dir, "error", "missing session.json")
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        return MigrationResult(session_dir, "error", f"invalid session.json: {exc}")
    if not isinstance(meta_obj, dict) or not isinstance(meta_obj.get("id"), str) or not meta_obj["id"].strip():
        return MigrationResult(session_dir, "error", "session.json missing valid id")

    # 3. Check session-format.json
    fmt_path = session_dir / "session-format.json"
    fmt_ver, fmt_req, fmt_err = read_format_header(fmt_path)
    if fmt_err:
        return MigrationResult(session_dir, "error", fmt_err)
    if fmt_req:
        return MigrationResult(
            session_dir, "error", f"unsupported required_features in session-format.json: {fmt_req}"
        )
    if fmt_ver == TARGET_FORMAT_VERSION:
        return MigrationResult(session_dir, "already_v2", "already version 2")
    if fmt_ver is not None and fmt_ver != 1:
        return MigrationResult(
            session_dir, "error", f"unsupported session-format.json version: {fmt_ver}"
        )

    # 4. Check sub-file headers (todos.json, plan-transaction.json)
    for fname, expected_ver in EXPECTED_SUB_HEADERS.items():
        fpath = session_dir / fname
        if fpath.exists():
            ver, req, err = read_format_header(fpath)
            if err:
                return MigrationResult(session_dir, "error", err)
            if ver != expected_ver or req:
                return MigrationResult(
                    session_dir,
                    "error",
                    f"unsupported header in {fname}: version={ver}, required_features={req}",
                )

    # 5. Parse & re-stamp conversation.jsonl (must exist for published session)
    conv_path = session_dir / "conversation.jsonl"
    parsed_messages: list[dict[str, Any]] = []
    # Map 1-based physical line number -> (turn_seq, opens_turn)
    physical_turns: list[tuple[int, int, bool]] = []
    new_conv_lines: list[str] = []
    conv_changed = False
    rows_restamped = 0

    try:
        raw_bytes = read_regular_bytes(conv_path)
    except FileNotFoundError:
        return MigrationResult(session_dir, "error", "missing conversation.jsonl")
    except OSError as exc:
        return MigrationResult(session_dir, "error", f"failed to read conversation.jsonl: {exc}")
    try:
        raw_text = raw_bytes.decode("utf-8")
    except UnicodeDecodeError as exc:
        return MigrationResult(session_dir, "error", f"conversation.jsonl invalid UTF-8: {exc}")

    raw_lines, ends_with_nl = split_jsonl_lines(raw_text)
    if raw_lines and not ends_with_nl:
        conv_changed = True
        warnings.append("repaired missing trailing newline in conversation.jsonl")

    tracker = TurnAddressTracker()
    for idx, line in enumerate(raw_lines):
        phys_seq = idx + 1
        if not line.strip():
            new_conv_lines.append(line)
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError as exc:
            if idx + 1 == len(raw_lines) and not ends_with_nl:
                warnings.append("dropped truncated trailing line in conversation.jsonl")
                conv_changed = True
                continue
            return MigrationResult(
                session_dir,
                "error",
                f"conversation.jsonl corrupt JSON at line {phys_seq}: {exc}",
            )
        if not isinstance(obj, dict):
            return MigrationResult(
                session_dir,
                "error",
                f"conversation.jsonl line {phys_seq} is not a JSON object",
            )
        if not isinstance(obj.get("role"), str) or not isinstance(
            obj.get("content"), (str, list)
        ):
            return MigrationResult(
                session_dir,
                "error",
                f"conversation.jsonl line {phys_seq} has invalid message shape",
            )
        if "_mink" in obj and obj["_mink"] is not None and not isinstance(obj["_mink"], dict):
            return MigrationResult(
                session_dir,
                "error",
                f"conversation.jsonl line {phys_seq} has non-object _mink metadata",
            )
        opens = opens_addressed_turn(obj)
        addr, changed = tracker.stamp_message(obj)
        parsed_messages.append(obj)
        physical_turns.append((phys_seq, addr[0], opens))
        if changed:
            rows_restamped += 1
            conv_changed = True
            new_conv_lines.append(json.dumps(obj, ensure_ascii=False, separators=(",", ":")))
        else:
            new_conv_lines.append(line)

    # Full-history tool exchange check (mirrors ConversationStore::prepare_recovery;
    # trailing open tool_use is allowed here because core repairs dangling tool_uses).
    full_exch_err = check_tool_exchanges(parsed_messages, allow_trailing_open=True)
    if full_exch_err is not None:
        return MigrationResult(session_dir, "error", f"conversation.jsonl {full_exch_err}")

    # Self-verify with a fresh tracker (exact mirror of ConversationStore startup check).
    verify_tracker = TurnAddressTracker()
    for idx, msg in enumerate(parsed_messages):
        expected = verify_tracker.allocate(msg)
        meta = msg.get("_mink", {})
        actual = (meta.get("turn_seq"), meta.get("step_seq"))
        if actual != expected:
            return MigrationResult(
                session_dir,
                "error",
                f"internal verification failed at message {idx}: got {actual}, expected {expected}",
            )

    # 6. Validate context-state.json
    ctx_path = session_dir / "context-state.json"
    ctx_action: str | None = None  # "delete" | "rewrite" | None
    ctx_new_bytes: bytes | None = None
    if ctx_path.exists():
        try:
            ctx_raw = read_regular_bytes(ctx_path)
        except OSError as exc:
            return MigrationResult(session_dir, "error", f"failed to read context-state.json: {exc}")
        if not ctx_raw.strip():
            ctx_action = "delete"
            warnings.append("removed empty/whitespace-only context-state.json")
        else:
            try:
                ctx_obj = json.loads(ctx_raw.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                return MigrationResult(session_dir, "error", f"invalid context-state.json: {exc}")
            if not isinstance(ctx_obj, dict):
                return MigrationResult(session_dir, "error", "context-state.json is not an object")
            unknown_keys = sorted(set(ctx_obj.keys()) - COMPACTION_STATE_ALLOWED_KEYS)
            if unknown_keys:
                if strip_unknown_compaction:
                    for k in unknown_keys:
                        del ctx_obj[k]
                    ctx_action = "rewrite"
                    ctx_new_bytes = json.dumps(ctx_obj, ensure_ascii=False, indent=2).encode("utf-8")
                    warnings.append(f"stripped unknown keys from context-state.json: {unknown_keys}")
                else:
                    return MigrationResult(
                        session_dir,
                        "error",
                        f"context-state.json has unknown fields {unknown_keys} "
                        "(pass --strip-unknown-compaction to drop them)",
                    )
            ctx_err = validate_compaction_state(ctx_obj, parsed_messages)
            if ctx_err is not None:
                return MigrationResult(session_dir, "error", ctx_err)

    # 7. Backfill addressed_turn in turns.jsonl
    turns_path = session_dir / "turns.jsonl"
    new_turns_lines: list[str] = []
    turns_changed = False
    turns_backfilled = 0
    if turns_path.exists():
        try:
            turns_raw = read_regular_bytes(turns_path)
            turns_text = turns_raw.decode("utf-8")
        except (OSError, UnicodeDecodeError) as exc:
            return MigrationResult(session_dir, "error", f"failed to read turns.jsonl: {exc}")
        turns_raw_lines, turns_ends_nl = split_jsonl_lines(turns_text)
        if turns_raw_lines and not turns_ends_nl:
            turns_changed = True
            warnings.append("repaired missing trailing newline in turns.jsonl")
        for idx, line in enumerate(turns_raw_lines):
            if not line.strip():
                new_turns_lines.append(line)
                continue
            try:
                rec = json.loads(line)
            except json.JSONDecodeError as exc:
                if idx + 1 == len(turns_raw_lines) and not turns_ends_nl:
                    warnings.append("dropped truncated trailing line in turns.jsonl")
                    turns_changed = True
                    continue
                return MigrationResult(
                    session_dir, "error", f"turns.jsonl corrupt JSON at line {idx + 1}: {exc}"
                )
            if (
                isinstance(rec, dict)
                and not rec.get("internal", False)
                and rec.get("addressed_turn") is None
            ):
                start_seq = rec.get("start_seq")
                end_seq = rec.get("end_seq")
                if is_exact_int(start_seq) and is_exact_int(end_seq):
                    matched_turn = None
                    for phys_seq, turn_seq, opens in physical_turns:
                        if phys_seq <= start_seq:
                            continue
                        if phys_seq > end_seq:
                            break
                        if opens:
                            matched_turn = turn_seq
                            break
                    if matched_turn is not None:
                        rec["addressed_turn"] = matched_turn
                        turns_backfilled += 1
                        turns_changed = True
                        new_turns_lines.append(
                            json.dumps(rec, ensure_ascii=False, separators=(",", ":"))
                        )
                        continue
            new_turns_lines.append(line)

    from_label = f"v{fmt_ver}" if fmt_ver is not None else "unversioned"
    summary = (
        f"{from_label} -> v2 "
        f"(messages={len(parsed_messages)}, restamped={rows_restamped}, "
        f"turns_backfilled={turns_backfilled})"
    )

    if not apply:
        return MigrationResult(
            session_dir,
            "would_upgrade",
            summary,
            rows_restamped=rows_restamped,
            turns_backfilled=turns_backfilled,
            warnings=warnings,
        )

    # 8. Optional backup before mutating; preserve earlier backup on partial-failure retry.
    if backup_root is not None:
        dest = unique_backup_dir(backup_root, session_dir)
        dest.mkdir(parents=True, exist_ok=True)
        for fname in ("session-format.json", "conversation.jsonl", "turns.jsonl", "context-state.json"):
            src = session_dir / fname
            target = dest / fname
            if src.exists() and not target.exists():
                shutil.copy2(src, target)

    # 9. Write updated files atomically; stamp session-format.json v2 LAST.
    if conv_changed:
        payload = ("\n".join(new_conv_lines) + ("\n" if new_conv_lines else "")).encode("utf-8")
        atomic_write_bytes(conv_path, payload)
    if turns_changed:
        payload = ("\n".join(new_turns_lines) + ("\n" if new_turns_lines else "")).encode("utf-8")
        atomic_write_bytes(turns_path, payload)
    if ctx_action == "delete":
        ctx_path.unlink(missing_ok=True)
        fsync_dir(ctx_path.parent)
    elif ctx_action == "rewrite" and ctx_new_bytes is not None:
        atomic_write_bytes(ctx_path, ctx_new_bytes)

    fmt_bytes = json.dumps(
        {"version": TARGET_FORMAT_VERSION, "required_features": []},
        separators=(",", ":"),
    ).encode("utf-8")
    atomic_write_bytes(session_dir / "session-format.json", fmt_bytes)

    return MigrationResult(
        session_dir,
        "upgraded",
        summary,
        rows_restamped=rows_restamped,
        turns_backfilled=turns_backfilled,
        warnings=warnings,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Batch-upgrade Mink v1 session directories to v2 (dry-run by default)."
    )
    parser.add_argument(
        "paths",
        nargs="*",
        type=Path,
        default=[Path.home() / ".mink" / "projects"],
        help="Session directory or parent directory to scan (default: ~/.mink/projects)",
    )
    parser.add_argument(
        "--apply",
        action="store_true",
        help="Actually write changes to disk (without this flag, only dry-run is performed).",
    )
    parser.add_argument(
        "--backup-dir",
        type=Path,
        default=None,
        help="Optional directory to store copies of modified files before upgrading.",
    )
    parser.add_argument(
        "--no-subagents",
        action="store_true",
        help="Skip recursing into subagents/ subdirectories (included by default).",
    )
    parser.add_argument(
        "--strip-unknown-compaction",
        action="store_true",
        help="Strip unknown legacy fields from context-state.json instead of failing.",
    )
    args = parser.parse_args(argv)

    roots = [p.expanduser() for p in args.paths]
    sessions = discover_session_dirs(roots, include_subagents=not args.no_subagents)
    if not sessions:
        print("No session directories found.", file=sys.stderr)
        return 0

    counts: dict[str, int] = collections.Counter()
    for sdir in sessions:
        res = migrate_session(
            sdir,
            apply=args.apply,
            backup_root=args.backup_dir.expanduser() if args.backup_dir else None,
            strip_unknown_compaction=args.strip_unknown_compaction,
        )
        counts[res.status] += 1
        tag = res.status.upper()
        print(f"[{tag}] {res.session_dir}: {res.detail}")
        for w in res.warnings:
            print(f"    WARN: {w}")

    mode = "APPLY" if args.apply else "DRY-RUN"
    print(
        f"\nDone ({mode}): total={len(sessions)}, "
        + ", ".join(f"{k}={v}" for k, v in sorted(counts.items()))
    )
    return 1 if counts["error"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
