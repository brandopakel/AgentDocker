#!/usr/bin/env python3
"""Prepare installable desktop release assets; never publish or install them."""
import argparse
import base64
from contextlib import contextmanager
import importlib.util
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import shutil
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
TARGETS = {"aarch64-apple-darwin", "x86_64-apple-darwin",
           "aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"}
CLI_TARGETS = {"aarch64-apple-darwin", "x86_64-apple-darwin",
               "aarch64-unknown-linux-musl", "x86_64-unknown-linux-musl"}
PREVIEW_MARKER = "<!-- agentdocker-windows-preview -->"
WINDOWS_TARGET = "x86_64-pc-windows-msvc"
SIGNING_ENV = ("MACOS_CERTIFICATE_BASE64", "MACOS_CERTIFICATE_PASSWORD",
               "MACOS_SIGNING_IDENTITY", "MACOS_NOTARY_KEY", "MACOS_NOTARY_KEY_ID",
               "MACOS_NOTARY_ISSUER")


def module(name):
    spec = importlib.util.spec_from_file_location(name, HERE / (name + ".py"))
    value = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(value)
    return value


def version(tag):
    if not re.fullmatch(r"v(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)(?:-[A-Za-z0-9.-]+)?", tag):
        raise ValueError("release tag must be v followed by a semantic version without build metadata")
    return tag[1:]


def preview(tag):
    return "-" in version(tag).split("+", 1)[0]


def feed_name(tag):
    return "updates-preview.json" if preview(tag) else "updates.json"


def release_files(tag):
    archives = {f"agentdocker-{target}.tar.gz" for target in CLI_TARGETS}
    for target in TARGETS:
        suffix = ".zip" if target.endswith("apple-darwin") else ".tar.gz"
        archives.add(f"agentdocker-desktop-{target}{suffix}")
    return (archives | {name + ".sha256" for name in archives}
            | {f"manifest-{target}.json" for target in TARGETS}
            | {feed_name(tag), "agentdocker.rb", "agentdocker-app.rb"})


def check_assets(tag, directory=None, draft=None):
    """Check both sides of an upload. Retrying an upload leaves unrelated draft assets in place."""
    expected = release_files(tag)
    error = "Release files or notes do not match the selected channel. Check the draft before publishing."
    if directory is not None:
        paths = list(directory.iterdir())
        if any(path.is_symlink() or not path.is_file() for path in paths):
            raise ValueError(error)
        names = [path.name for path in paths]
    else:
        release = json.loads(draft.read_text(encoding="utf-8"))
        if (release.get("isDraft") is not True or release.get("tagName") != tag
                or not isinstance(release.get("body"), str) or PREVIEW_MARKER in release["body"]):
            raise ValueError(error)
        names = [asset["name"] for asset in release["assets"]]
    if len(names) != len(expected) or set(names) != expected:
        raise ValueError(error)


def publication(tag, latest):
    """Only a newer stable version may move GitHub's latest download endpoint."""
    requested = version(tag)
    if preview(tag):
        return False
    if str(latest.get("status")) == "404":
        return True
    previous = version(latest.get("tag_name", ""))
    if latest.get("draft") or latest.get("prerelease") or "-" in previous:
        raise ValueError("latest-release response must describe a published stable release")
    return tuple(map(int, requested.split("."))) > tuple(map(int, previous.split(".")))


def signing_config(environment, required):
    values = {key: environment.get(key, "") for key in SIGNING_ENV}
    # An empty export password is valid, but the variable must be supplied.
    present = [bool(values[key]) if key != "MACOS_CERTIFICATE_PASSWORD"
               else key in environment for key in SIGNING_ENV]
    if not any(values.values()) and not required:
        return None
    if not all(present):
        raise ValueError("Mac releases need all signing/notary variables; see docs/DISTRIBUTION-SETUP.md")
    if not values["MACOS_SIGNING_IDENTITY"].startswith("Developer ID Application:"):
        raise ValueError("Mac releases require a Developer ID Application identity")
    try:
        certificate = base64.b64decode(values["MACOS_CERTIFICATE_BASE64"], validate=True)
    except ValueError:
        raise ValueError("invalid signing certificate encoding") from None
    if not certificate or len(certificate) > 1024 * 1024:
        raise ValueError("signing certificate must be between 1 byte and 1 MiB")
    return values, certificate


def credential_command(*arguments):
    # Never include command arguments or captured credential-tool output in errors.
    try:
        result = subprocess.run(arguments, capture_output=True, text=True, timeout=120)
    except (OSError, subprocess.TimeoutExpired):
        raise RuntimeError(f"{Path(arguments[0]).name} could not finish signing setup") from None
    if result.returncode:
        raise RuntimeError(f"{Path(arguments[0]).name} failed during signing setup (exit {result.returncode})")
    return result.stdout.strip()


@contextmanager
def signing(environment, required):
    configuration = signing_config(environment, required)
    if configuration is None:
        yield []
        return
    values, certificate = configuration
    original_default = shlex.split(credential_command("security", "default-keychain", "-d", "user"))
    original_search = shlex.split(credential_command("security", "list-keychains", "-d", "user"))
    with tempfile.TemporaryDirectory(prefix="agentdocker-release-signing-") as directory:
        root = Path(directory)
        cert = root / "certificate.p12"
        key = root / "notary.p8"
        keychain = str(root / "signing.keychain-db")
        cert.write_bytes(certificate)
        key.write_text(values["MACOS_NOTARY_KEY"])
        cert.chmod(0o600)
        key.chmod(0o600)
        password = secrets.token_hex(32)
        created = False
        try:
            credential_command("security", "create-keychain", "-p", password, keychain)
            created = True
            credential_command("security", "set-keychain-settings", "-lut", "21600", keychain)
            credential_command("security", "unlock-keychain", "-p", password, keychain)
            credential_command("security", "import", str(cert), "-P", values["MACOS_CERTIFICATE_PASSWORD"],
                               "-T", "/usr/bin/codesign", "-t", "cert", "-f", "pkcs12", "-k", keychain)
            credential_command("security", "set-key-partition-list", "-S", "apple-tool:,apple:",
                               "-s", "-k", password, keychain)
            credential_command("security", "list-keychains", "-d", "user", "-s", keychain, *original_search)
            credential_command("security", "default-keychain", "-d", "user", "-s", keychain)
            credential_command("xcrun", "notarytool", "store-credentials", "agentdocker-release",
                               "--key", str(key), "--key-id", values["MACOS_NOTARY_KEY_ID"],
                               "--issuer", values["MACOS_NOTARY_ISSUER"], "--keychain", keychain)
            yield ["--identity", values["MACOS_SIGNING_IDENTITY"], "--notary-profile", "agentdocker-release"]
        finally:
            # Restore both settings even when packaging/notarization fails.
            try:
                if original_default:
                    credential_command("security", "default-keychain", "-d", "user", "-s", *original_default)
            finally:
                try:
                    credential_command("security", "list-keychains", "-d", "user", "-s", *original_search)
                finally:
                    if created:
                        credential_command("security", "delete-keychain", keychain)


def prepare(native_manifest, output, tag, environment=None):
    environment = os.environ if environment is None else environment
    requested = version(tag)
    build = json.loads(native_manifest.read_text())
    if build.get("version") != requested or build.get("source_dirty") is not False:
        raise ValueError("release tag requires a matching clean source build")
    target = build.get("target")
    if target not in TARGETS:
        raise ValueError("unsupported desktop release target")
    if output.exists():
        raise FileExistsError("release output already exists")
    output.parent.mkdir(parents=True, exist_ok=True)
    packager = module("package")
    with tempfile.TemporaryDirectory(prefix=".agentdocker-release-", dir=output.parent) as temporary:
        root = Path(temporary)
        payload = root / "package"
        arguments = ["--binary-dir", build["binary_directory"], "--output", str(payload),
                     "--version", requested, "--source", build["source_commit"], "--target", target]
        if target.endswith("apple-darwin"):
            with signing(environment, required=not preview(tag)) as flags:
                info = packager.package(packager.parser().parse_args([*arguments, *flags]))
        else:
            info = packager.package(packager.parser().parse_args(arguments))
        # Run feed policy before exposing any completed release assets.
        module("feed").generate([payload / "manifest.json"], preview=preview(tag))
        assets = root / "assets"
        assets.mkdir()
        for name in info["artifacts"]:
            shutil.copyfile(payload / name, assets / name)
            shutil.copyfile(payload / (name + ".sha256"), assets / (name + ".sha256"))
        shutil.copyfile(payload / "manifest.json", assets / ("manifest-" + target + ".json"))
        assets.rename(output)
    return info


def collect(directory, output, tag):
    requested = version(tag)
    manifests = sorted(directory.glob("manifest-*.json"))
    values = [json.loads(path.read_text()) for path in manifests]
    if len(values) != len(TARGETS) or {value.get("target") for value in values} != TARGETS:
        raise ValueError("release feed requires all four native desktop targets")
    if any(value.get("version") != requested for value in values):
        raise ValueError("release feed version does not match tag")
    feed = module("feed")
    value = feed.generate(manifests, preview=preview(tag))
    if output.name != feed_name(tag):
        raise ValueError("feed filename must match the stable/preview channel")
    feed.write(output, value)
    return value


def windows_preview(native_manifest, accepted, output, tag, source):
    """Publishable assets from the exact portable bytes accepted on Windows.

    The native installation and installed-service trials must finish first.
    Windows gets a separate preview feed so existing Mac/Linux readers keep
    their supported four-target schema.
    """
    if not preview(tag):
        raise ValueError("unsigned Windows portable assets require a prerelease tag")
    requested = version(tag)
    build = json.loads(native_manifest.read_text(encoding="utf-8"))
    info = json.loads((accepted / "manifest.json").read_text(encoding="utf-8"))
    report = json.loads((accepted / "package-acceptance.json").read_text(encoding="utf-8"))
    observed = json.loads((accepted / "smoke/windows-daemon-smoke.json").read_text(encoding="utf-8"))
    if (build.get("version") != requested or build.get("source_dirty") is not False
            or build.get("target") != WINDOWS_TARGET or build.get("source_commit") != source):
        raise ValueError("Windows preview requires a matching clean native build")
    for key in ("source_commit", "source_tree", "source_input_sha256", "source_dirty",
                "version", "target", "state_schema", "installation_lock", "launcher_redirect",
                "binary_sha256"):
        if info.get(key) != build.get(key):
            raise ValueError(f"Windows preview differs from its native build: {key}")
    if (info.get("format") != 1 or info.get("product") != "agentdocker"
            or info.get("signing") != "unsigned" or info.get("notarized") is not False
            or info.get("distribution") != "portable-preview"):
        raise ValueError("Windows preview package metadata is invalid")
    for key, length in (("source_commit", 40), ("source_tree", 40), ("source_input_sha256", 64)):
        if not re.fullmatch("[0-9a-f]{" + str(length) + "}", info.get(key, "")):
            raise ValueError(f"Windows preview source metadata is invalid: {key}")
    for key in ("source_commit", "source_input_sha256", "binary_sha256", "artifacts"):
        if report.get(key) != info.get(key):
            raise ValueError(f"Windows acceptance belongs to another package: {key}")
    steps = observed.get("steps", [])
    desktop = observed.get("desktop", {})
    native = desktop.get("native_result", {})
    if (report.get("result") != "passed" or observed.get("result") != "passed"
            or observed.get("binary_sha256") != info["binary_sha256"]
            or not steps or any(step.get("ok") is not True for step in steps)
            or type(report.get("steps")) is not int or report["steps"] != len(steps)
            or report.get("desktop") != desktop or desktop.get("result") != "passed"
            or native.get("result") != "passed" or native.get("connected") is not True):
        raise ValueError("Windows archive acceptance is missing, failed or inconsistent")
    installed = json.loads((accepted / "installation/result.json").read_text(encoding="utf-8"))
    service = json.loads((accepted / "installation/service/result.json").read_text(encoding="utf-8"))
    install_steps, service_steps = installed.get("steps"), service.get("steps")
    if (info.get("installation_lock") != 1 or info.get("launcher_redirect") != 2
            or installed.get("result") != "passed" or installed.get("source_commit") != source
            or installed.get("binary_sha256") != info["binary_sha256"]
            or installed.get("service_requested") is not True or installed.get("scratch_removed") is not True
            or not isinstance(install_steps, list) or not install_steps
            or any(step.get("passed") is not True for step in install_steps)
            or report.get("installation") != {"result": "passed", "steps": len(install_steps)}
            or service.get("result") != "passed" or service.get("installed_launchers") is not True
            or service.get("cleanup_errors") != []
            or service.get("scratch_removed") is not True
            or not isinstance(service_steps, list) or not service_steps
            or any(step.get("ok") is not True for step in service_steps)
            or any(service.get("binary_sha256", {}).get(name) != info["binary_sha256"][name]
                   for name in ("agentdocker.exe", "agentd.exe"))
            or installed.get("service") != {"result": "passed", "steps": len(service_steps)}):
        raise ValueError("Windows installed lifecycle acceptance is missing, failed or inconsistent")
    packager = module("package")
    screenshot = accepted / "smoke/desktop/window.png"
    if packager.sha256(screenshot) != desktop.get("screenshot_sha256"):
        raise ValueError("Windows acceptance screenshot differs from its report")
    name = "agentdocker-desktop-" + WINDOWS_TARGET + ".zip"
    if set(info.get("artifacts", {})) != {name}:
        raise ValueError("Windows preview requires exactly its portable ZIP")
    if output.exists():
        raise FileExistsError("release output already exists")
    output.parent.mkdir(parents=True, exist_ok=True)
    spec = importlib.util.spec_from_file_location(
        "windows_package_smoke", HERE.parents[1] / "scripts/windows_package_smoke.py")
    smoke = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(smoke)
    with tempfile.TemporaryDirectory(prefix=".agentdocker-windows-release-", dir=output.parent) as temporary:
        root = Path(temporary)
        assets = root / "assets"
        assets.mkdir()
        archive = assets / name
        # Verify the staged bytes: a concurrent source replacement cannot
        # publish different bytes from the ones whose acceptance was checked.
        shutil.copyfile(accepted / name, archive)
        if (archive.stat().st_size != info.get("size", {}).get("archive_bytes", {}).get(name)
                or archive.stat().st_size > 40 * 1024 ** 2):
            raise ValueError("Windows preview archive size differs from its manifest")
        app = smoke.extract_checked(archive, root / "extracted", info)
        (assets / (name + ".sha256")).write_text(info["artifacts"][name] + "  " + name + "\n")
        (assets / "windows-preview-manifest.json").write_text(json.dumps(info, indent=2) + "\n")
        (assets / "windows-preview-acceptance.json").write_text(json.dumps(report, indent=2) + "\n")
        (assets / "windows-installation-acceptance.json").write_text(json.dumps(installed, indent=2) + "\n")
        (assets / "windows-installed-service-acceptance.json").write_text(json.dumps(service, indent=2) + "\n")
        # Keep the four-target feed byte/schema contract unchanged. Windows
        # clients opt into their own explicit-activation, preview-only track.
        feed = {"format": 1, "product": "agentdocker", "channel": "preview",
                "policy": {"check_interval_hours": 24, "download": "manual", "activation": "explicit",
                           "daemon_replacement": "deferred_until_sessions_finish"},
                "releases": [{"target": WINDOWS_TARGET, "version": requested,
                              "source_commit": source, "state_schema": info["state_schema"],
                              "signing": "unsigned-preview", "notarized": False,
                              "archive": {"name": name, "sha256": info["artifacts"][name],
                                          "bytes": archive.stat().st_size,
                                          "url": f"https://github.com/brandopakel/AgentDocker/releases/download/{tag}/{name}"}}]}
        (assets / "updates-preview-windows.json").write_text(json.dumps(feed, indent=2) + "\n")
        shutil.copyfile(app / "README.txt", assets / "WINDOWS-PREVIEW.txt")
        assets.rename(output)
    return info


def preview_notes(tag, notes):
    marker = PREVIEW_MARKER
    if not preview(tag) or marker in notes:
        return notes
    return (marker + "\nWindows x64 is an **unsigned portable preview**. Extract the whole ZIP "
            "and open `AgentDocker/agentdocker-ui.exe`; keep its sibling executables together. "
            "The CLI provides per-user install, explicit preview update, rollback and uninstall; "
            "see `WINDOWS-PREVIEW.txt` for commands. Optional per-user Task Scheduler "
            "startup is implemented; login/reboot and managed-provider survival acceptance remain incomplete. "
            "Before replacing its folder, finish managed work and quit the app. If you enabled "
            "startup with `daemon install`, run `.\\agentdocker.exe daemon uninstall`; "
            "then run `.\\agentdocker.exe daemon stop`. "
            "Native runner checks passed; clean-machine and actual-provider trials remain open. "
            "See `WINDOWS-PREVIEW.txt` and the attached acceptance report.\n\n" + notes)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    package_parser = commands.add_parser("package")
    package_parser.add_argument("--native-manifest", type=Path, required=True)
    windows_parser = commands.add_parser("windows-preview")
    windows_parser.add_argument("--native-manifest", type=Path, required=True)
    windows_parser.add_argument("--accepted", type=Path, required=True)
    windows_parser.add_argument("--source", required=True, help="expected checked-out release commit")
    feed_parser = commands.add_parser("feed")
    feed_parser.add_argument("--directory", type=Path, required=True)
    validate_parser = commands.add_parser("validate")
    validate_parser.add_argument("--tag", required=True)
    check_parser = commands.add_parser("check-assets")
    check_parser.add_argument("--tag", required=True)
    source = check_parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--directory", type=Path)
    source.add_argument("--draft", type=Path)
    publication_parser = commands.add_parser("publication")
    publication_parser.add_argument("--tag", required=True)
    publication_parser.add_argument("--latest", type=Path, required=True)
    notes_parser = commands.add_parser("notes")
    notes_parser.add_argument("--tag", required=True)
    notes_parser.add_argument("--file", type=Path, required=True)
    for command in (package_parser, feed_parser, windows_parser):
        command.add_argument("--tag", required=True)
        command.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.command == "package":
        prepare(args.native_manifest, args.output, args.tag)
    elif args.command == "feed":
        collect(args.directory, args.output, args.tag)
    elif args.command == "check-assets":
        check_assets(args.tag, args.directory, args.draft)
    elif args.command == "windows-preview":
        windows_preview(args.native_manifest, args.accepted, args.output, args.tag, args.source)
    elif args.command == "notes":
        args.file.write_text(preview_notes(args.tag, args.file.read_text(encoding="utf-8")), encoding="utf-8")
    elif args.command == "publication":
        print("true" if publication(args.tag, json.loads(args.latest.read_text())) else "false")
    else:
        import tomllib
        declared = tomllib.loads((HERE.parents[1] / "Cargo.toml").read_text())["workspace"]["package"]["version"]
        if version(args.tag) != declared:
            raise ValueError("release tag does not match Cargo.toml")
