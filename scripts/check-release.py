#!/usr/bin/env python3
"""Validate release versions across the v* application line and crates.io libraries."""
import argparse
from pathlib import Path
import re
import tomllib

SEMVER_RE = re.compile(r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?")
LIB_CRATES = ["mink-core", "mink-rim", "mink-goal", "mink-mcp", "mink-trace"]
APP_CRATES = ["mink-cli", "mink-server"]


def require(condition, message):
    if not condition:
        raise ValueError(message)


def check(root: Path, tag: str | None = None) -> str:
    cargo = tomllib.loads((root / "Cargo.toml").read_text())
    app_version = cargo["workspace"]["package"]["version"]
    require(SEMVER_RE.fullmatch(app_version), f"invalid version: {app_version}")
    minimum_rust = cargo["workspace"]["package"]["rust-version"]
    require(minimum_rust == "1.99", "MSRV mismatch")
    for file in [
        "README.md",
        "crates/mink-core/README.md",
        "docs/start/quickstart.md",
        "docs/integration/rust.md",
        "docs/integration/python.md",
        "docs/index.html",
        "docs/development/web-and-site.md",
    ]:
        require(f"Rust {minimum_rust}" in (root / file).read_text(), f"documented MSRV: {file}")
    workflow = (root / ".github/workflows/ci.yml").read_text()
    require(f"dtolnay/rust-toolchain@{minimum_rust}.0" in workflow, "CI MSRV toolchain")
    if tag is not None:
        require(tag == f"v{app_version}", f"tag {tag!r} does not match v{app_version}")

    expected_versions: dict[str, str] = {}
    for name in APP_CRATES:
        package = tomllib.loads((root / f"crates/{name}/Cargo.toml").read_text())
        require(package["package"]["version"] == {"workspace": True}, f"{name} version inheritance")
        require(package["package"]["rust-version"] == {"workspace": True}, f"{name} MSRV inheritance")
        require(package["package"].get("publish") is False, f"{name} must set publish = false")
        expected_versions[name] = app_version

    for name in LIB_CRATES:
        package = tomllib.loads((root / f"crates/{name}/Cargo.toml").read_text())
        lib_version = package["package"]["version"]
        require(
            isinstance(lib_version, str) and SEMVER_RE.fullmatch(lib_version),
            f"{name} must declare an explicit SemVer version: {lib_version!r}",
        )
        require(package["package"]["rust-version"] == {"workspace": True}, f"{name} MSRV inheritance")
        require(package["package"].get("publish") is not False, f"{name} must be publishable")
        expected_versions[name] = lib_version

    packages = tomllib.loads((root / "Cargo.lock").read_text())["package"]
    for name, expected in expected_versions.items():
        matches = [p for p in packages if p["name"] == name and "source" not in p]
        require(len(matches) == 1 and matches[0]["version"] == expected, f"{name} lock version")

    require(tomllib.loads((root / "pyproject.toml").read_text())["project"]["version"] == app_version, "Python version")
    index = (root / "docs/index.html").read_text()
    require(f'<span class="brand-version">v{app_version}</span>' in index, "homepage version")

    core_minor = ".".join(expected_versions["mink-core"].split(".")[:2])
    for file in ["README.md", "crates/mink-core/README.md", "docs/integration/rust.md", "docs/index.html"]:
        examples = re.findall(r'package = "mink-core", version = "([^"]+)"', (root / file).read_text())
        require(examples and set(examples) == {core_minor}, f"installation version: {file}")

    changelog = (root / "CHANGELOG.md").read_text()
    require(re.search(rf"^## v{re.escape(app_version)} \(\d{{4}}-\d{{2}}-\d{{2}}\)$", changelog, re.M), "missing release notes")
    return app_version


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag")
    args = parser.parse_args()
    version = check(Path(__file__).resolve().parent.parent, args.tag)
    print(f"Release versions match: {version}")
