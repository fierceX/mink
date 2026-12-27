import importlib.util
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest

ROOT = Path(__file__).resolve().parent.parent


def module(name):
    spec = importlib.util.spec_from_file_location(name, ROOT / f"scripts/{name}.py")
    result = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(result)
    return result


release = module("check-release")
publish_crates = module("publish-crates")


class VersionTests(unittest.TestCase):
    def _copy_fixture(self, root: Path) -> None:
        files = [
            "Cargo.toml",
            "Cargo.lock",
            "apps/web/package.json",
            "apps/web/package-lock.json",
            "pyproject.toml",
            "README.md",
            "CHANGELOG.md",
            "docs/index.html",
            "docs/integration/rust.md",
            "docs/integration/python.md",
            "docs/start/quickstart.md",
            "docs/start/upgrading.md",
            "docs/development/web-and-site.md",
            ".github/workflows/ci.yml",
        ]
        files += [
            f"crates/{p}/Cargo.toml"
            for p in ["mink-config", "mink-core", "mink-rim", "mink-goal", "mink-mcp", "mink-trace", "mink-dag", "mink-cli", "mink-server", "mink-peer", "mink-relay", "mink-jail-exec"]
        ]
        files += [
            f"crates/{p}/README.md"
            for p in ["mink-config", "mink-core", "mink-rim", "mink-goal", "mink-mcp", "mink-trace", "mink-dag"]
        ]
        for file in files:
            target = root / file
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / file, target)

    def _replace_local_lock_version(self, lock_path: Path, name: str, old: str, new: str) -> None:
        text = lock_path.read_text()
        target = f'name = "{name}"\nversion = "{old}"'
        replacement = f'name = "{name}"\nversion = "{new}"'
        self.assertIn(target, text)
        lock_path.write_text(text.replace(target, replacement, 1))

    def test_optimized_python_still_rejects_the_wrong_tag(self):
        result = subprocess.run(
            [sys.executable, "-O", str(ROOT / "scripts/check-release.py"), "--tag", "v99.0.0"],
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not match", result.stderr)

    def test_repository_and_tag_match(self):
        version = release.check(ROOT)
        py_version = tomllib.loads((ROOT / "pyproject.toml").read_text())["project"]["version"]
        core_version = tomllib.loads((ROOT / "crates/mink-core/Cargo.toml").read_text())["package"]["version"]
        mcp_version = tomllib.loads((ROOT / "crates/mink-mcp/Cargo.toml").read_text())["package"]["version"]

        self.assertEqual(release.check(ROOT, f"v{version}"), version)
        self.assertEqual(release.check(ROOT, f"py-v{py_version}"), version)
        self.assertEqual(release.check(ROOT, f"core-v{core_version}"), version)
        self.assertEqual(release.check(ROOT, f"mink-mcp-v{mcp_version}"), version)

        for bad_tag in ["v99.0.0", "py-v99.0.0", "core-v99.0.0", "mink-mcp-v99.0.0", "unknown-1.0.0"]:
            with self.subTest(bad_tag=bad_tag), self.assertRaises(ValueError):
                release.check(ROOT, bad_tag)

    def test_channel_and_lock_drift_are_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self._copy_fixture(root)
            version = release.check(root)

            for file in ["Cargo.lock", "apps/web/package.json", "apps/web/package-lock.json",
                         "docs/index.html", "CHANGELOG.md"]:
                path = root / file
                original = path.read_text()
                path.write_text(original.replace(version, "99.0.0"))
                with self.subTest(file=file), self.assertRaises(ValueError):
                    release.check(root)
                path.write_text(original)

            pyproject = root / "pyproject.toml"
            original_py = pyproject.read_text()
            py_ver = tomllib.loads(original_py)["project"]["version"]
            pyproject.write_text(original_py.replace(f'version = "{py_ver}"', 'version = "not-semver"', 1))
            with self.assertRaisesRegex(ValueError, "invalid Python version"):
                release.check(root)
            pyproject.write_text(original_py)

            for file in ["README.md", "crates/mink-core/README.md", "docs/integration/rust.md"]:
                path = root / file
                original = path.read_text()
                core_ver = tomllib.loads((root / "crates/mink-core/Cargo.toml").read_text())["package"]["version"]
                core_install = release.core_install_version(core_ver)
                path.write_text(original.replace(f'version = "{core_install}"', 'version = "99.0"'))
                with self.subTest(install_doc=file), self.assertRaises(ValueError):
                    release.check(root)
                path.write_text(original)

            for file in [
                "Cargo.toml",
                "README.md",
                "crates/mink-core/README.md",
                "docs/start/quickstart.md",
                "docs/integration/rust.md",
                "docs/integration/python.md",
                "docs/index.html",
                "docs/development/web-and-site.md",
                ".github/workflows/ci.yml",
            ]:
                path = root / file
                original = path.read_text()
                path.write_text(original.replace("1.99", "1.98"))
                with self.subTest(msrv=file), self.assertRaises(ValueError):
                    release.check(root)
                path.write_text(original)

    def test_python_sdk_version_is_decoupled_from_app_version(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self._copy_fixture(root)
            pyproject = root / "pyproject.toml"
            py_ver = tomllib.loads(pyproject.read_text())["project"]["version"]
            major, minor, patch = py_ver.split("-")[0].split(".")
            bumped = f"{major}.{minor}.{int(patch) + 1}"
            pyproject.write_text(pyproject.read_text().replace(f'version = "{py_ver}"', f'version = "{bumped}"', 1))

            app_version = release.check(root)
            self.assertEqual(release.check(root, f"v{app_version}"), app_version)
            self.assertEqual(release.check(root, f"py-v{bumped}"), app_version)
            with self.assertRaises(ValueError):
                release.check(root, f"py-v{py_ver}")

    def test_library_patch_release_is_decoupled_from_app_version(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self._copy_fixture(root)
            trace_manifest = root / "crates/mink-trace/Cargo.toml"
            trace_ver = tomllib.loads(trace_manifest.read_text())["package"]["version"]
            major, minor, patch = trace_ver.split("-")[0].split(".")
            bumped = f"{major}.{minor}.{int(patch) + 1}"
            trace_manifest.write_text(trace_manifest.read_text().replace(f'version = "{trace_ver}"', f'version = "{bumped}"', 1))
            self._replace_local_lock_version(root / "Cargo.lock", "mink-trace", trace_ver, bumped)
            for doc, old, new in [
                ("README.md", f"crates.io `{trace_ver}`", f"crates.io `{bumped}`"),
                ("docs/start/upgrading.md", f"`mink-trace` (`{trace_ver}`)", f"`mink-trace` (`{bumped}`)"),
                ("docs/integration/rust.md", f"`mink-trace`（`{trace_ver}`）", f"`mink-trace`（`{bumped}`）"),
            ]:
                path = root / doc
                text = path.read_text()
                self.assertIn(old, text)
                path.write_text(text.replace(old, new))

            app_version = release.check(root)
            self.assertEqual(release.check(root, f"v{app_version}"), app_version)
            self.assertEqual(release.check(root, f"mink-trace-v{bumped}"), app_version)

    def test_library_breaking_bump_requires_install_doc_sync(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self._copy_fixture(root)
            core_manifest = root / "crates/mink-core/Cargo.toml"
            core_ver = tomllib.loads(core_manifest.read_text())["package"]["version"]
            major, minor, _ = core_ver.split("-")[0].split(".")
            bumped = f"{major}.{int(minor) + 1}.0"
            core_manifest.write_text(core_manifest.read_text().replace(f'version = "{core_ver}"', f'version = "{bumped}"', 1))
            self._replace_local_lock_version(root / "Cargo.lock", "mink-core", core_ver, bumped)

            with self.assertRaisesRegex(ValueError, "installation version"):
                release.check(root)

    def test_internal_dependency_versions_must_match_workspace(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self._copy_fixture(root)
            goal_manifest = root / "crates/mink-goal/Cargo.toml"
            goal_original = goal_manifest.read_text()
            goal_dep_ver = tomllib.loads(goal_original)["dependencies"]["mink"]["version"]
            goal_manifest.write_text(
                goal_original.replace(
                    f'package = "mink-core", version = "{goal_dep_ver}"',
                    'package = "mink-core", version = "9.9.9"',
                )
            )
            with self.assertRaisesRegex(ValueError, r"mink-goal.*mink-core.*9\.9\.9"):
                release.check(root)
            goal_manifest.write_text(goal_original)

            rim_ver = tomllib.loads((root / "crates/mink-rim/Cargo.toml").read_text())["package"]["version"]
            mcp_manifest = root / "crates/mink-mcp/Cargo.toml"
            mcp_original = mcp_manifest.read_text()
            mcp_manifest.write_text(
                mcp_original.replace(
                    f'mink-rim = {{ version = "{rim_ver}"',
                    'mink-rim = { version = "9.9.9"',
                )
            )
            with self.assertRaisesRegex(ValueError, r"mink-mcp.*mink-rim.*9\.9\.9"):
                release.check(root)
            mcp_manifest.write_text(mcp_original)

    def test_documentation_versions_must_match_workspace(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self._copy_fixture(root)
            goal_ver = tomllib.loads((root / "crates/mink-goal/Cargo.toml").read_text())["package"]["version"]
            goal_install = release.core_install_version(goal_ver)

            readme = root / "crates/mink-goal/README.md"
            readme_original = readme.read_text()
            readme.write_text(readme_original.replace(f'mink-goal = "{goal_install}"', 'mink-goal = "9.9"'))
            with self.assertRaisesRegex(ValueError, r"mink-goal/README\.md.*mink-goal"):
                release.check(root)
            readme.write_text(readme_original)

            rust_doc = root / "docs/integration/rust.md"
            rust_original = rust_doc.read_text()
            rust_doc.write_text(
                rust_original.replace(f'mink-goal   = "{goal_install}"', 'mink-goal   = "9.9"')
            )
            with self.assertRaisesRegex(ValueError, r"docs/integration/rust\.md.*mink-goal"):
                release.check(root)
            rust_doc.write_text(rust_original)

            rust_doc.write_text(rust_original.replace(f"`mink-goal` `{goal_ver}`", "`mink-goal` `9.9.9`"))
            with self.assertRaisesRegex(ValueError, r"docs/integration/rust\.md.*mink-goal"):
                release.check(root)
            rust_doc.write_text(rust_original)

            upgrading = root / "docs/start/upgrading.md"
            upgrading_original = upgrading.read_text()
            upgrading.write_text(upgrading_original.replace(f"`mink-goal` (`{goal_ver}`)", "`mink-goal` (`9.9.9`)"))
            with self.assertRaisesRegex(ValueError, r"docs/start/upgrading\.md.*mink-goal"):
                release.check(root)
            upgrading.write_text(upgrading_original)

            root_readme = root / "README.md"
            readme_original = root_readme.read_text()
            root_readme.write_text(readme_original.replace(f"crates.io `{goal_ver}`", "crates.io `9.9.9`"))
            with self.assertRaisesRegex(ValueError, r"README\.md.*mink-goal"):
                release.check(root)
            root_readme.write_text(readme_original)

    def test_publish_flags_are_enforced(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            self._copy_fixture(root)

            server_manifest = root / "crates/mink-server/Cargo.toml"
            server_orig = server_manifest.read_text()
            server_manifest.write_text(server_orig.replace("publish = false\n", ""))
            with self.assertRaisesRegex(ValueError, "mink-server must set publish = false"):
                release.check(root)
            server_manifest.write_text(server_orig)

            mcp_manifest = root / "crates/mink-mcp/Cargo.toml"
            mcp_orig = mcp_manifest.read_text()
            mcp_manifest.write_text(
                mcp_orig.replace('name = "mink-mcp"\n', 'name = "mink-mcp"\npublish = false\n', 1)
            )
            with self.assertRaisesRegex(ValueError, "mink-mcp must be publishable"):
                release.check(root)


class PublishCratesTests(unittest.TestCase):
    def test_publish_waits_for_pending_dependencies(self):
        commands = []
        waits = []

        def fake_runner(cmd, cwd=None, check=False):
            commands.append((cmd, cwd, check))

        executed = publish_crates.publish_pending(
            ROOT,
            dry_run=False,
            check_published=lambda _name, _ver: False,
            wait_visible=lambda name, ver: waits.append((name, ver)),
            runner=fake_runner,
        )

        self.assertEqual(
            [name for name, _ in executed],
            ["mink-config", "mink-core", "mink-rim", "mink-goal", "mink-mcp", "mink-trace", "mink-dag"],
        )
        self.assertEqual([name for name, _ in waits], ["mink-config", "mink-core", "mink-rim", "mink-trace"])
        for _, cmd in executed:
            self.assertEqual(cmd[:2], ["cargo", "publish"])
            self.assertIn("--locked", cmd)

    def test_dry_run_when_core_unpublished_packages_downstream_without_verify(self):
        waits = []
        executed = publish_crates.publish_pending(
            ROOT,
            dry_run=True,
            check_published=lambda _name, _ver: False,
            wait_visible=lambda name, ver: waits.append((name, ver)),
            runner=lambda *_args, **_kwargs: None,
        )

        self.assertEqual(waits, [])
        by_name = dict(executed)
        self.assertEqual(by_name["mink-config"], ["cargo", "publish", "-p", "mink-config", "--locked", "--dry-run"])
        for downstream in ["mink-core", "mink-rim", "mink-goal", "mink-mcp", "mink-trace", "mink-dag"]:
            self.assertEqual(
                by_name[downstream],
                ["cargo", "package", "-p", downstream, "--locked", "--no-verify"],
            )

    def test_dry_run_when_core_published_and_rim_unpublished(self):
        executed = publish_crates.publish_pending(
            ROOT,
            dry_run=True,
            check_published=lambda name, _ver: name == "mink-core",
            wait_visible=lambda *_args: None,
            runner=lambda *_args, **_kwargs: None,
        )

        by_name = dict(executed)
        self.assertNotIn("mink-core", by_name)
        for direct_dep in ["mink-rim", "mink-goal", "mink-trace"]:
            self.assertEqual(
                by_name[direct_dep],
                ["cargo", "publish", "-p", direct_dep, "--locked", "--dry-run"],
            )
        self.assertEqual(
            by_name["mink-mcp"],
            ["cargo", "package", "-p", "mink-mcp", "--locked", "--no-verify"],
        )

    def test_dry_run_when_core_and_rim_published_verifies_mcp(self):
        executed = publish_crates.publish_pending(
            ROOT,
            dry_run=True,
            check_published=lambda name, _ver: name in {"mink-core", "mink-rim"},
            wait_visible=lambda *_args: None,
            runner=lambda *_args, **_kwargs: None,
        )

        by_name = dict(executed)
        self.assertEqual(
            by_name["mink-mcp"],
            ["cargo", "publish", "-p", "mink-mcp", "--locked", "--dry-run"],
        )


if __name__ == "__main__":
    unittest.main()
