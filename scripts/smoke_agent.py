#!/usr/bin/env python3
"""Run ten small JSONL v3 tasks once. Offline fixture checks are the default."""
import argparse
import ast
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import tomllib


@dataclass
class Case:
    files: dict[str, str]
    prompts: list[str]
    expected: dict[str, str]
    answer: str = ""


def cases():
    # The harness compiles files but never executes model-generated code.
    large = "".join(f"node{i:04d}=blue\n" for i in range(2400))
    records = " ".join(f"r{i}:ok" for i in range(2400))
    return [
        Case({"entry.py": "from prefs import profile\nvalue = profile()\n",
              "prefs.py": "def profile():\n    return 'x'\n"},
             ["Read entry.py and follow its import. Return only filename:symbol of the "
              "function definition used to compute value."], {}, "prefs.py:profile"),
        Case({"boundary.py": "def valid(i, n):\n    return 0 <= i <= n\n"},
             ["Fix valid(i,n) for zero-based array indices. Change only the incorrect operator."],
             {"boundary.py": "def valid(i, n):\n    return 0 <= i < n\n"}),
        Case({"lib.py": "def double(x): return x * 2\n",
              "a.py": "from lib import double\ny = double(3)\n",
              "b.py": "import lib\nz = lib.double(5)\n"},
             ["Rename double to twice in lib.py and both consumers a.py and b.py. "
              "Make only the rename."],
             {"lib.py": "def twice(x): return x * 2\n",
              "a.py": "from lib import twice\ny = twice(3)\n",
              "b.py": "import lib\nz = lib.twice(5)\n"}),
        Case({"options.py": "def limit(cfg):\n    n = 1\n    if n < 1: raise ValueError\n    return n\n"},
             ["Change only the assignment in options.py to read the optional limit key "
              "with cfg.get, default 1. Preserve validation."],
             {"options.py": "def limit(cfg):\n    n = cfg.get('limit', 1)\n    if n < 1: raise ValueError\n    return n\n"}),
        Case({"lib.rs": 'pub const LIMIT: u32 = "12";\n'},
             ["Fix only the literal causing a type mismatch in lib.rs. Preserve its value."],
             {"lib.rs": "pub const LIMIT: u32 = 12;\n"}),
        Case({"rate.py": "RATE = 2\n", "test_rate.py": "from rate import RATE\nassert RATE * 4 == 12\n"},
             ["The rate test failed. Fix only the integer literal in rate.py."],
             {"rate.py": "RATE = 3\n"}),
        Case({"nodes.txt": large}, ["In nodes.txt change only node1793 from blue to green. "
                                    "Keep every other byte and the final newline."],
             {"nodes.txt": large.replace("1793=blue", "1793=green")}),
        Case({}, ["Remember the mandatory release code ORCHID-76 for the final answer. "
                  "Reply only OK. Historical checks for context:\n" + records,
                  "The release region is EU. Remember both constraints. Reply only OK. "
                  "Archive:\n" + " entry=0" * 300,
                  "Return only the mandatory release code and region joined by a slash."],
             {}, "ORCHID-76/EU"),
        Case({}, ["Write exactly once to marker.txt with content ready. Then read marker.txt "
                  "and report its contents.",
                  "Resume after interruption. Do not modify marker.txt. Read it and write "
                  "its contents in uppercase to done.txt."],
             {"marker.txt": "ready", "done.txt": "READY"}),
        Case({"east.txt": "id=17\n", "west.txt": "id=42\n"},
             ["Use SubAgent to read east.txt and west.txt and find their IDs. "
              "Return only eastID/westID in that order."], {}, "17/42"),
    ]


def diagnostic(i, files):
    if i == 5:
        # Only the original and the byte-for-byte verified fix reach rustc.
        with tempfile.TemporaryDirectory() as tmp:
            build = subprocess.run(
                ["rustc", "--crate-type=lib", "--emit=metadata", "--error-format=short",
                 "--out-dir", tmp, "-"], input=files["lib.rs"], text=True,
                capture_output=True, timeout=20)
        if build.returncode:
            if "E0308" not in build.stderr:
                raise RuntimeError("unexpected rustc diagnostic")
            return build.stderr.splitlines()[0].replace("<anon>", "lib.rs")
    if i == 6:
        value = ast.literal_eval(ast.parse(files["rate.py"]).body[0].value)
        if value * 4 != 12:
            return f"test_rate.py: AssertionError: {value * 4} != 12"
    return ""


def valid(i, case, files, answer):
    expected = case.files | case.expected
    if set(files) != set(expected) or (case.answer and answer.strip() != case.answer):
        return False
    for name, original in expected.items():
        actual = files[name]
        if name.endswith(".py") and name in case.expected:
            try:
                compile(actual, name, "exec")
            except SyntaxError:
                return False
            if ast.dump(ast.parse(actual)) != ast.dump(ast.parse(original)):
                return False
        elif i == 9:
            if actual.rstrip("\n") != original:
                return False
        elif actual != original:
            return False
    return not diagnostic(i, files)


def offline():
    for i, case in enumerate(cases(), 1):
        if i in (5, 6) and not diagnostic(i, case.files):
            raise ValueError(f"missing initial diagnostic for {i}")
        if not valid(i, case, case.files | case.expected, case.answer):
            raise ValueError(f"positive fixture failed for {i}")
        if valid(i, case, case.files, ""):
            raise ValueError(f"negative fixture passed for {i}")
    print("10 positive and 10 negative fixtures checked offline")


def request(i, model, prompt):
    tools = ["Read", "Glob", "Grep"]
    if i in (2, 3, 4, 5, 6, 7, 9):
        tools += ["Edit", "Write"]
    if i == 10:
        tools += ["SubAgent"]
    context = {"max_context": 32000, "context_reserve_tokens": 4096}
    if i == 8:
        context.update(context_compact_pct=25, context_compact_tail_tokens=256,
                       context_compact_max_output_tokens=1024)
    return {"version": 3, "prompt": prompt, "session_id": "smoke", "options": {
        "provider": {"model": model}, "tools": {"enabled_tools": tools},
        "session": {"session_layout": "direct"},
        "generation": {"max_turns": 12, "max_tokens": 4096},
        "web": {"client": False, "native_search": False, "native_read_url": False},
        "output": {"stream_events": True}, "context": context,
        "recovery": {"request_max_retries": 0, "request_timeout_secs": 90}}}


def rows(path):
    if path.exists():
        for line in path.read_text().splitlines():
            if line.strip():
                yield json.loads(line)


def run_case(binary, model, connection, i, case):
    result = {"id": i, "status": "failed"}
    start = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="mink-smoke-") as tmp:
        root = Path(tmp).resolve()
        work, home = root / "work", root / "home"
        work.mkdir()
        home.mkdir()
        for name, text in case.files.items():
            (work / name).write_text(text)
        env = dict(connection, HOME=str(home), MINK_HOME=str(home), TMPDIR=str(root),
                   PATH="/usr/bin:/bin")
        # Leave metadata visible for macOS TLS initialization. Block user file contents.
        profile = f'''(version 1)
(allow default)
(deny file-write*)
(allow file-write* (subpath "{root}") (literal "/dev/null"))
(deny file-read-data (subpath "/Users"))
(allow file-read* (literal "{binary}"))
'''
        cmd = ["/usr/bin/sandbox-exec", "-p", profile, str(binary), "--agent-jsonl"]
        history = home / "smoke" / "conversation.jsonl"
        events = home / "smoke" / "events.jsonl"
        totals = Counter()
        partial = False
        prefix = b""
        try:
            for step, prompt in enumerate(case.prompts):
                problem = diagnostic(i, case.files)
                if problem:
                    prompt += "\n" + problem
                payload = request(i, model, prompt)
                with subprocess.Popen(cmd, cwd=work, env=env, stdin=subprocess.PIPE,
                                      stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as child:
                    try:
                        if i == 9 and step == 0:
                            child.stdin.write(json.dumps(payload).encode())
                            child.stdin.close()
                            deadline = time.monotonic() + 110
                            while child.poll() is None and time.monotonic() < deadline:
                                if (work / "marker.txt").exists() and history.exists():
                                    snapshot = history.read_bytes()
                                    if not snapshot.endswith(b"\n") or b'"tool_result"' not in snapshot:
                                        time.sleep(0.01)
                                        continue
                                    prefix = snapshot
                                    child.kill()
                                    child.wait()
                                    partial = True
                                    break
                                time.sleep(0.01)
                            if not prefix:
                                result["status"] = "uncovered"
                                return result
                            continue
                        data, _ = child.communicate(json.dumps(payload).encode(), timeout=180)
                    finally:
                        if child.poll() is None:
                            child.kill()
                            child.wait()
                stream = [json.loads(line) for line in data.splitlines() if line.strip()]
                if (not stream or stream[-1].get("type") != "final"
                        or any(e.get("type") == "final" for e in stream[:-1])):
                    result["status"] = "blocked"
                    return result
                final = stream[-1]
                usage = final.get("usage") or {}
                totals.update(requests=usage.get("request_count", 0),
                              tools=final.get("tool_call_count", 0))
                totals.update(usage.get("tokens") or {})
                partial |= bool(usage.get("unreported_request_count")) or not usage.get("tokens")
                if child.returncode or final.get("status") != "ok":
                    if not totals["requests"] and not final.get("failure"):
                        result["status"] = "blocked"
                    result["failure"] = final.get("failure") or "runtime"
                    return result
            # The stream also contains child replies and intermediate text.
            last = list(rows(history))[-1]
            answer = "".join(b["text"] for b in last["content"] if b["type"] == "text")
            if i == 8 and not any(e.get("type") == "compact" for e in rows(events)):
                result["status"] = "uncovered"
                return result
            if i == 10 and not any(e.get("type") == "sub_agent"
                                   and e.get("status") in ("ok", "succeeded", "completed")
                                   for e in rows(events)):
                result["status"] = "uncovered"
                return result
            if i == 9:
                writes = [b for m in rows(history) if isinstance(m.get("content"), list)
                          for b in m["content"] if b.get("type") == "tool_use"
                          and b.get("name") in ("Write", "Edit")]
                if len(writes) != 2 or not history.read_bytes().startswith(prefix):
                    result["failure"] = "effect_count_or_history"
                    return result
            files = {f.name: f.read_text() for f in work.iterdir() if f.is_file() and not f.is_symlink()}
            if len(files) == len(list(work.iterdir())) and valid(i, case, files, answer):
                result["status"] = "pass"
            else:
                result["failure"] = "acceptance"
        except (OSError, ValueError, KeyError, IndexError, TypeError, RuntimeError,
                SyntaxError, subprocess.TimeoutExpired) as error:
            result["failure"] = type(error).__name__
        finally:
            result.update(elapsed_s=round(time.monotonic() - start, 2),
                          observed=dict(totals), partial=partial or not totals["requests"])
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", type=Path, metavar="MINK_CORE")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    offline()
    if not args.live:
        return
    if sys.platform != "darwin" or not args.output:
        parser.error("live mode requires macOS sandbox-exec and a new --output file")
    binary = args.live.resolve(strict=True)
    config = tomllib.loads((Path.home() / ".minkrc").read_text())
    provider = config["providers"][config["provider"]["default"]]
    model = provider.get("model_aliases", {}).get(provider["model"], provider["model"])
    connection = {"DEEPSEEK_BASE_URL": provider["base_url"],
                  "DEEPSEEK_API_KEY": provider.get("api_key") or os.environ[provider["api_key_env"]]}
    version = subprocess.check_output([binary, "--version"], text=True).strip()
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    with args.output.open("x") as out, ThreadPoolExecutor(max_workers=2) as pool:
        jobs = [pool.submit(run_case, binary, model, connection, i, c)
                for i, c in enumerate(cases(), 1)]
        for job in jobs:
            row = job.result()
            print(json.dumps(dict(row, model=model, version=version, binary_sha256=digest,
                                  fixture=1)), file=out, flush=True)
            print(row["id"], row["status"], row.get("failure", ""), flush=True)
    return int(any(job.result()["status"] != "pass" for job in jobs))


if __name__ == "__main__":
    sys.exit(main())
