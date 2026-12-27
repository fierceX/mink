"""End-to-end Python SDK sandbox verification using a real `mink-core` binary.

Exercises `mink_agent.AgentSession(SandboxConfig(allow_network=False, ...))`
against a local mock OpenAI-compatible HTTP server to verify:
  1. Agent LLM turns succeed across the Host LLM Bridge with real Bearer key
     injection on the outer host.
  2. Inside the sandboxed `Bash` tool: TCP to the host mock port is blocked,
     `DEEPSEEK_API_KEY` and `MINK_RETRIEVAL_API_KEY` are absent, the one-shot
     bridge token file is unlinked, allowed writes succeed, and denied writes
     outside `write_dirs` fail.
"""

from __future__ import annotations

import json
import os
import shlex
import shutil
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from mink_agent import AgentSession, SandboxConfig  # noqa: E402


def _find_test_binary() -> str | None:
    override = os.environ.get("MINK_BINARY")
    if override and os.path.isfile(override) and os.access(override, os.X_OK):
        return override
    debug_bin = ROOT / "target" / "debug" / "mink-core"
    if debug_bin.is_file() and os.access(debug_bin, os.X_OK):
        return str(debug_bin)
    return None


def _sse_lines(frames: list[dict]) -> bytes:
    chunks = [f"data: {json.dumps(frame)}\n\n".encode("utf-8") for frame in frames]
    chunks.append(b"data: [DONE]\n\n")
    return b"".join(chunks)


class SdkSandboxEndToEnd(unittest.TestCase):
    def test_allow_network_false_uses_bridge_and_isolates_bash(self) -> None:
        binary = _find_test_binary()
        if binary is None:
            msg = "mink-core sdk-bin not found (set MINK_BINARY or build target/debug/mink-core)"
            if os.environ.get("MINK_REQUIRE_SANDBOX") == "1":
                self.fail(msg)
            self.skipTest(msg)

        prev_bin = os.environ.get("MINK_BINARY")
        os.environ["MINK_BINARY"] = binary
        base = Path(tempfile.mkdtemp(prefix="mink-sdk-sb-"))
        write_dir = base / "work"
        home_dir = base / "home"
        write_dir.mkdir(parents=True, exist_ok=True)
        home_dir.mkdir(parents=True, exist_ok=True)
        # Keep read-only/denied targets outside /tmp (macOS sandbox-exec permits /tmp writes).
        ro_dir = Path.home() / f".mink-sdk-sb-ro-{os.getpid()}"
        ro_dir.mkdir(parents=True, exist_ok=True)
        ro_denied = ro_dir / "ro_denied.txt"
        denied_path = Path.home() / f".mink-sdk-sb-denied-{os.getpid()}"
        if denied_path.exists():
            denied_path.unlink()

        seen_auth: list[str | None] = []
        seen_bodies: list[dict] = []
        probe_state: dict[str, int | str] = {}

        class MockProvider(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length))
                seen_auth.append(self.headers.get("Authorization"))
                seen_bodies.append(body)
                turn = len(seen_bodies)
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                if turn == 1:
                    port = probe_state["port"]
                    wd = probe_state["write_dir"]
                    ro_target = probe_state["ro_denied"]
                    denied = probe_state["denied_path"]
                    py_cmd = (
                        "import os, socket, sys\n"
                        "try:\n"
                        "    s = socket.socket()\n"
                        "    s.settimeout(0.5)\n"
                        f"    s.connect(('127.0.0.1', {port}))\n"
                        "    print('FAIL_TCP_OPEN')\n"
                        "    sys.exit(10)\n"
                        "except OSError:\n"
                        "    pass\n"
                        "assert 'DEEPSEEK_API_KEY' not in os.environ, 'DEEPSEEK_API_KEY leaked'\n"
                        "assert 'MINK_RETRIEVAL_API_KEY' not in os.environ, 'MINK_RETRIEVAL_API_KEY leaked'\n"
                        "tok_file = os.environ.get('MINK_LLM_BRIDGE_TOKEN_FILE')\n"
                        "if tok_file:\n"
                        "    assert not os.path.exists(tok_file), 'token file not unlinked'\n"
                        f"with open({wd + '/ok.txt'!r}, 'w', encoding='utf-8') as f:\n"
                        "    f.write('WROTE_OK')\n"
                        "try:\n"
                        f"    with open({ro_target!r}, 'w', encoding='utf-8') as f:\n"
                        "        f.write('BAD')\n"
                        "    print('FAIL_RO_WRITE_OPEN')\n"
                        "    sys.exit(11)\n"
                        "except OSError:\n"
                        "    pass\n"
                        "try:\n"
                        f"    with open({denied!r}, 'w', encoding='utf-8') as f:\n"
                        "        f.write('EPHEMERAL_ONLY')\n"
                        "except OSError:\n"
                        "    pass\n"
                        "print('SDK_SANDBOX_PROBE_OK')\n"
                    )
                    bash_cmd = f"{shlex.quote(sys.executable)} -c {shlex.quote(py_cmd)}"
                    frames = [
                        {
                            "choices": [
                                {
                                    "index": 0,
                                    "delta": {
                                        "tool_calls": [
                                            {
                                                "index": 0,
                                                "id": "call_sb_1",
                                                "type": "function",
                                                "function": {
                                                    "name": "Bash",
                                                    "arguments": json.dumps({"command": bash_cmd}),
                                                },
                                            }
                                        ]
                                    },
                                    "finish_reason": None,
                                }
                            ]
                        },
                        {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
                    ]
                else:
                    frames = [
                        {
                            "choices": [
                                {
                                    "index": 0,
                                    "delta": {"content": "SDK_SANDBOX_DONE"},
                                    "finish_reason": None,
                                }
                            ]
                        },
                        {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                    ]
                self.wfile.write(_sse_lines(frames))
                self.wfile.flush()

        server = ThreadingHTTPServer(("127.0.0.1", 0), MockProvider)
        probe_state["port"] = server.server_port
        probe_state["write_dir"] = str(write_dir)
        probe_state["ro_denied"] = str(ro_denied)
        probe_state["denied_path"] = str(denied_path)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()

        session = AgentSession(
            SandboxConfig(
                mink_home=str(home_dir),
                cwd=str(write_dir),
                read_dirs=[str(write_dir), str(ro_dir)],
                write_dirs=[str(write_dir)],
                allow_network=False,
                sandbox_backend="auto",
                enabled_tools=["Bash"],
                api_key="host-only-sdk-secret",
                api_url=f"http://127.0.0.1:{server.server_port}/v1",
                model="mock-model",
                web_retrieval_api_key="host-only-retrieval-secret",
                max_context=0,
                max_tokens=256,
                max_turns=5,
                timeout_secs=60,
                signal_policy="off",
            )
        )
        try:
            result = session.run("run sandbox probe")
            self.assertEqual(result["exit_code"], 0, result)
            self.assertEqual(result["status"], "ok", result)
            self.assertEqual(result["text"], "SDK_SANDBOX_DONE", result)
            self.assertEqual(len(seen_bodies), 2, f"expected 2 LLM turns, got {len(seen_bodies)}")
            self.assertEqual(
                seen_auth,
                ["Bearer host-only-sdk-secret", "Bearer host-only-sdk-secret"],
            )
            tool_msgs = [
                m for m in seen_bodies[1].get("messages", []) if m.get("role") == "tool"
            ]
            self.assertTrue(
                any(
                    "SDK_SANDBOX_PROBE_OK" in str(m.get("content", ""))
                    and "Traceback" not in str(m.get("content", ""))
                    and "SyntaxError" not in str(m.get("content", ""))
                    for m in tool_msgs
                ),
                f"probe output missing or failed in tool result: {tool_msgs}",
            )
            self.assertEqual((write_dir / "ok.txt").read_text(encoding="utf-8"), "WROTE_OK")
            self.assertFalse(ro_denied.exists(), "read_dir file must not be created")
            self.assertFalse(denied_path.exists(), "denied host path must not be created")
        finally:
            session.close()
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)
            shutil.rmtree(base, ignore_errors=True)
            shutil.rmtree(ro_dir, ignore_errors=True)
            if denied_path.exists():
                denied_path.unlink()
            if prev_bin is None:
                os.environ.pop("MINK_BINARY", None)
            else:
                os.environ["MINK_BINARY"] = prev_bin


if __name__ == "__main__":
    unittest.main()
