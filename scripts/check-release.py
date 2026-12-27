#!/usr/bin/env python3
"""Validate release versions across v* app, py-v* Python SDK, and core-v*/mink-*-v* crates."""
import argparse
import json
from pathlib import Path
import re
import tomllib

SEMVER_RE = re.compile(r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?")
LIB_CRATES = ["mink-config", "mink-core", "mink-rim", "mink-goal", "mink-mcp", "mink-trace", "mink-dag"]
APP_CRATES = ["mink-cli", "mink-server"]
INTERNAL_CRATES = ["mink-peer", "mink-relay", "mink-jail-exec"]


def require(condition, message):
    if not condition:
        raise ValueError(message)


def install_version(version: str) -> str:
    if "-" in version:
        return version
    return ".".join(version.split(".")[:2])


def core_install_version(core_version: str) -> str:
    return install_version(core_version)


def _prerelease_key(value: str) -> tuple:
    if not value:
        return (1,)
    key = [(0,)]
    for identifier in value.split("."):
        if identifier.isdigit():
            key.append((0, int(identifier)))
        else:
            key.append((1, identifier))
    return tuple(key)


def requirement_accepts(requirement: str, version: str) -> bool:
    """Return whether a caret-style requirement accepts the workspace version."""
    req = requirement.removeprefix("^")
    if req.startswith(("~", "=", ">", "<")):
        return False
    req_base, _, req_pre = req.partition("-")
    ver_base, _, ver_pre = version.partition("-")
    try:
        req_parts = [int(part) for part in req_base.split(".")]
        ver_parts = [int(part) for part in ver_base.split(".")]
    except ValueError:
        return False
    while len(req_parts) < 3:
        req_parts.append(0)
    if len(req_parts) != 3 or len(ver_parts) != 3:
        return False
    if tuple(ver_parts) < tuple(req_parts):
        return False
    major, minor, patch = req_parts
    if major > 0:
        compatible = ver_parts[0] == major
    elif minor > 0:
        compatible = ver_parts[:2] == [0, minor]
    else:
        compatible = ver_parts[:3] == [0, 0, patch]
    if not compatible:
        return False
    if req_pre or ver_pre:
        return ver_base == req_base and _prerelease_key(ver_pre) >= _prerelease_key(req_pre)
    return True


def _validate_tag(
    tag: str,
    app_version: str,
    py_version: str,
    lib_versions: dict[str, str],
) -> None:
    if tag.startswith("py-v"):
        expected = f"py-v{py_version}"
        require(tag == expected, f"tag {tag!r} does not match {expected}")
        return
    if tag.startswith("core-v"):
        expected = f"core-v{lib_versions['mink-core']}"
        require(tag == expected, f"tag {tag!r} does not match {expected}")
        return
    for name in LIB_CRATES:
        prefix = f"{name}-v"
        if tag.startswith(prefix):
            expected = f"{prefix}{lib_versions[name]}"
            require(tag == expected, f"tag {tag!r} does not match {expected}")
            return
    if tag.startswith("v"):
        expected = f"v{app_version}"
        require(tag == expected, f"tag {tag!r} does not match {expected}")
        return
    raise ValueError(
        f"unsupported release tag {tag!r} "
        "(expected v<app>, py-v<sdk>, core-v<core>, or <crate>-v<ver>)"
    )


def check(root: Path, tag: str | None = None) -> str:
    cargo = tomllib.loads((root / "Cargo.toml").read_text())
    app_version = cargo["workspace"]["package"]["version"]
    require(SEMVER_RE.fullmatch(app_version), f"invalid version: {app_version}")
    web = root / "apps/web"
    manifest = json.loads((web / "package.json").read_text())
    lock = json.loads((web / "package-lock.json").read_text())
    require(manifest["version"] == app_version, "Web manifest version mismatch")
    require(lock["version"] == lock["packages"][""]["version"] == app_version,
            "Web lock version mismatch")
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

    expected_versions: dict[str, str] = {}
    for name in APP_CRATES:
        package = tomllib.loads((root / f"crates/{name}/Cargo.toml").read_text())
        require(package["package"]["version"] == {"workspace": True}, f"{name} version inheritance")
        require(package["package"]["rust-version"] == {"workspace": True}, f"{name} MSRV inheritance")
        require(package["package"].get("publish") is False, f"{name} must set publish = false")
        expected_versions[name] = app_version

    for name in INTERNAL_CRATES:
        package = tomllib.loads((root / f"crates/{name}/Cargo.toml").read_text())
        internal_version = package["package"]["version"]
        require(
            isinstance(internal_version, str) and SEMVER_RE.fullmatch(internal_version),
            f"{name} must declare an explicit SemVer version: {internal_version!r}",
        )
        require(package["package"]["rust-version"] == {"workspace": True}, f"{name} MSRV inheritance")
        require(package["package"].get("publish") is False, f"{name} must set publish = false")
        expected_versions[name] = internal_version

    lib_versions: dict[str, str] = {}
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
        lib_versions[name] = lib_version

    packages = tomllib.loads((root / "Cargo.lock").read_text())["package"]
    for name, expected in expected_versions.items():
        matches = [p for p in packages if p["name"] == name and "source" not in p]
        require(len(matches) == 1 and matches[0]["version"] == expected, f"{name} lock version")

    py_version = tomllib.loads((root / "pyproject.toml").read_text())["project"]["version"]
    require(
        isinstance(py_version, str) and SEMVER_RE.fullmatch(py_version),
        f"invalid Python version: {py_version!r}",
    )

    if tag is not None:
        _validate_tag(tag, app_version, py_version, lib_versions)

    index = (root / "docs/index.html").read_text()
    require(f'<span class="brand-version">v{app_version}</span>' in index, "homepage version")

    core_install = core_install_version(expected_versions["mink-core"])
    for file in ["README.md", "crates/mink-core/README.md", "docs/integration/rust.md"]:
        examples = re.findall(r'package = "mink-core", version = "([^"]+)"', (root / file).read_text())
        require(examples and set(examples) == {core_install}, f"installation version: {file}")

    _check_internal_dependency_versions(root, expected_versions, lib_versions)
    _check_document_versions(root, expected_versions)

    changelog = (root / "CHANGELOG.md").read_text()
    require(re.search(rf"^## v{re.escape(app_version)} \(\d{{4}}-\d{{2}}-\d{{2}}\)$", changelog, re.M), "missing release notes")
    return app_version


def _check_internal_dependency_versions(
    root: Path, expected_versions: dict[str, str], lib_versions: dict[str, str]
) -> None:
    manifests = {
        name: tomllib.loads((root / f"crates/{name}/Cargo.toml").read_text())
        for name in LIB_CRATES + APP_CRATES + INTERNAL_CRATES
    }
    for name, manifest in manifests.items():
        for section in ("dependencies", "dev-dependencies", "build-dependencies"):
            for key, dep in manifest.get(section, {}).items():
                if not isinstance(dep, dict) or "path" not in dep:
                    continue
                target = dep.get("package", key)
                if target not in expected_versions:
                    continue
                expected = expected_versions[target]
                if "version" not in dep:
                    require(
                        name not in lib_versions,
                        f"{name} must pin a version on path dependency {key} ({target})",
                    )
                    continue
                require(
                    requirement_accepts(dep["version"], expected),
                    f"{name} dependency {key} ({target}) version {dep['version']!r} "
                    f"must accept workspace {expected!r}",
                )


def _check_document_versions(root: Path, expected_versions: dict[str, str]) -> None:
    readme = root / "README.md"
    table_pattern = re.compile(
        r"^\| \[crates/(mink-[a-z]+)\]\([^)]+\) \| (?:crates\.io|应用线|内部包|内嵌前端) `([^`]+)`",
        re.M,
    )
    for match in table_pattern.finditer(readme.read_text()):
        name, mentioned = match.groups()
        expected = expected_versions.get(name)
        if expected is None:
            continue
        if mentioned.startswith("v"):
            mentioned = mentioned[1:]
        require(
            mentioned == expected,
            f"README.md: {name} table version {mentioned!r} != workspace {expected!r}",
        )

    doc_files = [readme]
    doc_files.extend(
        root / f"crates/{name}/README.md"
        for name in LIB_CRATES
        if (root / f"crates/{name}/README.md").exists()
    )
    docs_dir = root / "docs"
    if docs_dir.exists():
        doc_files.extend(sorted(docs_dir.rglob("*.md")))

    header_pattern = re.compile(
        r"`(mink-[a-z]+)`\s*(?:[（(]\s*)?`(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)`"
    )
    snippet_pattern = re.compile(
        r"^\s*(mink-[a-z]+)\s*=\s*(?:\"([^\"]+)\"|\{[^}]*\bversion\s*=\s*\"([^\"]+)\"[^}]*\})",
        re.M,
    )
    for path in doc_files:
        text = path.read_text()
        relative = path.relative_to(root).as_posix()
        for match in header_pattern.finditer(text):
            name, mentioned = match.groups()
            expected = expected_versions.get(name)
            if expected is None:
                continue
            require(
                mentioned == expected,
                f"{relative}: {name} version {mentioned!r} != workspace {expected!r}",
            )
        for match in snippet_pattern.finditer(text):
            name = match.group(1)
            requirement = match.group(2) or match.group(3)
            expected = expected_versions.get(name)
            if expected is None:
                continue
            accepted = {expected, install_version(expected)}
            require(
                requirement in accepted,
                f"{relative}: {name} install requirement {requirement!r} "
                f"must be one of {sorted(accepted)}",
            )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag")
    args = parser.parse_args()
    version = check(Path(__file__).resolve().parent.parent, args.tag)
    print(f"Release versions match: {version}")
