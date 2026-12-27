"""Pin how the Python SDK interprets the Agent JSONL final event.

The SDK must only claim task success when a valid ``final`` event proves it.
Process exit status and protocol terminal status are separate signals; an
exit code of 0 cannot synthesize success and cannot upgrade a failure.
"""

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from mink_agent import AgentError, AgentSession, SandboxConfig  # noqa: E402

FAKE_BINARY = r'''#!/usr/bin/env python3
import json
import os
import sys
import time

mode = os.environ.get("MINK_FAKE_MODE", "")


def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


if mode != "ignore_stdin":
    sys.stdin.read()

if mode == "empty_ok":
    pass
elif mode == "not_json_ok":
    print("not-json")
elif mode == "text_only":
    emit({"type": "text", "content": "partial answer"})
elif mode == "thinking_text_only":
    emit({"type": "thinking", "content": "hmm"})
    emit({"type": "text", "content": "partial answer"})
elif mode == "final_ok":
    emit({
        "type": "final",
        "version": 3,
        "status": "ok",
        "billing_turn_id": "turn-1",
        "session_id": "s-1",
        "session_ref": "s-1",
        "home": "/tmp/home",
        "cwd": "/tmp",
        "events_path": "/tmp/events.jsonl",
        "conversation_path": "/tmp/conversation.jsonl",
        "artifacts_dir": "/tmp/artifacts",
        "summary_path": "/tmp/summary.txt",
        "usage_path": "/tmp/usage.jsonl",
        "tool_call_count": 0,
        "tool_error_count": 0,
        "error": None,
        "usage_records": [],
        "usage": {},
        "future_field": {"kept": True},
    })
elif mode == "final_no_status":
    emit({"type": "final", "version": 3})
elif mode == "final_bad_status_type":
    emit({"type": "final", "version": 3, "status": 5})
elif mode == "final_unknown_status":
    emit({"type": "final", "version": 3, "status": "bogus"})
elif mode == "final_ok_exit3":
    emit({"type": "final", "version": 3, "status": "ok", "error": None})
    sys.stdout.flush()
    sys.exit(3)
elif mode == "final_failed":
    emit({"type": "final", "version": 3, "status": "failed", "error": "model rejected", "failure": "request_timeout"})
elif mode == "final_interrupted":
    emit({"type": "final", "version": 3, "status": "interrupted"})
elif mode == "final_max_turns":
    emit({"type": "final", "version": 3, "status": "max_turns_exceeded"})
elif mode == "final_then_sleep":
    emit({"type": "final", "version": 3, "status": "ok"})
    sys.stdout.flush()
    time.sleep(30)
elif mode == "stderr_only":
    sys.stderr.write("boom from agent\n")
    sys.stderr.flush()
    sys.exit(1)
elif mode == "exit7":
    sys.exit(7)
elif mode == "ignore_stdin":
    sys.stderr.write("closed stdin\n")
    sys.stderr.flush()
    sys.exit(0)
else:
    raise SystemExit("unknown MINK_FAKE_MODE: " + mode)
'''


class SDKProtocolHarness(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmp = tempfile.TemporaryDirectory()
        cls.tmpdir = Path(cls._tmp.name)
        binary = cls.tmpdir / "mink-core"
        binary.write_text(FAKE_BINARY, encoding="utf-8")
        binary.chmod(0o755)
        cls._previous_binary = os.environ.get("MINK_BINARY")
        os.environ["MINK_BINARY"] = str(binary)

    @classmethod
    def tearDownClass(cls):
        if cls._previous_binary is None:
            os.environ.pop("MINK_BINARY", None)
        else:
            os.environ["MINK_BINARY"] = cls._previous_binary
        cls._tmp.cleanup()

    def setUp(self):
        self._mode = os.environ.get("MINK_FAKE_MODE")
        # Keep the request well below the pipe buffer unless a test opts out.
        self._mission = None

    def tearDown(self):
        if self._mode is None:
            os.environ.pop("MINK_FAKE_MODE", None)
        else:
            os.environ["MINK_FAKE_MODE"] = self._mode
        if self._mission is not None:
            self._mission.cleanup()

    def make_session(self, mode, *, timeout_secs=10):
        os.environ["MINK_FAKE_MODE"] = mode
        home = tempfile.mkdtemp(dir=self.tmpdir)
        return AgentSession(
            SandboxConfig(
                mink_home=home,
                session_layout="isolated",
                cwd=str(self.tmpdir),
                sandbox_backend="off",
                api_key="fixture-key",
                api_url="http://127.0.0.1:1/v1",
                model="fixture-model",
                timeout_secs=timeout_secs,
            )
        )

    def collect(self, mode, *, timeout_secs=10):
        session = self.make_session(mode, timeout_secs=timeout_secs)
        try:
            events = list(session.raw_stream("hello"))
        finally:
            session.close()
        self.assertTrue(events, "SDK must always yield a final event")
        self.assertEqual(events[-1].get("type"), "final")
        return events[:-1], events[-1]

    def run_result(self, mode, *, timeout_secs=10):
        session = self.make_session(mode, timeout_secs=timeout_secs)
        try:
            return session.run("hello")
        finally:
            session.close()


class RequestOptions(SDKProtocolHarness):
    def test_web_switches_round_trip_to_worker_options(self):
        session = self.make_session("empty_ok")
        try:
            session._config.web_client = True
            session._config.web_retrieval_api_key = "private-retrieval-test"
            session._config.web_retrieval_base_url = "https://example.test/tools"
            cmd = session._build_sandbox_cmd_inner()
            self.assertIn("[web.retrieval]", cmd[-1])
            self.assertIn("[provider.web]", cmd[-1])
            self.assertNotIn("private-retrieval-test", repr((cmd, session._config)))
            self.assertEqual(session._build_env()["MINK_RETRIEVAL_API_KEY"], "private-retrieval-test")
            session._config.web_native_search = False
            session._config.web_native_read_url = True
            request = json.loads(session._build_request("hello", None))
            self.assertEqual(request["options"]["web"], {
                "client": True,
                "native_search": False,
                "native_read_url": True,
            })
        finally:
            session.close()


class MissingFinal(SDKProtocolHarness):
    def test_empty_stdout_exit_zero_is_failed(self):
        _, final = self.collect("empty_ok")
        self.assertEqual(final["status"], "failed")
        self.assertIn("final", final["error"].lower())
        self.assertEqual(final["exit_code"], 0)

    def test_unparsable_stdout_exit_zero_is_failed(self):
        _, final = self.collect("not_json_ok")
        self.assertEqual(final["status"], "failed")
        self.assertIsNotNone(final["error"])
        self.assertEqual(final["exit_code"], 0)

    def test_streamed_content_is_kept_but_terminal_status_fails(self):
        events, final = self.collect("text_only")
        self.assertEqual([e.get("content") for e in events], ["partial answer"])
        self.assertEqual(final["status"], "failed")
        result = self.run_result("text_only")
        self.assertEqual(result["text"], "partial answer")
        self.assertEqual(result["status"], "failed")

    def test_stderr_only_reports_diagnostics(self):
        _, final = self.collect("stderr_only")
        self.assertEqual(final["status"], "failed")
        self.assertEqual(final["exit_code"], 1)
        self.assertIn("boom from agent", final["stderr"])

    def test_nonzero_exit_without_output_is_failed(self):
        _, final = self.collect("exit7")
        self.assertEqual(final["status"], "failed")
        self.assertEqual(final["exit_code"], 7)
        self.assertIn("7", final["error"])


class FinalValidation(SDKProtocolHarness):
    def test_final_without_status_is_a_protocol_failure(self):
        _, final = self.collect("final_no_status")
        self.assertEqual(final["status"], "failed")
        self.assertIn("status", final["error"])

    def test_final_with_wrong_status_type_is_a_protocol_failure(self):
        _, final = self.collect("final_bad_status_type")
        self.assertEqual(final["status"], "failed")
        self.assertIsNotNone(final["error"])

    def test_final_with_unknown_status_is_a_protocol_failure(self):
        _, final = self.collect("final_unknown_status")
        self.assertEqual(final["status"], "failed")
        self.assertIn("bogus", final["error"])

    def test_valid_ok_final_keeps_extension_fields(self):
        _, final = self.collect("final_ok")
        self.assertEqual(final["status"], "ok")
        self.assertEqual(final["future_field"], {"kept": True})
        self.assertEqual(final["exit_code"], 0)


class ProtocolVersusProcessExit(SDKProtocolHarness):
    def test_legal_failure_is_not_upgraded_by_exit_zero(self):
        _, final = self.collect("final_failed")
        self.assertEqual(final["status"], "failed")
        self.assertEqual(final["error"], "model rejected")
        self.assertEqual(final["failure"], "request_timeout")

    def test_ok_final_has_no_failure_reason(self):
        result = self.run_result("final_ok")
        self.assertIsNone(result["failure"])

    def test_legal_interruption_is_preserved(self):
        result = self.run_result("final_interrupted")
        self.assertEqual(result["status"], "interrupted")
        self.assertEqual(result["error"], "interrupted")

    def test_max_turns_status_is_preserved(self):
        result = self.run_result("final_max_turns")
        self.assertEqual(result["status"], "max_turns_exceeded")

    def test_ok_final_with_nonzero_exit_is_not_success(self):
        _, final = self.collect("final_ok_exit3")
        self.assertEqual(final["status"], "failed")
        self.assertEqual(final["exit_code"], 3)
        self.assertIn("3", final["error"])

    def test_final_without_exit_is_terminated_and_failed(self):
        _, final = self.collect("final_then_sleep", timeout_secs=1)
        self.assertEqual(final["status"], "failed")
        self.assertIsNotNone(final["error"])


class ProcessLifecycle(SDKProtocolHarness):
    def test_early_stdin_close_raises_with_stderr(self):
        os.environ["MINK_FAKE_MODE"] = "ignore_stdin"
        home = tempfile.mkdtemp(dir=self.tmpdir)
        session = AgentSession(
            SandboxConfig(
                mink_home=home,
                session_layout="isolated",
                cwd=str(self.tmpdir),
                sandbox_backend="off",
                # A request larger than the pipe buffer makes the early
                # child exit deterministic: the parent write hits EPIPE.
                mission_content="# Mission\n\n" + ("payload " * 40000),
                timeout_secs=10,
            )
        )
        try:
            with self.assertRaises(AgentError) as ctx:
                list(session.raw_stream("hello"))
        finally:
            session.close()
        self.assertIn("closed stdin", str(ctx.exception))


class PtcOptionsSerialization(SDKProtocolHarness):
    def test_hybrid_ptc_mode_and_ptc_config_validate_and_serialize(self):
        home = tempfile.mkdtemp(dir=self.tmpdir)
        session = AgentSession(
            SandboxConfig(
                mink_home=home,
                session_layout="isolated",
                cwd=str(self.tmpdir),
                sandbox_backend="off",
                ptc_mode="hybrid",
                ptc_config={"max_parallel_sub_calls": 4, "timeout_secs": 45},
            )
        )
        try:
            request = json.loads(session._build_request("hello", None))
            self.assertEqual(
                request["options"]["ptc"],
                {
                    "mode": "tool",
                    "max_parallel_sub_calls": 4,
                    "timeout_secs": 45,
                },
            )
        finally:
            session.close()

    def test_invalid_ptc_mode_or_non_dict_ptc_config_is_rejected(self):
        home = tempfile.mkdtemp(dir=self.tmpdir)
        bad_mode = AgentSession(
            SandboxConfig(
                mink_home=home,
                session_layout="isolated",
                cwd=str(self.tmpdir),
                ptc_mode="bogus",
            )
        )
        try:
            with self.assertRaises(ValueError):
                bad_mode._build_request("hello", None)
        finally:
            bad_mode.close()

        bad_cfg = AgentSession(
            SandboxConfig(
                mink_home=home,
                session_layout="isolated",
                cwd=str(self.tmpdir),
                ptc_config="not-a-dict",  # type: ignore[arg-type]
            )
        )
        try:
            with self.assertRaises(ValueError):
                bad_cfg._build_request("hello", None)
        finally:
            bad_cfg.close()

    def test_context_strategy_validates_and_serializes(self):
        home = tempfile.mkdtemp(dir=self.tmpdir)
        default_session = AgentSession(
            SandboxConfig(
                mink_home=home,
                session_layout="isolated",
                cwd=str(self.tmpdir),
                sandbox_backend="off",
            )
        )
        try:
            req = json.loads(default_session._build_request("hello", None))
            self.assertNotIn("context", req.get("options", {}))
        finally:
            default_session.close()

        for strategy in ("auto_only", "fork_curator"):
            session = AgentSession(
                SandboxConfig(
                    mink_home=home,
                    session_layout="isolated",
                    cwd=str(self.tmpdir),
                    sandbox_backend="off",
                    context_strategy=strategy,
                )
            )
            try:
                req = json.loads(session._build_request("hello", None))
                self.assertEqual(req["options"]["context"]["strategy"], strategy)
            finally:
                session.close()

        bad = AgentSession(
            SandboxConfig(
                mink_home=home,
                session_layout="isolated",
                cwd=str(self.tmpdir),
                context_strategy="invalid",
            )
        )
        try:
            with self.assertRaises(ValueError):
                bad._build_request("hello", None)
        finally:
            bad.close()


class SandboxOptions(SDKProtocolHarness):
    def test_sandbox_backends_normalize_and_reject_invalid(self):
        home = tempfile.mkdtemp(dir=self.tmpdir)
        for backend in ("auto", "nsjail", "bwrap", "sandbox-exec", "jail", "off", " OFF ", " Jail "):
            session = AgentSession(
                SandboxConfig(
                    mink_home=home,
                    session_layout="isolated",
                    cwd=str(self.tmpdir),
                    sandbox_backend=backend,
                )
            )
            try:
                session._build_request("hello", None)
                limits = session._build_sandbox_limits()
                if backend.strip().lower() == "off":
                    self.assertIsNone(limits)
                else:
                    self.assertEqual(limits["backend"], backend.strip().lower())
            finally:
                session.close()

        bad = AgentSession(
            SandboxConfig(
                mink_home=home,
                session_layout="isolated",
                cwd=str(self.tmpdir),
                sandbox_backend="docker",
            )
        )
        try:
            with self.assertRaisesRegex(ValueError, "sandbox_backend"):
                bad._build_request("hello", None)
        finally:
            bad.close()

    def test_off_backend_strips_inherited_mink_limits_and_passes_jail_exec(self):
        home = tempfile.mkdtemp(dir=self.tmpdir)
        prev_limits = os.environ.get("MINK_LIMITS")
        os.environ["MINK_LIMITS"] = '{"enabled":true,"backend":"bwrap"}'
        try:
            off_session = AgentSession(
                SandboxConfig(
                    mink_home=home,
                    session_layout="isolated",
                    cwd=str(self.tmpdir),
                    sandbox_backend=" OFF ",
                )
            )
            try:
                off_session._prepare()
                env = off_session._build_env()
                self.assertNotIn("MINK_LIMITS", env)
            finally:
                off_session.close()

            jail_session = AgentSession(
                SandboxConfig(
                    mink_home=home,
                    session_layout="isolated",
                    cwd=str(self.tmpdir),
                    sandbox_backend="jail",
                    sandbox_jail_exec="/opt/bin/mink-jail-exec",
                    allow_network=False,
                )
            )
            try:
                jail_session._prepare()
                env = jail_session._build_env()
                self.assertEqual(env["MINK_JAIL_EXEC"], "/opt/bin/mink-jail-exec")
                parsed = json.loads(env["MINK_LIMITS"])
                self.assertEqual(parsed["backend"], "jail")
                self.assertFalse(parsed["allow_network"])
            finally:
                jail_session.close()
        finally:
            if prev_limits is None:
                os.environ.pop("MINK_LIMITS", None)
            else:
                os.environ["MINK_LIMITS"] = prev_limits

    def test_sandbox_field_validation_api_key_repr_and_http_timeout(self):
        cfg = SandboxConfig(
            api_key="sk-must-not-appear-in-repr",
            provider_http_timeout_secs=0,
        )
        self.assertNotIn("sk-must-not-appear-in-repr", repr(cfg))

        home = tempfile.mkdtemp(dir=self.tmpdir)
        session = AgentSession(cfg)
        try:
            cmd = session._build_sandbox_cmd_inner()
            config_toml = cmd[cmd.index("--config") + 1]
            self.assertIn("[provider]", config_toml)
            self.assertIn("http_timeout_secs = 0", config_toml)
        finally:
            session.close()

        for kwargs in (
            {"allow_network": "yes"},
            {"max_memory_mb": -1},
            {"max_memory_mb": True},
            {"max_pids": -5},
            {"read_dirs": ["/ok", ""]},
            {"write_dirs": "not-a-list"},
            {"sandbox_jail_exec": "  "},
        ):
            bad = AgentSession(
                SandboxConfig(
                    mink_home=home,
                    session_layout="isolated",
                    cwd=str(self.tmpdir),
                    **kwargs,
                )
            )
            try:
                with self.subTest(kwargs=kwargs), self.assertRaises(ValueError):
                    bad._build_request("hello", None)
            finally:
                bad.close()

    def test_temp_mission_copy_is_removed_after_run(self):
        home = tempfile.mkdtemp(dir=self.tmpdir)
        mission = Path(self.tmpdir) / "MISSION.md"
        mission.write_text("# Mission\n\ntemp cleanup test\n", encoding="utf-8")
        os.environ["MINK_FAKE_MODE"] = "final_ok"
        session = AgentSession(
            SandboxConfig(
                mink_home=home,
                session_layout="home",
                cwd=str(self.tmpdir),
                sandbox_backend="auto",
                mission_file=str(mission),
                timeout_secs=10,
            )
        )
        try:
            result = session.run("hello")
            self.assertEqual(result["status"], "ok")
        finally:
            session.close()
        state_dir = Path(home) / ".mink"
        leftovers = list(state_dir.glob("_mission-*.md")) if state_dir.exists() else []
        self.assertEqual(leftovers, [], f"temp mission files leaked: {leftovers}")


if __name__ == "__main__":
    unittest.main()
