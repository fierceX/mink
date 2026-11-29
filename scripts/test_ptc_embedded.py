"""Exercise the in-process bootstrap through its binary control streams."""

import io
import json
import os
from pathlib import Path
import runpy
import socket
from contextlib import contextmanager
import sys
import tempfile
import unittest
from unittest.mock import patch
from concurrent.futures import ThreadPoolExecutor

SOURCE = Path(__file__).resolve().parents[1] / "crates/mink-core/src/ptc/bootstrap.py"


@contextmanager
def _control_input(frame):
    writer, reader = socket.socketpair()
    with reader, reader.makefile("rb", buffering=0) as stream:
        with writer:
            writer.sendall(frame.encode() + b"\n")
            yield stream


class EmbeddedBootstrapTest(unittest.TestCase):
    def test_guest_tools_output_and_workspace_are_local_to_the_run(self):
        module = runpy.run_path(str(SOURCE))
        self.assertIn("run_embedded", module)
        before = os.getcwd(), dict(os.environ), sys.stdout, sys.stderr, sys.modules.get("tools")
        with tempfile.TemporaryDirectory() as cwd:
            code = (
                "import tools, sys\n"
                "print('hello', file=sys.stderr)\n"
                "print(workspace)\n"
                "with open('marker') as f: print(f.read())\n"
                "assert tools.__all__ == []"
            )
            Path(cwd, "marker").write_text("ok")
            frame = json.dumps(dict(type="run", code=code, cwd=cwd, tool_names=[]))
            output = io.BytesIO()
            with _control_input(frame) as reader:
                self.assertEqual(module["run_embedded"](reader, output), 0, output.getvalue())
            frames = [json.loads(line) for line in output.getvalue().splitlines()]
            self.assertTrue(frames[-1]["ok"])
            self.assertEqual("".join(f["text"] for f in frames if f["type"] == "output"),
                             f"hello\n{cwd}\nok\n")
        self.assertEqual(before, (os.getcwd(), dict(os.environ), sys.stdout, sys.stderr, sys.modules.get("tools")))

    def test_fd_entry_preserves_descriptor_and_bridges_a_tool_reply(self):
        module = runpy.run_path(str(SOURCE))
        host, guest = socket.socketpair()
        host.settimeout(5)
        with host, guest, host.makefile("rwb", buffering=0) as channel:
            with patch.dict(os.environ, {"MINK_PTC_CTRL_FD": str(guest.fileno())}):
                with ThreadPoolExecutor(max_workers=1) as pool:
                    worker = pool.submit(module["_embedded_main"])
                    try:
                        self.assertEqual(json.loads(channel.readline())["type"], "ready")
                        run = dict(type="run", code="from tools import Probe\nprint(await Probe())",
                                   cwd=os.getcwd(), tool_names=["Probe"])
                        channel.write(json.dumps(run).encode() + b"\n")
                        call = json.loads(channel.readline())
                        self.assertEqual((call["type"], call["name"]), ("tool_call", "Probe"))
                        reply = dict(type="tool_reply", id=call["id"], ok=True, value="answer")
                        channel.write(json.dumps(reply).encode() + b"\n")
                        output = []
                        while True:
                            frame = json.loads(channel.readline())
                            if frame["type"] == "done":
                                self.assertTrue(frame["ok"])
                                break
                            output.append(frame["text"])
                        self.assertEqual("".join(output), "answer\n")
                    finally:
                        host.shutdown(socket.SHUT_WR)
                    self.assertEqual(worker.result(timeout=5), 0)
                os.fstat(guest.fileno())
                self.assertEqual(os.environ["MINK_PTC_CTRL_FD"], str(guest.fileno()))


if __name__ == "__main__":
    unittest.main()
