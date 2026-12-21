"""Generate a released v2 session, then reopen it with the checkout."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def run_host(binary, home, cycles):
    rss = []
    start = time.monotonic()
    ps = shutil.which("ps") if os.name == "posix" else None
    with subprocess.Popen([binary, home, str(cycles)], cwd=home.parent) as proc:
        while True:
            try:
                proc.wait(timeout=1)
                break
            except subprocess.TimeoutExpired:
                if ps:
                    sample = subprocess.run(
                        [ps, "-o", "rss=", "-p", str(proc.pid)],
                        capture_output=True, text=True,
                    )
                    if sample.stdout.strip().isdigit():
                        rss.append(int(sample.stdout))
        if proc.returncode:
            raise subprocess.CalledProcessError(proc.returncode, proc.args)
    print(f"{binary.name} elapsed_s={time.monotonic() - start:.3f} rss_samples={len(rss)}", flush=True)
    if rss:
        print(f"rss_kib first={rss[0]} midpoint={rss[len(rss)//2]} peak={max(rss)} last={rss[-1]}", flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--cycles", type=int, default=2)
    args = parser.parse_args()
    if args.cycles < 1:
        parser.error("--cycles must be positive")
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
    target.mkdir(parents=True, exist_ok=True)
    rev = subprocess.check_output(["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, text=True)
    dirty = subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT)
    rust = subprocess.check_output(["rustc", "--version"], text=True)
    print(f"commit={rev.strip()} dirty={bool(dirty)} {rust.strip()}", flush=True)
    with tempfile.TemporaryDirectory(dir=target) as tmp:
        root = Path(tmp)
        home = root / "sessions"
        home.mkdir()
        for name, source, cycles in [
            ("baseline", 'version = "=1.0.0-rc.1"', 1),
            ("candidate", "path = " + json.dumps(str(ROOT / "crates/mink-core"), ensure_ascii=False), args.cycles),
        ]:
            project = root / name
            project.mkdir()
            (project / "main.rs").write_bytes((ROOT / "scripts/core-host/main.rs").read_bytes())
            (project / "Cargo.toml").write_text(f"""
[workspace]
[package]
name = "mink-host-{name}"
version = "0.0.0"
edition = "2024"
publish = false
[[bin]]
name = "mink-host-{name}"
path = "main.rs"
[features]
candidate = []
[dependencies]
mink = {{ package = "mink-core", {source}, default-features = false, features = ["runtime"] }}
tokio = {{ version = "1", features = ["rt-multi-thread", "macros"] }}
futures = "0.3"
anyhow = "1"
async-trait = "0.1"
""")
            flags = ["--features", "candidate"] if name == "candidate" else []
            subprocess.run(["cargo", "build", "--target-dir", target, *flags], cwd=project, check=True)
            binary = target / "debug" / f"mink-host-{name}"
            run_host(binary.with_suffix(".exe") if os.name == "nt" else binary, home, cycles)
            history = (home / "sample/conversation.jsonl").read_bytes()
            if name == "baseline":
                fmt = json.loads((home / "sample/session-format.json").read_text())
                if fmt.get("version") != 2:
                    raise RuntimeError(f"baseline did not create session format v2: {fmt}")
                original = history
            elif not history.startswith(original) or len(history) <= len(original):
                raise RuntimeError("prior history changed or new turn missing")


if __name__ == "__main__":
    main()
