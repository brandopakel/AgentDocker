"""Exercise install.sh with local archive fixtures; no network or user install."""
import hashlib
import importlib.util
import io
import os
from pathlib import Path
import struct
import subprocess
import tarfile
import tempfile
import unittest
import zipfile
import zlib

ROOT = Path(__file__).resolve().parents[1]

# Stands in for the download: serves the checksum file and the archive
# from whatever the environment points at.
CURL_STUB = """#!/bin/sh
if [ -n "${TEST_REQUESTS:-}" ]; then
  printf '%s\\n' "$*" >> "$TEST_REQUESTS"
fi
# Serves the fixture for any URL; with -w it also prints an HTTP status the
# way curl does, and a failing status writes no file.
wants_status=""
for arg in "$@"; do
  case "$arg" in https://*) url="$arg";; -w) wants_status=1;; esac
  if [ "${previous:-}" = "-o" ]; then output="$arg"; fi
  previous="$arg"
done
status=200
case "$url" in
  *.sha256) [ "$TEST_MODE" != missing ] || exit 22; cp "$TEST_CHECKSUM" "$output" ;;
  *desktop*)
    case "$TEST_MODE" in
      nodesktop) status=404 ;;
      forbidden) status=403 ;;
      *) cp "$TEST_ARCHIVE" "$output" ;;
    esac ;;
  *) cp "$TEST_ARCHIVE" "$output" ;;
esac
[ -n "$wants_status" ] && printf '%s' "$status"
[ "$status" = 200 ] || [ -n "$wants_status" ] || exit 22
exit 0
"""


def _read_png(path):
    """Rows of RGBA bytes from one of our own PNGs.

    Only handles what `scripts/icon.py` writes — 8-bit RGBA, one IDAT,
    no row filtering — which is the point: a decoder that accepts more
    would also accept a file the icon script never produces.
    """
    raw = path.read_bytes()
    pos, size, idat = 8, 0, b""
    while pos < len(raw):
        length = struct.unpack(">I", raw[pos : pos + 4])[0]
        kind = raw[pos + 4 : pos + 8]
        body = raw[pos + 8 : pos + 8 + length]
        if kind == b"IHDR":
            size = struct.unpack(">I", body[:4])[0]
        elif kind == b"IDAT":
            idat += body
        pos += 12 + length
    data = zlib.decompress(idat)
    stride = size * 4
    rows = []
    for y in range(size):
        start = y * (stride + 1)
        assert data[start] == 0, "the icon script writes unfiltered rows"
        rows.append(data[start + 1 : start + 1 + stride])
    return rows, size


class InstallerTests(unittest.TestCase):
    def test_checksum_controls_installation(self):
        for mode in ["valid", "mismatch", "missing", "malformed"]:
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                archive = root / "fixture.tar.gz"
                with tarfile.open(archive, "w:gz") as tar:
                    for name in ["agentd", "agentdocker"]:
                        data = b"#!/bin/sh\nexit 0\n"
                        info = tarfile.TarInfo(name)
                        info.size = len(data)
                        tar.addfile(info, io.BytesIO(data))
                checksums = root / "checksum"
                digest = hashlib.sha256(archive.read_bytes()).hexdigest()
                checksums.write_text((digest if mode == "valid" else "0" * 64 if mode == "mismatch" else "broken") + "  fixture.tar.gz\n")
                mock = root / "mock"
                mock.mkdir()
                curl = mock / "curl"
                curl.write_text(CURL_STUB)
                curl.chmod(0o755)
                install = root / "installed"
                install.mkdir()
                (install / "agentd").write_text("existing")
                # A private home, so the machine's own installation cannot
                # decide the outcome.
                home = root / "home"
                home.mkdir()
                env = dict(os.environ, PATH=str(mock) + ":" + os.environ["PATH"], TEST_MODE=mode,
                           TEST_CHECKSUM=str(checksums), TEST_ARCHIVE=str(archive), AGENTDOCKER_INSTALL_DIR=str(install),
                           AGENTDOCKER_INSTALL="cli", HOME=str(home))
                result = subprocess.run(["sh", str(ROOT / "install.sh")], env=env, capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, mode == "valid", result.stderr)
                self.assertEqual((install / "agentd").read_text(), "#!/bin/sh\nexit 0\n" if mode == "valid" else "existing")

    def test_macos_archive_installs_the_app_bundle(self):
        """The bundle is what macOS reads the name and the icon from, so an
        archive that carries one must end up with it in Applications — and
        an archive that does not must still install cleanly."""
        for carries_bundle in [True, False]:
            with self.subTest(bundle=carries_bundle), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                archive = root / "fixture.tar.gz"
                with tarfile.open(archive, "w:gz") as tar:
                    for name in ["agentd", "agentdocker", "agentdocker-ui"]:
                        data = b"#!/bin/sh\nexit 0\n"
                        info = tarfile.TarInfo(name)
                        info.size = len(data)
                        tar.addfile(info, io.BytesIO(data))
                    if carries_bundle:
                        plist = b"<plist></plist>\n"
                        for name, data in [
                            ("AgentDocker.app/Contents/Info.plist", plist),
                            ("AgentDocker.app/Contents/MacOS/AgentDocker", b"#!/bin/sh\nexit 0\n"),
                        ]:
                            info = tarfile.TarInfo(name)
                            info.size = len(data)
                            tar.addfile(info, io.BytesIO(data))
                checksums = root / "checksum"
                checksums.write_text(
                    hashlib.sha256(archive.read_bytes()).hexdigest() + "  fixture.tar.gz\n"
                )
                mock = root / "mock"
                mock.mkdir()
                curl = mock / "curl"
                curl.write_text(CURL_STUB)
                curl.chmod(0o755)
                install = root / "installed"
                install.mkdir()
                # A home of its own: the installer writes into
                # $HOME/Applications and a test must not touch the real one.
                home = root / "home"
                home.mkdir()
                env = dict(
                    os.environ,
                    PATH=str(mock) + ":" + os.environ["PATH"],
                    TEST_MODE="valid",
                    TEST_CHECKSUM=str(checksums),
                    TEST_ARCHIVE=str(archive),
                    AGENTDOCKER_INSTALL_DIR=str(install),
                    AGENTDOCKER_INSTALL="cli",
                    HOME=str(home),
                )
                result = subprocess.run(
                    ["sh", str(ROOT / "install.sh")], env=env, capture_output=True, text=True
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                bundled = home / "Applications/AgentDocker.app/Contents/MacOS/AgentDocker"
                self.assertEqual(bundled.exists(), carries_bundle, result.stdout)
                self.assertTrue((install / "agentdocker-ui").exists(), result.stdout)

    def _valid_fixture(self, root, carries_bundle=True):
        """A downloadable archive, its checksum, a curl stub that serves
        both, and a private home and install directory: everything the
        installer needs to run for real without the network."""
        archive = root / "fixture.tar.gz"
        with tarfile.open(archive, "w:gz") as tar:
            entries = [(name, b"#!/bin/sh\nexit 0\n") for name in ["agentd", "agentdocker", "agentdocker-ui"]]
            if carries_bundle:
                entries += [
                    ("AgentDocker.app/Contents/Info.plist", b"<plist></plist>\n"),
                    ("AgentDocker.app/Contents/MacOS/AgentDocker", b"#!/bin/sh\nexit 0\n"),
                ]
            for name, data in entries:
                info = tarfile.TarInfo(name)
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
        checksums = root / "checksum"
        checksums.write_text(hashlib.sha256(archive.read_bytes()).hexdigest() + "  fixture.tar.gz\n")
        mock = root / "mock"
        mock.mkdir()
        curl = mock / "curl"
        curl.write_text(CURL_STUB)
        curl.chmod(0o755)
        install = root / "installed"
        install.mkdir()
        home = root / "home"
        home.mkdir()
        env = dict(
            os.environ,
            PATH=str(mock) + ":" + os.environ["PATH"],
            TEST_MODE="valid",
            TEST_CHECKSUM=str(checksums),
            TEST_ARCHIVE=str(archive),
            AGENTDOCKER_INSTALL_DIR=str(install),
            AGENTDOCKER_INSTALL="cli",
            HOME=str(home),
        )
        return env, install, home

    def _desktop_fixture(self, root, platform, with_payload=True):
        """A desktop archive whose `agentdocker` is a stub that records how
        it was invoked, plus a curl stub serving it and, for Linux, a uname
        stub so the macOS test host takes the Linux path."""
        record = root / "record"
        stub = f"#!/bin/sh\nprintf '%s\\n' \"$@\" > {record}\nexit 0\n".encode()
        if platform == "Darwin":
            archive = root / "fixture.zip"
            with zipfile.ZipFile(archive, "w") as zf:
                for name, data, mode in [
                    ("AgentDocker.app/Contents/Info.plist", b"<plist></plist>\n", 0o644),
                    ("AgentDocker.app/Contents/MacOS/agentdocker", stub, 0o755),
                    ("AgentDocker.app/Contents/MacOS/agentd", stub, 0o755),
                    ("AgentDocker.app/Contents/Resources/build.json", b"{}\n", 0o644),
                ]:
                    info = zipfile.ZipInfo(name)
                    info.create_system = 3  # Unix, so the mode below is honoured
                    info.external_attr = (0o100000 | mode) << 16  # a regular file with this mode
                    zf.writestr(info, data)
        else:
            archive = root / "fixture.tar.gz"
            entries = [
                ("agentdocker-desktop/bin/agentdocker", stub, 0o755),
                ("agentdocker-desktop/bin/agentd", stub, 0o755),
                ("agentdocker-desktop/build.json", b"{}\n", 0o644),
            ]
            if not with_payload:
                entries = [("agentdocker", stub, 0o755), ("agentd", stub, 0o755)]
            with tarfile.open(archive, "w:gz") as tar:
                for name, data, mode in entries:
                    info = tarfile.TarInfo(name)
                    info.size = len(data)
                    info.mode = mode
                    tar.addfile(info, io.BytesIO(data))
        checksums = root / "checksum"
        checksums.write_text(hashlib.sha256(archive.read_bytes()).hexdigest() + "  " + archive.name + "\n")
        mock = root / "mock"
        mock.mkdir()
        curl = mock / "curl"
        curl.write_text(CURL_STUB)
        curl.chmod(0o755)
        # The route is chosen from uname, so the test host's own answer
        # must not decide which platform is being exercised.
        machine = "arm64" if platform == "Darwin" else "x86_64"
        uname = mock / "uname"
        uname.write_text(f"#!/bin/sh\ncase \"$1\" in -s) echo {platform} ;; -m) echo {machine} ;; esac\n")
        uname.chmod(0o755)
        home = root / "home"
        home.mkdir()
        env = dict(
            os.environ,
            PATH=str(mock) + ":" + os.environ["PATH"],
            TEST_MODE="valid",
            TEST_CHECKSUM=str(checksums),
            TEST_ARCHIVE=str(archive),
            HOME=str(home),
        )
        return env, record

    def test_desktop_route_delegates_to_the_managed_installer(self):
        """The default route on a Mac, and the opt-in route on Linux, never
        copies files by hand: it downloads the desktop archive, verifies
        it, and runs the app's own installer from inside the payload, so
        rollback and in-app updates work from the first install."""
        for platform, force in [("Darwin", None), ("Linux", "desktop")]:
            with self.subTest(platform=platform), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                env, record = self._desktop_fixture(root, platform)
                if force:
                    env["AGENTDOCKER_INSTALL"] = force
                result = subprocess.run(
                    ["sh", str(ROOT / "install.sh")], env=env, capture_output=True, text=True
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                argv = record.read_text().splitlines()
                self.assertEqual(argv[:3], ["desktop", "install", "--from"])
                payload = Path(argv[3])
                self.assertEqual(payload.name, "AgentDocker.app" if platform == "Darwin" else "agentdocker-desktop")
                self.assertEqual(argv[4:], ["--local-preview"])
                self.assertIn("desktop update", result.stdout)
                self.assertFalse((root / "home/Applications").exists(), "nothing copied by hand")
                self.assertFalse((root / "home/.local/bin").exists(), "nothing copied by hand")

    def test_the_daemon_is_installed_as_a_link_to_the_cli(self):
        """agentd is agentdocker under the daemon's name: an archive carrying
        it as a link (or a copy of the same bytes) installs one file under
        both names. An earlier release's separate daemon stays separate."""
        for daemon in ["link", "copy", "separate", "absent"]:
            with self.subTest(daemon=daemon), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                env, install, _ = self._valid_fixture(root, carries_bundle=False)
                archive = Path(env["TEST_ARCHIVE"])
                cli = b"#!/bin/sh\necho one program\n"
                with tarfile.open(archive, "w:gz") as tar:
                    info = tarfile.TarInfo("agentdocker")
                    info.size, info.mode = len(cli), 0o755
                    tar.addfile(info, io.BytesIO(cli))
                    if daemon == "link":
                        info = tarfile.TarInfo("agentd")
                        info.type, info.linkname, info.mode = tarfile.LNKTYPE, "agentdocker", 0o755
                        tar.addfile(info)
                    elif daemon != "absent":
                        data = cli if daemon == "copy" else b"#!/bin/sh\necho older daemon\n"
                        info = tarfile.TarInfo("agentd")
                        info.size, info.mode = len(data), 0o755
                        tar.addfile(info, io.BytesIO(data))
                Path(env["TEST_CHECKSUM"]).write_text(
                    hashlib.sha256(archive.read_bytes()).hexdigest() + "  fixture.tar.gz\n")
                result = subprocess.run(["sh", str(ROOT / "install.sh")], env=env, capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual((install / "agentdocker").read_bytes(), cli)
                linked = (install / "agentd").samefile(install / "agentdocker")
                self.assertEqual(linked, daemon != "separate")
                if daemon == "separate":
                    self.assertIn(b"older daemon", (install / "agentd").read_bytes())

    def test_truncated_script_never_starts_the_installer(self):
        lines = (ROOT / "install.sh").read_text().splitlines(keepends=True)
        self.assertEqual(lines[-1].strip(), 'main "$@"')
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env, install, home = self._valid_fixture(root, carries_bundle=False)
            requests = root / "requests"
            env["TEST_REQUESTS"] = str(requests)
            previous = install / "agentdocker"
            previous.write_text("existing install")
            for cut in range(len(lines)):
                with self.subTest(lines=cut):
                    # A partial function may be a syntax error. Neither that
                    # nor a complete definition should execute the body.
                    subprocess.run(["sh"], env=env, input="".join(lines[:cut]),
                                   capture_output=True, text=True, timeout=5)
                    self.assertFalse(requests.exists())
                    self.assertEqual(list(install.iterdir()), [previous])
                    self.assertEqual(previous.read_text(), "existing install")
                    self.assertEqual(list(home.iterdir()), [])

    def test_desktop_route_falls_back_to_the_commands_when_a_release_has_none(self):
        """v0.1.0 predates the desktop archives. The default Mac route must
        still install something useful from it, and say why."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env, install, home = self._valid_fixture(root, carries_bundle=False)
            env["AGENTDOCKER_INSTALL"] = "desktop"
            env["TEST_MODE"] = "nodesktop"
            requests = root / "requests"
            env["TEST_REQUESTS"] = str(requests)
            result = subprocess.run(
                ["sh", str(ROOT / "install.sh")], env=env, capture_output=True, text=True
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("no desktop archive", result.stdout)
            # Desktop archive, commands fallback and its checksum.
            calls = requests.read_text().splitlines()
            self.assertEqual(len(calls), 3)
            for call in calls:
                self.assertEqual(call.split()[:7], [
                    "--proto", "=https", "--proto-redir", "=https",
                    "--tlsv1.2", "--max-redirs", "5",
                ])
            self.assertEqual((install / "agentd").read_text(), "#!/bin/sh\nexit 0\n")
            # A pinned version is not second-guessed.
            env["AGENTDOCKER_VERSION"] = "v0.9.9"
            result = subprocess.run(
                ["sh", str(ROOT / "install.sh")], env=env, capture_output=True, text=True
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("download failed (HTTP 404)", result.stderr)
            # Any failure other than a definite 404 never changes the route.
            del env["AGENTDOCKER_VERSION"]
            env["TEST_MODE"] = "forbidden"
            result = subprocess.run(
                ["sh", str(ROOT / "install.sh")], env=env, capture_output=True, text=True
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("download failed (HTTP 403)", result.stderr)
            self.assertNotIn("installing the commands", result.stdout)

    def test_desktop_route_refuses_an_archive_without_the_payload(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env, record = self._desktop_fixture(root, "Linux", with_payload=False)
            env["AGENTDOCKER_INSTALL"] = "desktop"
            result = subprocess.run(
                ["sh", str(ROOT / "install.sh")], env=env, capture_output=True, text=True
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("does not carry the desktop payload", result.stderr)
            self.assertFalse(record.exists(), "the stub was never run")
            self.assertFalse((root / "home/.local").exists())

    def test_refuses_to_overwrite_a_managed_installation(self):
        """`agentdocker desktop install` owns its launchers through links into
        its retained versions and leaves ~/Applications/AgentDocker.app as a
        link to the system copy. Copying files over either would break that
        installation, so the installer must refuse before writing anything
        and say which command updates it instead."""
        for managed in ["launcher", "bundle"]:
            with self.subTest(managed=managed), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                env, install, home = self._valid_fixture(root)
                payload = home / ".local/share/agentdocker/desktop/current/payload/Contents/MacOS"
                payload.mkdir(parents=True)
                (payload / "agentdocker").write_text("managed")
                if managed == "launcher":
                    (install / "agentdocker").symlink_to(payload / "agentdocker")
                else:
                    (home / "Applications").mkdir()
                    (home / "Applications/AgentDocker.app").symlink_to("/Applications/AgentDocker.app")
                result = subprocess.run(
                    ["sh", str(ROOT / "install.sh")], env=env, capture_output=True, text=True
                )
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("managed desktop installation", result.stderr)
                self.assertIn("agentdocker desktop update", result.stderr)
                self.assertFalse((install / "agentd").exists(), "nothing was installed")
                if managed == "launcher":
                    self.assertTrue((install / "agentdocker").is_symlink(), "the link is intact")
                    self.assertEqual((payload / "agentdocker").read_text(), "managed")
                else:
                    self.assertTrue((home / "Applications/AgentDocker.app").is_symlink())

    def test_bundle_replacement_keeps_the_previous_bundle(self):
        """Replacing the bundle used to be `rm -rf` then `cp -R`: nothing to go
        back to, and a failure between the two left no app at all. Now the
        old bundle is renamed aside and stays there until the new one has
        been tried."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env, install, home = self._valid_fixture(root)
            old = home / "Applications/AgentDocker.app/Contents/MacOS"
            old.mkdir(parents=True)
            (old / "AgentDocker").write_text("old launcher")
            result = subprocess.run(
                ["sh", str(ROOT / "install.sh")], env=env, capture_output=True, text=True
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            new = home / "Applications/AgentDocker.app/Contents/MacOS/AgentDocker"
            self.assertEqual(new.read_text(), "#!/bin/sh\nexit 0\n")
            kept = home / "Applications/AgentDocker.app.previous/Contents/MacOS/AgentDocker"
            self.assertEqual(kept.read_text(), "old launcher")
            self.assertIn("previous bundle kept", result.stdout)
            self.assertFalse(
                any(p.name.startswith(".AgentDocker.app.staging") for p in (home / "Applications").iterdir()),
                "no staging directory is left behind",
            )
            # A second install replaces the kept copy rather than piling up.
            result = subprocess.run(
                ["sh", str(ROOT / "install.sh")], env=env, capture_output=True, text=True
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(kept.read_text(), "#!/bin/sh\nexit 0\n")
            self.assertEqual(
                sorted(p.name for p in (home / "Applications").iterdir()),
                ["AgentDocker.app", "AgentDocker.app.previous"],
            )

    def test_the_mark_is_present_and_square(self):
        """The icon is composed around artwork now, not drawn, so the
        artwork has to be there and has to be the shape the pipeline
        assumes: square, so centring it needs no judgement."""
        mark = ROOT / "docs/images/agentdocker-mark.png"
        head = mark.read_bytes()[:24]
        self.assertEqual(head[:8], b"\x89PNG\r\n\x1a\n")
        width, height = struct.unpack(">II", head[16:24])
        self.assertEqual(width, height, "the mark is square")
        self.assertGreaterEqual(width, 512, "large enough for a 1024 icon")

    def test_the_embedded_window_icon_matches_the_pipeline(self):
        """The app sets its own icon at runtime — it has to, or the window toolkit
        sets its logo instead — from a PNG compiled into the binary. That
        copy has to stay the one the iconset is built from, or the Dock
        and Finder end up showing different marks again."""
        with tempfile.TemporaryDirectory() as tmp:
            subprocess.run(
                ["python3", str(ROOT / "scripts/icon.py"), tmp],
                check=True,
                capture_output=True,
            )
            fresh = (Path(tmp) / "AgentDocker.iconset/icon_256x256.png").read_bytes()
            embedded = (ROOT / "crates/ui/src/icon.png").read_bytes()
            self.assertEqual(
                embedded,
                fresh,
                "crates/ui/src/icon.png is stale; regenerate it from scripts/icon.py",
            )

    def test_icon_renders_every_size_the_iconset_needs(self):
        """The icon has a source rather than a stored file, so the source
        has to actually produce one. A PNG here is checked by its header
        and its declared dimensions, which is what `iconutil` reads."""
        with tempfile.TemporaryDirectory() as tmp:
            subprocess.run(
                ["python3", str(ROOT / "scripts/icon.py"), tmp],
                check=True,
                capture_output=True,
            )
            iconset = Path(tmp) / "AgentDocker.iconset"
            names = sorted(p.name for p in iconset.iterdir())
            self.assertEqual(len(names), 10, names)
            for png in list(iconset.iterdir()) + [Path(tmp) / "icon-1024.png"]:
                head = png.read_bytes()[:24]
                self.assertEqual(head[:8], b"\x89PNG\r\n\x1a\n", png.name)
                width, height = struct.unpack(">II", head[16:24])
                self.assertEqual(width, height, png.name)
                self.assertIn(width, {16, 32, 64, 128, 256, 512, 1024}, png.name)

    def test_icon_sits_on_apples_grid(self):
        """macOS sizes every Dock icon against a 1024pt canvas whose body
        is 824pt square and centred. An icon drawn edge to edge is not
        rejected by anything — it just renders about a quarter larger
        than everything beside it, which is why this is asserted rather
        than eyeballed."""
        with tempfile.TemporaryDirectory() as tmp:
            subprocess.run(
                ["python3", str(ROOT / "scripts/icon.py"), tmp],
                check=True,
                capture_output=True,
            )
            pixels, size = _read_png(Path(tmp) / "icon-1024.png")
            self.assertEqual(size, 1024)

            def alpha(x, y):
                return pixels[y][x * 4 + 3]

            middle = size // 2
            # 100pt of margin: the corner and the outer band are empty.
            for x, y in [(0, 0), (size - 1, 0), (0, size - 1), (40, middle), (middle, 40)]:
                self.assertEqual(alpha(x, y), 0, f"margin at {x},{y} is not clear")
            # And the body fills what is left, edge and centre alike.
            for x, y in [(middle, middle), (120, middle), (size - 120, middle)]:
                self.assertEqual(alpha(x, y), 255, f"body at {x},{y} is not solid")

    def test_the_smallest_icon_is_given_more_of_the_tile(self):
        """At 16pt the body is thirteen pixels across. Every pixel spent
        on breathing room is one not spent on the shape, and what
        survives of a detailed mark at that size is a smudge either way —
        so the small sizes fill the tile and the large ones keep their
        margin. The check is that they really are laid out differently
        rather than being one drawing resampled."""
        with tempfile.TemporaryDirectory() as tmp:
            subprocess.run(
                ["python3", str(ROOT / "scripts/icon.py"), tmp],
                check=True,
                capture_output=True,
            )
            iconset = Path(tmp) / "AgentDocker.iconset"

            def mark_share(name, size):
                """How much of the canvas the mark itself covers.

                The mark is the blue; the tile behind it is nearly black.
                Anything with a blue channel well above the ground is the
                artwork rather than the tile it sits on.
                """
                rows, _ = _read_png(iconset / name)
                blue = sum(
                    1
                    for y in range(size)
                    for x in range(size)
                    if rows[y][x * 4 + 3] > 200 and rows[y][x * 4 + 2] > 90
                )
                return blue / (size * size)

            small = mark_share("icon_16x16.png", 16)
            large = mark_share("icon_512x512.png", 512)
            self.assertGreater(large, 0.05, "the mark is on the large tile at all")
            self.assertGreater(
                small,
                large * 1.15,
                f"16pt gives the mark more room: {small:.3f} against {large:.3f}",
            )

    def test_the_cask_is_generated_only_with_real_desktop_archives(self):
        """A cask pointing at a download that is not there is worse than
        no cask, so a release without packaged desktop archives must
        produce none rather than one with a placeholder in it."""
        spec = importlib.util.spec_from_file_location(
            "formula", ROOT / "packaging/homebrew/generate.py"
        )
        formula = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(formula)
        with tempfile.TemporaryDirectory() as tmp:
            sums = Path(tmp)
            # The commands ship on four targets; the app on two.
            for target in [
                "aarch64-apple-darwin",
                "x86_64-apple-darwin",
                "aarch64-unknown-linux-musl",
                "x86_64-unknown-linux-musl",
            ]:
                (sums / f"agentdocker-{target}.tar.gz.sha256").write_text(
                    "a" * 64 + f"  agentdocker-{target}.tar.gz\n"
                )
            # The formula is happy on its own.
            self.assertIn("0.1.0", formula.generate("v0.1.0", sums))
            # The cask is not, until the app archives are there.
            with self.assertRaises(FileNotFoundError):
                formula.generate_cask("v0.1.0", sums)
            for target in ["aarch64-apple-darwin", "x86_64-apple-darwin"]:
                (sums / f"agentdocker-desktop-{target}.zip.sha256").write_text(
                    "b" * 64 + f"  agentdocker-desktop-{target}.zip\n"
                )
            cask = formula.generate_cask("v0.1.0", sums)
            self.assertIn('cask "agentdocker-app"', cask)
            self.assertIn("b" * 64, cask)
            self.assertNotIn("@", cask, "no placeholder survives")
            self.assertIn(
                "no-quarantine",
                cask,
                "an ad-hoc signed app says how to open it",
            )
            self.assertIn('"dev.agentdocker.agentd"', cask)
            self.assertIn('"dev.agentdocker.connector"', cask)
            self.assertIn('"~/.agentdocker"', cask)
            self.assertIn('"~/.local/share/agentdocker"', cask)
            self.assertIn(
                '"~/Library/LaunchAgents/dev.agentdocker.agentd.plist"', cask
            )
            self.assertIn(
                '"~/Library/LaunchAgents/dev.agentdocker.connector.plist"', cask
            )

    def test_formula_requires_real_hashes_for_every_target(self):
        spec = importlib.util.spec_from_file_location("formula", ROOT / "packaging/homebrew/generate.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with self.assertRaises(FileNotFoundError):
                module.generate("v0.1.0", root)
            for target in ["aarch64-apple-darwin", "x86_64-apple-darwin", "aarch64-unknown-linux-musl", "x86_64-unknown-linux-musl"]:
                (root / f"agentdocker-{target}.tar.gz.sha256").write_text("a" * 64)
            text = module.generate("v0.1.0", root)
            self.assertNotIn("@SHA_", text)
            self.assertIn('version "0.1.0"', text)
            with self.assertRaises(ValueError):
                module.generate('v0.1.0"; bad', root)
