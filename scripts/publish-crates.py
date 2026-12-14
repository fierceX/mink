#!/usr/bin/env python3
"""Publish unpublished workspace library crates to crates.io in topological order."""
import argparse
from pathlib import Path
import subprocess
import sys
import time
import tomllib
import urllib.error
import urllib.request

# Keep local path dependencies ahead of their consumers.
PUBLISH_ORDER = ["mink-config", "mink-core", "mink-rim", "mink-goal", "mink-mcp", "mink-trace", "mink-dag"]
INTERNAL_DEPS: dict[str, tuple[str, ...]] = {
    "mink-config": (),
    "mink-core": ("mink-config",),
    "mink-rim": ("mink-core",),
    "mink-goal": ("mink-core",),
    "mink-mcp": ("mink-core", "mink-rim"),
    "mink-trace": ("mink-core",),
    "mink-dag": ("mink-config", "mink-core", "mink-trace"),
}
USER_AGENT = "mink-release-bot (https://github.com/fierceX/mink)"


def crate_version(root: Path, name: str) -> str:
    manifest = tomllib.loads((root / f"crates/{name}/Cargo.toml").read_text())
    return manifest["package"]["version"]


def is_published(name: str, version: str) -> bool:
    url = f"https://crates.io/api/v1/crates/{name}/{version}"
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(req, timeout=20) as resp:
            return resp.status == 200
    except urllib.error.HTTPError as err:
        if err.code == 404:
            return False
        raise


def wait_until_visible(name: str, version: str, timeout_secs: int = 120) -> None:
    deadline = time.monotonic() + timeout_secs
    while time.monotonic() < deadline:
        if is_published(name, version):
            # Give the sparse index a brief moment to catch up with the API.
            time.sleep(5)
            return
        time.sleep(5)
    raise TimeoutError(f"{name} v{version} did not appear on crates.io within {timeout_secs}s")


def publish_pending(
    root: Path,
    dry_run: bool,
    check_published=is_published,
    wait_visible=wait_until_visible,
    runner=subprocess.run,
) -> list[tuple[str, list[str]]]:
    pending: list[tuple[str, str]] = []
    for name in PUBLISH_ORDER:
        version = crate_version(root, name)
        if check_published(name, version):
            print(f"[skip] {name} v{version} is already published on crates.io", flush=True)
        else:
            pending.append((name, version))

    if not pending:
        print("All library crates are already published on crates.io.", flush=True)
        return []

    unpublished = {name for name, _ in pending}
    executed: list[tuple[str, list[str]]] = []
    for idx, (name, version) in enumerate(pending):
        has_unpublished_upstream = any(dep in unpublished for dep in INTERNAL_DEPS[name])
        if dry_run and has_unpublished_upstream:
            cmd = ["cargo", "package", "-p", name, "--locked", "--no-verify"]
            print(
                f"[dry-run] skipping registry verify for {name} v{version} "
                "(upstream not yet on crates.io)",
                flush=True,
            )
        else:
            cmd = ["cargo", "publish", "-p", name, "--locked"]
            if dry_run:
                cmd.append("--dry-run")
            print(f"[publish] {' '.join(cmd)} (v{version})", flush=True)

        runner(cmd, cwd=root, check=True)
        executed.append((name, cmd))

        has_downstream_pending = any(
            name in INTERNAL_DEPS[later_name] for later_name, _ in pending[idx + 1 :]
        )
        if not dry_run and has_downstream_pending:
            print(f"[wait] Waiting for {name} v{version} to appear on crates.io...", flush=True)
            wait_visible(name, version)

    return executed


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dry-run", action="store_true", help="Run cargo publish --dry-run instead of publishing")
    args = parser.parse_args()

    root = Path(__file__).resolve().parent.parent
    publish_pending(root, dry_run=args.dry_run)
    return 0


if __name__ == "__main__":
    sys.exit(main())
