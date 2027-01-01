#!/usr/bin/env python3
"""Build native desktop artifacts from binaries produced by the same checkout.

Build tooling only: opening/installing the app does not require Python or Rust.
Credentials are referenced through local signing identities/keychain profiles.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import zipfile

ROOT = Path(__file__).resolve().parents[2]
# Cargo builds two executables. The daemon is the first under another name:
# invoked as agentd, agentdocker runs the daemon. A payload ships all three
# names, agentd a hard link to agentdocker wherever the format keeps one.
BUILT = ("agentdocker", "agentdocker-ui")
CLI, DAEMON = "agentdocker", "agentd"
BINARIES = (CLI, DAEMON, "agentdocker-ui")


def suffix(target):
    return ".exe" if "windows" in target else ""


def binary_names(target):
    """The executables a payload ships, by name."""
    return tuple(name + suffix(target) for name in BINARIES)


def built_names(target):
    """The executables the native build produces."""
    return tuple(name + suffix(target) for name in BUILT)


def link_daemon(directory, target):
    """Name agentdocker agentd beside it: a hard link, so the payload holds the
    executable once; a copy where the filesystem cannot link."""
    cli, daemon = directory / (CLI + suffix(target)), directory / (DAEMON + suffix(target))
    daemon.unlink(missing_ok=True)
    try:
        os.link(cli, daemon)
    except OSError:
        shutil.copy2(cli, daemon)


def shipped_hashes(target, built):
    """Every shipped name's checksum: agentd's is agentdocker's own."""
    hashes = {name: built[name] for name in built_names(target)}
    hashes[DAEMON + suffix(target)] = built[CLI + suffix(target)]
    return {name: hashes[name] for name in binary_names(target)}


def run(*args, **kwargs):
    return subprocess.run([str(arg) for arg in args], check=True, **kwargs)


def verify_dmg(destination, report, save):
    """Retry only the observed OS availability error against the same image."""
    command = ['/usr/bin/hdiutil', 'verify', str(destination)]
    image_hash = sha256(destination)
    report['image_sha256'] = image_hash
    report['verification_attempts'] = []
    save()
    for attempt in range(1, 4):
        if sha256(destination) != image_hash:
            raise RuntimeError('disk image changed before integrity verification')
        started = time.monotonic()
        timed_out = False
        launch_error = None
        with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
            try:
                result = subprocess.run(command, stdout=stdout, stderr=stderr,
                                        stdin=subprocess.DEVNULL, timeout=180)
                code = result.returncode
            except subprocess.TimeoutExpired:
                code, timed_out = None, True
            except OSError as error:
                code, launch_error = None, error
            streams = []
            for stream in (stdout, stderr):
                stream.seek(0, 2)
                stream.seek(max(0, stream.tell() - 65536))
                streams.append(stream.read().decode('utf-8', errors='replace'))
        output, error = streams
        print(output, end='', flush=True)
        print(error, end='', file=sys.stderr, flush=True)
        unavailable = code == 1 and any(
            line.strip() == 'hdiutil: verify failed - Resource temporarily unavailable'
            for line in error.splitlines())
        entry = {'attempt': attempt, 'exit_code': code,
                 'seconds': time.monotonic() - started, 'timed_out': timed_out,
                 'resource_unavailable': unavailable,
                 'stdout_tail': output, 'stderr_tail': error}
        report['verification_attempts'].append(entry)
        if launch_error is not None:
            entry['launch_error'] = str(launch_error)
        save()
        if launch_error is not None:
            raise launch_error
        if sha256(destination) != image_hash:
            raise RuntimeError('disk image changed during integrity verification')
        if code == 0:
            return attempt
        if not unavailable or attempt == 3:
            if timed_out:
                raise subprocess.TimeoutExpired(command, 180, output=output, stderr=error)
            raise subprocess.CalledProcessError(code, command, output=output, stderr=error)
        delay = 2 ** attempt
        print(f'hdiutil verification was unavailable; attempt {attempt}/3 retained; waiting {delay}s',
              file=sys.stderr, flush=True)
        time.sleep(delay)


def create_dmg(source, destination, diagnostics):
    """Bound known hdiutil availability errors; retain every attempt."""
    command = ['/usr/bin/hdiutil', 'create', '-verbose', '-volname', 'AgentDocker',
               '-srcfolder', str(source), '-format', 'UDZO', '-ov', str(destination)]
    report = {'command': command, 'attempts': [], 'result': 'failed'}
    # This lives outside the unpublished staging directory, so failed image
    # creation cannot erase its evidence. A fresh output prefix is required.
    with diagnostics.open('x', encoding='utf-8') as record:
        def save():
            record.seek(0)
            record.write(json.dumps(report, indent=2) + '\n')
            record.truncate()
            record.flush()

        save()
        for attempt in range(1, 4):
            started = time.monotonic()
            timed_out = False
            launch_error = None
            with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
                try:
                    result = subprocess.run(command, stdout=stdout, stderr=stderr,
                                            stdin=subprocess.DEVNULL, timeout=180)
                    code = result.returncode
                except subprocess.TimeoutExpired:
                    code, timed_out = None, True
                except OSError as error:
                    code, launch_error = None, error
                streams = []
                for stream in (stdout, stderr):
                    stream.seek(0, 2)
                    stream.seek(max(0, stream.tell() - 65536))
                    streams.append(stream.read().decode('utf-8', errors='replace'))
            output, error = streams
            print(output, end='', flush=True)
            print(error, end='', file=sys.stderr, flush=True)
            busy = code == 1 and any(line.strip() == 'hdiutil: create failed - Resource busy'
                                     for line in error.splitlines())
            report['attempts'].append({'attempt': attempt, 'exit_code': code,
                'seconds': time.monotonic() - started, 'timed_out': timed_out,
                'resource_busy': busy, 'stdout_tail': output, 'stderr_tail': error})
            if launch_error is not None:
                report['attempts'][-1]['launch_error'] = str(launch_error)
            save()
            if launch_error is not None:
                raise launch_error
            if code == 0:
                if not destination.is_file():
                    report['verification'] = 'missing image after successful create'
                    save()
                    raise RuntimeError('hdiutil reported success without an image')
                # Existence alone cannot make a partial image successful.
                report['verification'] = 'running'
                save()
                try:
                    verified_attempt = verify_dmg(destination, report, save)
                except (subprocess.SubprocessError, OSError, RuntimeError) as error:
                    report['verification'] = f'{type(error).__name__}: {error}'
                    save()
                    raise
                report['result'] = 'passed'
                report['verification'] = 'passed'
                report['verified'] = True
                save()
                return {'attempts': attempt, 'verification_attempts': verified_attempt,
                        'recovered': attempt > 1 or verified_attempt > 1}
            if not busy or attempt == 3:
                if timed_out:
                    raise subprocess.TimeoutExpired(command, 180, output=output, stderr=error)
                raise subprocess.CalledProcessError(code, command, output=output, stderr=error)
            delay = 2 ** attempt
            print(f'hdiutil image creation was busy; attempt {attempt}/3 retained; waiting {delay}s',
                  file=sys.stderr, flush=True)
            time.sleep(delay)


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def validate_inputs(args):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(?:[-+][A-Za-z0-9._-]+)?", args.version):
        raise ValueError("version must be a semantic version")
    if not re.fullmatch(r"[0-9a-f]{40}", args.source):
        raise ValueError("source must be a full commit SHA")
    supported = {
        "aarch64-apple-darwin", "x86_64-apple-darwin", "universal-apple-darwin",
        "x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
    }
    if args.target not in supported:
        raise ValueError("unsupported desktop target")
    if args.target.startswith("universal-") != bool(args.second_binary_dir):
        raise ValueError("universal Mac packaging requires exactly two binary directories")
    if args.notary_profile and (not args.identity or args.identity == "-"):
        raise ValueError("notarization requires a Developer ID Application identity")
    if args.identity and args.identity != "-" and "apple-darwin" not in args.target:
        raise ValueError("Developer ID signing is only for macOS")
    if "apple-darwin" not in args.target and (args.notary_profile or args.dmg):
        raise ValueError("notarization and DMG output are only for macOS")
    if args.build_number < 1:
        raise ValueError("build number must be positive")
    manifests = []
    for directory in filter(None, [args.binary_dir, args.second_binary_dir]):
        manifest = json.loads((directory / "native-build.json").read_text())
        if manifest.get("format") != 1 or manifest.get("source_commit") != args.source or manifest.get("version") != args.version:
            raise ValueError("build provenance does not match the requested source/version")
        if type(manifest.get("state_schema")) is not int or not 1 <= manifest["state_schema"] <= 0xFFFF_FFFF:
            raise ValueError("build provenance lacks the daemon state schema; rebuild the binaries")
        pin = manifest.get("installation_lock", 0)
        if type(pin) is not int or pin not in (0, 1):
            raise ValueError("invalid desktop lifetime pin contract")
        redirect = manifest.get("launcher_redirect", 0)
        if type(redirect) is not int or redirect not in ((0, 1, 2) if "windows" in args.target else (0, 1)):
            raise ValueError("invalid desktop launcher redirect contract")
        if args.identity and args.identity != "-" and manifest.get("source_dirty"):
            raise ValueError("distribution signing requires a clean source build")
        expected_target = args.target
        if args.second_binary_dir:
            expected_target = "aarch64-apple-darwin" if directory == args.binary_dir else "x86_64-apple-darwin"
        if manifest.get("target") != expected_target:
            raise ValueError("build provenance target does not match the package")
        manifests.append(manifest)
        recorded = manifest.get("binary_sha256", {})
        for name in built_names(args.target):
            path = directory / name
            if (not path.is_file() or path.is_symlink()
                    or ("windows" not in args.target and not path.stat().st_mode & 0o111)):
                raise ValueError(f"missing executable regular binary: {path}")
            if sha256(path) != recorded.get(name):
                raise ValueError(f"binary changed after its verified build: {name}")
        daemon = recorded.get(DAEMON + suffix(args.target))
        if daemon is not None and daemon != recorded.get(CLI + suffix(args.target)):
            raise ValueError("build provenance names a separate daemon binary; agentd is agentdocker under another name")
    if len({m.get("source_input_sha256") for m in manifests}) != 1:
        raise ValueError("universal binaries were built from different source inputs")
    if len({m["state_schema"] for m in manifests}) != 1:
        raise ValueError("universal binaries have different state schemas")
    if len({m.get("installation_lock", 0) for m in manifests}) != 1:
        raise ValueError("universal binaries have different lifetime pin contracts")
    if len({m.get("launcher_redirect", 0) for m in manifests}) != 1:
        raise ValueError("universal binaries have different launcher redirect contracts")
    return manifests[0]


def metadata(args):
    return {
        "format": 1, "product": "agentdocker", "version": args.version,
        "source_commit": args.source, "target": args.target,
        "display_name": "agentdocker",
        "signing": "developer-id" if args.identity and args.identity != "-" else "local-preview",
        "notarized": False,
    }


def copy_binaries(args, destination):
    destination.mkdir(parents=True)
    for name in built_names(args.target):
        source = args.binary_dir / name
        target = destination / name
        if args.second_binary_dir:
            run("/usr/bin/lipo", "-create", source, args.second_binary_dir / name, "-output", target)
        else:
            shutil.copyfile(source, target)
        target.chmod(0o755)
        if "linux" in args.target:
            with target.open("rb") as binary:
                header = binary.read(64)
            expected = 62 if args.target.startswith("x86_64-") else 183
            if len(header) != 64 or header[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<H", header, 18)[0] != expected:
                raise ValueError(f"{name} does not match the declared Linux architecture")
        elif "windows" in args.target:
            validate_windows_binary(target)
        else:
            actual = set(subprocess.check_output(["/usr/bin/lipo", "-archs", str(target)], text=True).split())
            expected = {"arm64", "x86_64"} if args.second_binary_dir else {
                "arm64" if args.target.startswith("aarch64-") else "x86_64"}
            if actual != expected:
                raise ValueError(f"{name} has unexpected architectures: {actual}")
    link_daemon(destination, args.target)


def validate_windows_binary(path):
    """Check the PE machine/image headers, not just an .exe filename.

    https://learn.microsoft.com/en-us/windows/win32/debug/pe-format
    This is an architecture check; the native archive trial checks execution.
    """
    with path.open("rb") as binary:
        dos = binary.read(64)
        if len(dos) != 64 or dos[:2] != b"MZ":
            raise ValueError(f"{path.name} is not a Windows PE executable")
        offset = struct.unpack_from("<I", dos, 60)[0]
        if offset < 64 or offset > path.stat().st_size - 26:
            raise ValueError(f"{path.name} has a truncated Windows PE header")
        binary.seek(offset)
        header = binary.read(26)
        machine = struct.unpack_from("<H", header, 4)[0]
        optional_size, flags, magic = struct.unpack_from("<HHH", header, 20)
        if (header[:4] != b"PE\0\0" or machine != 0x8664 or magic != 0x20B
                or optional_size < 112 or offset + 24 + optional_size > path.stat().st_size
                or not flags & 0x0002 or flags & 0x2000):
            raise ValueError(f"{path.name} does not match the declared Windows x64 executable architecture")


def zip_app(app, archive):
    run("/usr/bin/ditto", "-c", "-k", "--sequesterRsrc", "--keepParent", app, archive)


def copy_licenses(destination, *additional_notices):
    destination.mkdir(parents=True)
    for notice in ("LICENSE-IBMPlexSans.txt", *additional_notices):
        shutil.copyfile(ROOT / "crates/ui/src/fonts" / notice, destination / notice)


def notarize(artifact, profile, report):
    reply = subprocess.check_output([
        "xcrun", "notarytool", "submit", str(artifact), "--keychain-profile", profile,
        "--wait", "--timeout", "30m", "--output-format", "json"], text=True)
    result = json.loads(reply)
    report.write_text(json.dumps(result, indent=2) + "\n")
    if result.get("status") != "Accepted":
        raise RuntimeError("notarization did not accept the artifact; it is not releasable")


def macos(args, stage, info):
    if sys.platform != "darwin":
        raise ValueError("macOS packaging requires a Mac build host")
    app = stage / "AgentDocker.app"
    contents = app / "Contents"
    copy_binaries(args, contents / "MacOS")
    resources = contents / "Resources"
    resources.mkdir()
    copy_licenses(resources / "licenses", "LICENSE-Overpass.txt")
    with tempfile.TemporaryDirectory(prefix="ad-icons-") as scratch:
        # One mark, from one place. This used to render its own icon in
        # Swift while a shell bundler (in git history) rendered a different one
        # in Python, so the app you installed from a release and the app
        # this packaged wore different faces.
        run(sys.executable, ROOT / "scripts/icon.py", scratch)
        run("/usr/bin/iconutil", "-c", "icns",
            Path(scratch) / "AgentDocker.iconset", "-o", resources / "AgentDocker.icns")
    version = re.split(r"[-+]", args.version)[0]
    plist = {
        "CFBundleIdentifier": "dev.agentdocker.desktop", "CFBundleName": "AgentDocker",
        "CFBundleDisplayName": "AgentDocker", "CFBundleExecutable": "agentdocker-ui",
        "CFBundlePackageType": "APPL", "CFBundleShortVersionString": version,
        "CFBundleVersion": str(args.build_number), "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleIconFile": "AgentDocker.icns", "NSHighResolutionCapable": True,
        "CFBundleGetInfoString": f"AgentDocker {args.version} ({args.source[:12]})",
        "AgentDockerSourceCommit": args.source,
        # Shown when macOS asks to let the app select an agent's tab in
        # Terminal or iTerm; without it the request is refused unasked.
        "NSAppleEventsUsageDescription": "AgentDocker brings forward the terminal tab an agent is running in when you open that agent. It never types into it.",
    }
    (contents / "Info.plist").write_bytes(plistlib.dumps(plist))
    (contents / "PkgInfo").write_text("APPL????")
    (resources / "build.json").write_text(json.dumps({key: value for key, value in info.items() if key != "notarized"}, indent=2) + "\n")
    identity = args.identity or "-"
    flags = ["--force", "--sign", identity]
    if identity != "-":
        flags += ["--options", "runtime", "--timestamp"]
    # Sign known nested code explicitly; --deep is reserved for verification.
    # Signing writes a new file, so agentd is linked again to the signed one:
    # the bundle seals one executable under both names.
    run("/usr/bin/codesign", *flags, contents / "MacOS" / CLI)
    link_daemon(contents / "MacOS", args.target)
    with tempfile.TemporaryDirectory(prefix="ad-entitlements-") as signing:
        app_flags = list(flags)
        if identity != "-":
            # A hardened app may send Apple events (to select an agent's
            # terminal tab) only with this entitlement.
            entitlements = Path(signing) / "entitlements.plist"
            entitlements.write_bytes(plistlib.dumps({"com.apple.security.automation.apple-events": True}))
            app_flags += ["--entitlements", entitlements]
        run("/usr/bin/codesign", *app_flags, app)
    run("/usr/bin/codesign", "--verify", "--deep", "--strict", app)
    run("/usr/bin/swift", ROOT / "packaging/macos/display-name.swift", app)
    archive = stage / f"agentdocker-desktop-{args.target}.zip"
    zip_app(app, archive)
    if args.notary_profile:
        notarize(archive, args.notary_profile, stage / "notarization-app.json")
        run("xcrun", "stapler", "staple", app)
        run("xcrun", "stapler", "validate", app)
        run("/usr/sbin/spctl", "--assess", "--type", "execute", app)
        archive.unlink()
        zip_app(app, archive)
        info["notarized"] = True
    # Validate the final distributed bytes, after all bundle operations and
    # resource-preserving archive creation. This catches forbidden FinderInfo.
    with tempfile.TemporaryDirectory(prefix="ad-package-check-") as scratch:
        run("/usr/bin/ditto", "-x", "-k", archive, scratch)
        run("/usr/bin/codesign", "--verify", "--deep", "--strict", Path(scratch) / app.name)
    if args.dmg:
        with tempfile.TemporaryDirectory(prefix="ad-dmg-", dir=stage) as scratch:
            image_root = Path(scratch)
            run("/usr/bin/ditto", app, image_root / "AgentDocker.app")
            (image_root / "Applications").symlink_to("/Applications", target_is_directory=True)
            dmg = stage / f"agentdocker-desktop-{args.target}.dmg"
            info['dmg_creation'] = create_dmg(image_root, dmg,
                args.dmg_diagnostics or args.output.with_name(args.output.name + '-dmg-create.json'))
            if identity != "-":
                run("/usr/bin/codesign", "--force", "--sign", identity, "--timestamp", dmg)
                run("/usr/bin/codesign", "--verify", "--strict", dmg)
            if args.notary_profile:
                notarize(dmg, args.notary_profile, stage / "notarization-dmg.json")
                run("xcrun", "stapler", "staple", dmg)
                run("xcrun", "stapler", "validate", dmg)
    return app, archive, contents / "MacOS"


def linux(args, stage, info):
    info["signing"] = "checksum"
    app = stage / "agentdocker-desktop"
    copy_binaries(args, app / "bin")
    share = app / "share"
    copy_licenses(share / "licenses/agentdocker", "LICENSE-Overpass.txt")
    for directory in ["applications", "metainfo", "icons/hicolor/scalable/apps"]:
        (share / directory).mkdir(parents=True)
    shutil.copyfile(ROOT / "packaging/linux/agentdocker.desktop", share / "applications/agentdocker.desktop")
    shutil.copyfile(ROOT / "packaging/linux/dev.agentdocker.desktop.metainfo.xml", share / "metainfo/dev.agentdocker.desktop.metainfo.xml")
    shutil.copyfile(ROOT / "packaging/desktop/agentdocker.svg", share / "icons/hicolor/scalable/apps/agentdocker.svg")
    info["binary_sha256"] = {name: sha256(app / "bin" / name) for name in BINARIES}
    (app / "build.json").write_text(json.dumps(info, indent=2) + "\n")
    archive = stage / f"agentdocker-desktop-{args.target}.tar.gz"
    with tarfile.open(archive, "w:gz", format=tarfile.PAX_FORMAT) as target:
        target.add(app, arcname=app.name, filter=regular_entries())
    return app, archive, app / "bin"


def regular_entries():
    """A tar filter that stores a hard-linked file whole. Installers refuse an
    archive with link entries, earlier releases' included, and they are the
    ones that update to this archive; an installer links agentd to agentdocker
    again once it is installed."""
    sizes = {}

    def entry(member):
        if member.islnk():
            member.type, member.size, member.linkname = tarfile.REGTYPE, sizes[member.linkname], ""
        elif member.isreg():
            sizes[member.name] = member.size
        return member
    return entry


def windows(args, stage, info):
    # The archive stays portable; explicit CLI commands install per-user state.
    info["signing"] = "unsigned"
    info["distribution"] = "portable-preview"
    app = stage / "AgentDocker"
    copy_binaries(args, app)
    actual_hashes = {name: sha256(app / name) for name in binary_names(args.target)}
    if actual_hashes != shipped_hashes(args.target, info["binary_sha256"]):
        raise ValueError("Windows binary changed between build verification and packaging")
    copy_licenses(app / "licenses")
    shutil.copyfile(ROOT / "LICENSE", app / "licenses/LICENSE-AgentDocker.txt")
    (app / "build.json").write_text(json.dumps(info, indent=2) + "\n", encoding="utf-8")
    (app / "README.txt").write_text(
        "AgentDocker for Windows x64 - unsigned portable preview\n\n"
        "Extract the entire ZIP into a folder you own before opening agentdocker-ui.exe.\n"
        "Keep agentdocker.exe and agentd.exe beside it. No Rust or Python is needed.\n"
        "The command line is .\\agentdocker.exe from PowerShell in that folder.\n\n"
        "To install for your Windows account, run:\n"
        "  .\\agentdocker.exe desktop install --from . --local-preview\n"
        "Launch the installed app from %LOCALAPPDATA%\\AgentDocker\\desktop\\bin.\n"
        "Using agentdocker.exe in that installed bin folder:\n"
        "  desktop update --check           Check the separate Windows preview feed.\n"
        "  desktop update --local-preview   Verify and preview the proposed update.\n"
        "  desktop update --local-preview --apply   Activate after explicit consent.\n"
        "  desktop rollback --local-preview         Restore the previous release.\n"
        "  desktop prune --preview                  Inspect retained old builds.\n"
        "  desktop uninstall --preview              Inspect per-user removal.\n"
        "  desktop uninstall                        Remove launchers, keeping state.\n"
        "Running sessions retain their version; activation applies on next launch.\n"
        "Optional per-user Task Scheduler startup is implemented; login/reboot and\n"
        "managed-provider survival acceptance remain incomplete.\n"
        "Windows has a separate preview feed; stable and Mac/Linux feeds are unchanged.\n"
        "Before removing or replacing this folder, finish managed work and quit the app.\n"
        "If you enabled startup with daemon install, run .\\agentdocker.exe daemon uninstall,\n"
        "and run .\\agentdocker.exe daemon stop to stop its sessions and daemon.\n"
        "The app's per-user state is stored separately and is preserved.\n"
        "Windows may show an unrecognized-app warning: this preview is not signed.\n"
        "Only run a download from the AgentDocker repository whose checksum you verified.\n\n"
        "Platform limitations and trial reporting:\n"
        "https://github.com/brandopakel/AgentDocker#known-limitations-for-early-testers\n",
        encoding="utf-8")
    archive = stage / f"agentdocker-desktop-{args.target}.zip"
    with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as bundle:
        for path in sorted(app.rglob("*")):
            if path.is_file():
                bundle.write(path, path.relative_to(stage).as_posix())
    return app, archive, app


def package(args, expected_build=None, *, stable=False):
    provenance = validate_inputs(args)
    # Callers that retained build_native's stdout must not silently substitute a
    # different directory manifest with the same commit/version/target.
    if expected_build is not None:
        for key in ("format", "source_commit", "source_tree", "source_input_sha256", "source_dirty",
                    "target", "version", "state_schema", "installation_lock", "launcher_redirect", "binary_sha256"):
            if expected_build.get(key) != provenance.get(key):
                raise ValueError(f"native build manifest differs from the supplied build evidence: {key}")
    if args.output.exists():
        raise FileExistsError("output already exists; use a fresh directory to preserve prior artifacts")
    args.output.parent.mkdir(parents=True, exist_ok=True)
    # A failed signer/packager leaves no directory that looks like a finished release.
    with tempfile.TemporaryDirectory(prefix=".agentdocker-package-", dir=args.output.parent) as scratch:
        stage = Path(scratch)
        info = metadata(args)
        # Set the policy before the app's build.json is written and signed.
        # Local builds stay previews even if their version has no suffix.
        if stable and args.target.endswith("apple-darwin") and info["signing"] == "local-preview":
            if provenance["source_dirty"] is not False or "-" in args.version:
                raise ValueError("stable Mac packages require clean, stable source")
            info["signing"] = "ad-hoc"
        info.update({key: provenance[key] for key in ["source_tree", "source_input_sha256", "source_dirty", "state_schema"]})
        info["installation_lock"] = provenance.get("installation_lock", 0)
        info["launcher_redirect"] = provenance.get("launcher_redirect", 0)
        if "windows" in args.target:
            info["binary_sha256"] = provenance["binary_sha256"]
        build = macos if "apple-darwin" in args.target else windows if "windows" in args.target else linux
        app, archive, binaries = build(args, stage, info)
        info["size"] = measure_sizes(app, [p for p in stage.iterdir() if p.suffix in {".zip", ".gz", ".dmg"}], 2 if args.second_binary_dir else 1)
        info["binary_sha256"] = {name: sha256(binaries / name) for name in binary_names(args.target)}
        info["artifacts"] = {path.name: sha256(path) for path in stage.iterdir() if path.is_file() and path.suffix in {".zip", ".gz", ".dmg"}}
        for name, checksum in info["artifacts"].items():
            (stage / f"{name}.sha256").write_text(f"{checksum}  {name}\n")
        (stage / "manifest.json").write_text(json.dumps(info, indent=2) + "\n")
        # Atomic publication of the complete local artifact directory.
        stage.rename(args.output)
    return info


def measure_sizes(payload, archives, architectures=1):
    """Refuse oversized downloads before publishing a completed artifact directory.
    A hard-linked file is counted once: agentd and agentdocker are one."""
    files = {}
    for path in payload.rglob("*"):
        if path.is_file() and not path.is_symlink():
            status = path.stat()
            files[(status.st_dev, status.st_ino)] = status.st_size
    payload_bytes = sum(files.values())
    archive_bytes = {path.name: path.stat().st_size for path in archives}
    limits = {"payload_bytes": 100 * 1024 ** 2 * architectures,
              "archive_bytes": 40 * 1024 ** 2 * architectures}
    if payload_bytes > limits["payload_bytes"]:
        raise ValueError("desktop payload exceeds the 100 MiB per-architecture size budget")
    if any(size > limits["archive_bytes"] for size in archive_bytes.values()):
        raise ValueError("desktop download exceeds the 40 MiB per-architecture size budget")
    return {"payload_bytes": payload_bytes, "archive_bytes": archive_bytes, "limits": limits}


def parser():
    result = argparse.ArgumentParser(description=__doc__)
    result.add_argument("--binary-dir", type=Path, required=True)
    result.add_argument("--second-binary-dir", type=Path)
    result.add_argument("--output", type=Path, required=True)
    result.add_argument("--version", required=True)
    result.add_argument("--source", required=True)
    result.add_argument("--target", required=True)
    result.add_argument("--build-number", type=int, default=1)
    result.add_argument("--identity", help="local Developer ID Application identity; default is ad-hoc preview")
    result.add_argument("--notary-profile", help="local notarytool keychain profile (no credentials on the command line)")
    result.add_argument("--dmg", action="store_true")
    result.add_argument("--dmg-diagnostics", type=Path,
                        help="Fresh diagnostic path outside temporary staging; default is OUTPUT-dmg-create.json")
    return result


if __name__ == "__main__":
    print(json.dumps(package(parser().parse_args()), indent=2))
