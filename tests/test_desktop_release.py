"""Release assets must be installable, complete, and verified before publication."""
import base64
import importlib.util
import json
from pathlib import Path
import re
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("desktop_release", ROOT / "packaging/desktop/release.py")
RELEASE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(RELEASE)


class DesktopRelease(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)

    def test_release_archive_contains_installer_metadata_and_exact_binaries(self):
        binaries = self.root / "bin"
        binaries.mkdir()
        header = bytearray(64)
        header[:6] = b"\x7fELF\x02\x01"
        struct.pack_into("<H", header, 18, 62)
        package = RELEASE.module("package")
        for name in package.BINARIES:
            (binaries / name).write_bytes(header)
            (binaries / name).chmod(0o755)
        manifest = {"format": 1, "version": "0.2.0", "source_commit": "a" * 40,
                    "source_tree": "b" * 40, "source_input_sha256": "c" * 64,
                    "source_dirty": False, "state_schema": 10, "installation_lock": 1,
                    "target": "x86_64-unknown-linux-gnu", "binary_directory": str(binaries),
                    "binary_sha256": {name: package.sha256(binaries / name) for name in package.BINARIES}}
        native = binaries / "native-build.json"
        native.write_text(json.dumps(manifest))
        output = self.root / "assets"
        RELEASE.prepare(native, output, "v0.2.0", {})
        archive = output / "agentdocker-desktop-x86_64-unknown-linux-gnu.tar.gz"
        with tarfile.open(archive) as bundle:
            metadata = json.load(bundle.extractfile("agentdocker-desktop/build.json"))
            self.assertEqual(metadata["source_commit"], manifest["source_commit"])
            self.assertEqual(metadata["state_schema"], 10)
            for name in package.BINARIES:
                self.assertEqual(bundle.extractfile("agentdocker-desktop/bin/" + name).read(), header)
        self.assertTrue((output / (archive.name + ".sha256")).is_file())
        self.assertTrue((output / "manifest-x86_64-unknown-linux-gnu.json").is_file())
        self.assertEqual(len(list(output.iterdir())), 3)
        with self.assertRaisesRegex(ValueError, "matching clean"):
            RELEASE.prepare(native, self.root / "wrong-version", "v0.3.0", {})
        manifest["source_dirty"] = True
        native.write_text(json.dumps(manifest))
        with self.assertRaisesRegex(ValueError, "matching clean"):
            RELEASE.prepare(native, self.root / "dirty", "v0.2.0", {})

    def release_assets(self, version="0.2.0", signed=True):
        feed = RELEASE.module("feed")
        for target in RELEASE.TARGETS:
            mac = target.endswith("darwin")
            archive = self.root / ("agentdocker-desktop-" + target + (".zip" if mac else ".tar.gz"))
            archive.write_bytes(b"test archive")
            value = {"format": 1, "product": "agentdocker", "version": version, "target": target,
                     "source_commit": "a" * 40, "source_tree": "b" * 40, "source_input_sha256": "c" * 64,
                     "source_dirty": False, "state_schema": 10,
                     "signing": "developer-id" if mac and signed else "local-preview" if mac else "checksum",
                     "notarized": mac and signed, "artifacts": {archive.name: feed.checksum(archive)},
                     "size": {"archive_bytes": {archive.name: archive.stat().st_size}}}
            (self.root / ("manifest-" + target + ".json")).write_text(json.dumps(value))

    def test_complete_feed_checks_bytes_and_preserves_prior_feed_on_failure(self):
        self.release_assets()
        output = self.root / "updates.json"
        value = RELEASE.collect(self.root, output, "v0.2.0")
        self.assertEqual(len(value["releases"]), 4)
        self.assertEqual(value["channel"], "stable")
        before = output.read_bytes()
        archive = next(self.root.glob("*.zip"))
        archive.write_bytes(b"corrupted archive")
        with self.assertRaisesRegex(ValueError, "checksum"):
            RELEASE.collect(self.root, output, "v0.2.0")
        self.assertEqual(output.read_bytes(), before)
        next(self.root.glob("manifest-*.json")).unlink()
        with self.assertRaisesRegex(ValueError, "all four"):
            RELEASE.collect(self.root, output, "v0.2.0")
        self.assertEqual(output.read_bytes(), before)

    def test_mac_release_without_credentials_marks_the_bundle_before_signing(self):
        package = RELEASE.module("package")
        feed = RELEASE.module("feed")
        binaries = self.root / "bin"
        binaries.mkdir()
        for name in package.BINARIES:
            (binaries / name).write_bytes(b"fixture")
            (binaries / name).chmod(0o755)
        native = binaries / "native-build.json"
        target = "aarch64-apple-darwin"

        def macos(args, stage, info):
            # Replace only the native bundle tools on a non-Mac test host.
            self.assertEqual(info["signing"], policy)
            self.assertIsNone(args.identity)
            archive = stage / f"agentdocker-desktop-{target}.zip"
            archive.write_bytes(b"archive")
            return binaries, archive, binaries

        for version, policy in (("0.2.0", "ad-hoc"), ("0.2.0-rc.1", "local-preview")):
            native.write_text(json.dumps({
                "format": 1, "version": version, "source_commit": "a" * 40,
                "source_tree": "b" * 40, "source_input_sha256": "c" * 64,
                "source_dirty": False, "state_schema": 10, "target": target,
                "binary_directory": str(binaries),
                "binary_sha256": {n: package.sha256(binaries / n) for n in package.BINARIES},
            }))
            output = self.root / version
            with patch.object(RELEASE, "module", side_effect={"package": package, "feed": feed}.__getitem__), \
                    patch.object(package, "macos", side_effect=macos):
                RELEASE.prepare(native, output, "v" + version, {})
            manifest = output / f"manifest-{target}.json"
            release = feed.generate([manifest], preview="-" in version)["releases"][0]
            self.assertEqual(release["signing"], policy)
            self.assertIs(release["notarized"], False)

    def test_unsigned_preview_cannot_replace_stable_feed(self):
        self.release_assets("0.2.0-rc.1", signed=False)
        output = self.root / "updates.json"
        with self.assertRaisesRegex(ValueError, "filename"):
            RELEASE.collect(self.root, output, "v0.2.0-rc.1")
        self.assertFalse(output.exists())
        value = RELEASE.collect(self.root, self.root / "updates-preview.json", "v0.2.0-rc.1")
        self.assertEqual(value["channel"], "preview")
        with self.assertRaises(ValueError):
            RELEASE.preview("v0.2.0+build-1")
        with self.assertRaises(ValueError):
            RELEASE.version("0.2.0")

    def test_maintenance_and_preview_releases_do_not_move_latest(self):
        latest = {"tag_name": "v0.2.0", "draft": False, "prerelease": False}
        self.assertFalse(RELEASE.publication("v0.1.1", latest))
        self.assertFalse(RELEASE.publication("v0.2.0", latest))
        self.assertFalse(RELEASE.publication("v0.3.0-rc.1", latest))
        self.assertTrue(RELEASE.publication("v0.2.1", latest))
        self.assertTrue(RELEASE.publication("v0.1.0", {"status": "404"}))
        with self.assertRaises(ValueError):
            RELEASE.publication("v0.2.1", {"status": "403"})

    def test_cli_targets_follow_the_non_pull_request_matrix(self):
        workflow = (ROOT / ".github/workflows/cli-release.yml").read_text()
        # The fallback of the matrix expression is what a tag builds.
        matrix = re.search(r"\|\|\s*'(\[.*?\])'\s*\)", workflow)
        self.assertIsNotNone(matrix)
        self.assertCountEqual(RELEASE.CLI_TARGETS, [job["target"] for job in json.loads(matrix[1])])

    def test_only_the_publisher_attests_the_checked_files_before_upload(self):
        workflows = ROOT / ".github/workflows"
        release = (workflows / "release.yml").read_text()
        # Delimit the job by indentation, without adding a YAML dependency.
        before, jobs = release.split("\n  publish:\n", 1)
        publish, after = re.split(r"^  [\w-]+:\s*$", jobs, maxsplit=1, flags=re.MULTILINE)
        restricted = ("id-token: write", "attestations: write", "actions/attest@")
        for item in restricted:
            self.assertEqual(publish.count(item), 1)
            self.assertNotIn(item, before + after)
            for manual in ("desktop.yml", "mac-install.yml", "tap-check.yml"):
                self.assertNotIn(item, (workflows / manual).read_text())
        pin = "uses: actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6"
        attest = publish.index(pin)
        self.assertIn("subject-path: 'dist/*'", publish[attest:].split("      - name:", 1)[0])
        self.assertNotIn("continue-on-error", publish)
        self.assertLess(publish.index('check-assets --tag "$RELEASE_TAG" --directory dist'), attest)
        for mutation in ("gh release create", "gh release upload", "gh release edit"):
            self.assertLess(attest, publish.index(mutation))

    def test_staged_files_and_draft_match_each_release_channel(self):
        self.release_assets()
        for target in RELEASE.CLI_TARGETS:
            (self.root / f"agentdocker-{target}.tar.gz").touch()
        for archive in [*self.root.glob("*.tar.gz"), *self.root.glob("*.zip")]:
            (self.root / (archive.name + ".sha256")).touch()
        (self.root / "agentdocker.rb").touch()
        for tag, feed in (("v0.2.0", "updates.json"), ("v0.2.1-rc.1", "updates-preview.json")):
            with self.subTest(tag=tag):
                (self.root / feed).touch()
                names = {path.name for path in self.root.iterdir()}
                self.assertEqual(len(names), 22)
                self.assertEqual(RELEASE.release_files(tag), names)
                command = [sys.executable, RELEASE.__file__, "check-assets", "--tag", tag]
                subprocess.run([*command, "--directory", self.root], check=True)
                draft = self.root / "draft.json"
                draft.write_text(json.dumps({"tagName": tag, "isDraft": True, "body": "Prepared notes",
                                             "assets": [{"name": name} for name in names]}))
                subprocess.run([*command, "--draft", draft], check=True)
                draft.unlink()
                (self.root / feed).unlink()

    def test_staged_files_reject_missing_extra_and_wrong_channel(self):
        tag = "v0.2.0"
        for name in RELEASE.release_files(tag) - {"updates.json"}:
            (self.root / name).touch()
        with self.assertRaisesRegex(ValueError, "Release files"):
            RELEASE.check_assets(tag, directory=self.root)
        (self.root / "updates-preview.json").touch()
        with self.assertRaisesRegex(ValueError, "Release files"):
            RELEASE.check_assets(tag, directory=self.root)
        (self.root / "updates.json").touch()
        with self.assertRaisesRegex(ValueError, "Release files"):
            RELEASE.check_assets(tag, directory=self.root)

    def test_retry_refuses_stale_draft_assets_or_notes_before_publication(self):
        tag = "v0.2.0-rc.1"
        assets = [{"name": name} for name in RELEASE.release_files(tag)]
        draft = self.root / "draft.json"
        for change in ({"assets": assets[:-1]}, {"assets": assets + [{"name": "old.zip"}]},
                       {"assets": assets + [{"name": "agentdocker-app.rb"}]},
                       {"assets": assets + assets[:1]}, {"isDraft": False}, {"tagName": "v0.1.0"},
                       {"body": "Prepared notes\n<!-- agentdocker-windows-preview -->"}):
            with self.subTest(change=change):
                draft.write_text(json.dumps({"tagName": tag, "isDraft": True, "body": "Prepared notes",
                                             "assets": assets, **change}))
                with self.assertRaisesRegex(ValueError, "Check the draft"):
                    RELEASE.check_assets(tag, draft=draft)

    def test_signing_requires_complete_credentials_and_cleanup_on_package_failure(self):
        self.assertIsNone(RELEASE.signing_config({}))
        self.assertIsNone(RELEASE.signing_config(dict.fromkeys(RELEASE.SIGNING_ENV, "")))
        for key in RELEASE.SIGNING_ENV:
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, "all signing"):
                RELEASE.signing_config({key: "partial"})
        environment = dict.fromkeys(RELEASE.SIGNING_ENV, "test")
        environment.update(MACOS_CERTIFICATE_BASE64=base64.b64encode(b"fixture cert").decode(),
                           MACOS_SIGNING_IDENTITY="Developer ID Application: Fixture",
                           MACOS_CERTIFICATE_PASSWORD="")
        for key in RELEASE.SIGNING_ENV:
            with self.subTest(missing=key), self.assertRaisesRegex(ValueError, "all signing"):
                RELEASE.signing_config({k: v for k, v in environment.items() if k != key})
        calls = []
        def command(*arguments):
            calls.append(arguments)
            if arguments == ("security", "default-keychain", "-d", "user"):
                return '"/fixture/login.keychain-db"'
            if arguments == ("security", "list-keychains", "-d", "user"):
                return '"/fixture/login.keychain-db" "/fixture/other.keychain-db"'
            return ""
        with patch.object(RELEASE, "credential_command", side_effect=command):
            with self.assertRaisesRegex(RuntimeError, "package failed"):
                with RELEASE.signing(environment) as flags:
                    self.assertIn("--notary-profile", flags)
                    raise RuntimeError("package failed")
        self.assertEqual(calls[-3], ("security", "default-keychain", "-d", "user", "-s", "/fixture/login.keychain-db"))
        self.assertEqual(calls[-2], ("security", "list-keychains", "-d", "user", "-s", "/fixture/login.keychain-db", "/fixture/other.keychain-db"))
        self.assertEqual(calls[-1][:2], ("security", "delete-keychain"))
        self.assertFalse(Path(calls[-1][-1]).parent.exists())

    def test_credential_failure_does_not_expose_command_arguments(self):
        arguments = ("security", "import", "private", "-P", "do-not-log")
        with patch.object(RELEASE.subprocess, "run", side_effect=subprocess.TimeoutExpired(arguments, 120)):
            with self.assertRaises(RuntimeError) as raised:
                RELEASE.credential_command(*arguments)
        self.assertNotIn("do-not-log", str(raised.exception))
