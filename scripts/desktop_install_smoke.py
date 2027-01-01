#!/usr/bin/env python3
"""Exercise native installation/activation/rollback only beneath a disposable prefix.

The second generation uses the same binaries with distinct package metadata,
unless --previous-source supplies a separately built older package. No real
provider configuration, user launchers or existing daemon is changed.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

from mcp_receipt_smoke import call as mcp_call

# The daemons this starts are its own: they let it act as the person from
# wherever it runs, an agent's session included.
os.environ.setdefault("AGENTDOCKER_PERSON_CHECK", "off")
os.environ.setdefault("AGENTDOCKER_AGENT_CHECK", "off")

MAC = sys.platform == "darwin"
PAYLOAD = "AgentDocker.app" if MAC else "agentdocker-desktop"
BIN = Path("Contents/MacOS") if MAC else Path("bin")
META = Path("Contents/Resources/build.json") if MAC else Path("build.json")


def payload(source):
    source = source.resolve(strict=True)
    return source / PAYLOAD if (source / PAYLOAD).is_dir() else source


def rpc(path, operation, **fields):
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(2)
        connection.connect(str(path))
        connection.sendall(json.dumps({"op": operation, **fields}).encode() + b"\n")
        with connection.makefile("rb") as reply:
            return json.loads(reply.readline())


def trial(args):
    args.output.mkdir(parents=True, mode=0o700)
    result = {"passed": False, "scenarios": [], "synthetic_second_generation": args.previous_source is None}
    with tempfile.TemporaryDirectory(prefix="ad-install-") as temporary:
        root = Path(temporary).resolve()
        prefix = root / "user"
        source = payload(args.source)
        controller = source / BIN / "agentdocker"
        first = payload(args.previous_source) if args.previous_source else source
        legacy_first = MAC and json.loads((first / META).read_text()).get("launcher_redirect", 0) == 0
        if legacy_first:
            # Establish the historical installation using its actual installer;
            # the new one intentionally cannot create a legacy-only launcher.
            controller = first / BIN / "agentdocker"
        second = root / "second" / PAYLOAD
        if MAC:
            subprocess.run(["/usr/bin/ditto", str(source), str(second)], check=True)
        else:
            shutil.copytree(source, second)
        if args.previous_source is None:
            metadata = json.loads((second / META).read_text())
            metadata["installation_acceptance_generation"] = 2
            (second / META).write_text(json.dumps(metadata, indent=2) + "\n")
            if MAC:
                subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", str(second)], check=True)
        # Retention checks the account home as well as --prefix for service
        # definitions. Use a private account home so a real installed service
        # cannot change the fixture's expected pruning or uninstall behavior.
        account_home = root / "account-home"
        account_home.mkdir()
        environment = {**os.environ, "HOME": str(account_home),
                       "AGENTDOCKER_HOME": str(root / "state"),
                       "AGENTDOCKER_SOCKET": str(root / "daemon.sock"), "AGENTDOCKER_NO_AUTOSTART": "1"}
        for key in ["AGENTDOCKER_AGENT_ID", "AGENTDOCKER_TOKEN_FILE", "AGENTDOCKER_EXPERIMENTAL_RELOAD",
                    "CODEX_HOME", "CLAUDE_CONFIG_DIR", "XDG_CONFIG_HOME", "OPENCODE_CONFIG", "OPENCODE_CONFIG_DIR"]:
            environment.pop(key, None)

        def cli(*arguments, success=True, env=environment):
            command = [str(controller), "desktop", "--prefix", str(prefix), *map(str, arguments)]
            if arguments[0] in {"install", "rollback"} and MAC:
                command.append("--local-preview")
            output = subprocess.run(command, env=env, stdin=subprocess.DEVNULL,
                                    capture_output=True, text=True, timeout=120)
            with (args.output / "operations.jsonl").open("a") as log:
                log.write(json.dumps({"argv": command, "exit": output.returncode,
                                      "stdout": output.stdout, "stderr": output.stderr}) + "\n")
            if success:
                assert output.returncode == 0, output.stderr
                return json.loads(output.stdout)
            assert output.returncode != 0, "unexpected successful operation"

        daemon = keeper = None
        sock = environment["AGENTDOCKER_SOCKET"]

        def activate(*arguments):
            before = rpc(sock, "ping")
            report = cli(*arguments)["daemon"]
            after = rpc(sock, "ping")
            assert after["type"] == "pong"
            if args.previous_source and "preserve_sessions" not in before.get("features", []):
                # An older daemon has no safe restart fallback.
                assert daemon.poll() is None and after.get("pid") == before.get("pid"), report
                return
            assert report.get("method") == "restart" and report["reloaded"] is True, report
            assert before["pid"] != after["pid"] == report["serving"]["pid"], report
            assert any(os.path.samefile(after["executable"], binaries / name)
                       for name in ("agentd", "agentdocker")), after
            if keeper is not None:
                current = rpc(sock, "inspect", agent=keeper["id"])["agent"]
                assert current["status"]["state"] == "running", current["status"]
                for key in ("id", "pid", "process_started_at"):
                    assert current[key] == keeper[key], key
                os.kill(current["pid"], 0)
                result["scenarios"].append(f"{arguments[0]} keeps the supervised session and its process")
            result["scenarios"].append(f"{arguments[0]} restarts onto the activated binaries")

        def stop_fixture():
            # Activation may have replaced our child. Stop the daemon that
            # actually owns this private socket and wait for its pin to drop.
            pid = rpc(sock, "ping").get("pid", daemon.pid)
            try:
                if keeper is not None:
                    rpc(sock, "stop", agent=keeper["id"])
                    wait_for_exit(keeper["pid"])
            finally:
                rpc(sock, "shutdown")
                daemon.wait(timeout=10)
                if pid != daemon.pid:
                    wait_for_exit(pid)

        def wait_for_exit(pid):
            deadline = time.monotonic() + 10
            while True:
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    return
                assert time.monotonic() < deadline, f"fixture process {pid} did not exit"
                time.sleep(.05)

        def check_bundle_commands(generation, bundle_generation=None):
            if not MAC:
                return
            launcher = prefix / "Applications/AgentDocker.app"
            assert launcher.is_dir() and not launcher.is_symlink()
            info = plistlib.loads((launcher / "Contents/Info.plist").read_bytes())
            assert info["CFBundleName"] == info["CFBundleDisplayName"] == "AgentDocker"
            assert info["CFBundleExecutable"] == "agentdocker-ui"
            historical_links = (launcher / BIN / "agentdocker").is_symlink()
            assert not historical_links or (legacy_first and generation == first_id)
            for name in ["agentdocker", "agentd", "agentdocker-ui"]:
                entry = launcher / BIN / name
                assert entry.is_file() and entry.is_symlink() == historical_links
            retained = root_install / "versions" / generation / PAYLOAD

            def files(bundle):
                return {str(path.relative_to(bundle)): (path.stat().st_mode & 0o777,
                        hashlib.sha256(path.read_bytes()).hexdigest())
                        for path in bundle.rglob("*") if path.is_file()}

            if not historical_links:
                copied = root_install / "versions" / (bundle_generation or generation) / PAYLOAD
                assert files(launcher) == files(copied), "visible bundle differs from signed payload"
                subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", str(launcher)],
                               check=True, capture_output=True, timeout=30)
            for name in ["agentd", "agentdocker-ui"]:
                output = subprocess.run([str(launcher / BIN / name), "--version"], env=environment,
                                        capture_output=True, text=True, timeout=5)
                assert output.returncode == 0 and name in output.stdout, output.stderr
            entry = str(launcher / BIN / "agentdocker")
            # Exercise the exact old integration paths on the host filesystem.
            for runtime in ["claude-code", "codex"]:
                output = subprocess.run([entry, "hook", runtime, "--help"], env=environment,
                                        capture_output=True, text=True, timeout=5)
                assert output.returncode == 0, output.stderr
                unavailable = {**environment, "AGENTDOCKER_SOCKET": str(root / "unavailable.sock")}
                output = subprocess.run([entry, "hook", runtime], env=unavailable,
                                        input=json.dumps({"hook_event_name": "UserPromptSubmit",
                                                          "session_id": "launcher-fixture", "cwd": str(root)}),
                                        capture_output=True, text=True, timeout=5)
                assert output.returncode == 0, output.stderr
                assert "unknown argument" not in output.stderr
            with (args.output / "launcher-mcp.log").open("ab") as log:
                process = subprocess.Popen([entry, "mcp", "--runtime", "custom", "--name", "launcher-fixture"],
                                           env=environment, cwd=root, stdin=subprocess.PIPE,
                                           stdout=subprocess.PIPE, stderr=log, bufsize=0)
                try:
                    response = mcp_call(process, {"jsonrpc": "2.0", "id": 1, "method": "initialize",
                                                 "params": {"protocolVersion": "2025-06-18"}})
                    assert "error" not in response and response["result"]["serverInfo"]["name"] == "agentdocker"
                    response = mcp_call(process, {"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
                    assert any(tool["name"] == "send_message" for tool in response["result"]["tools"])
                    executable = subprocess.run(["/bin/ps", "-ww", "-p", str(process.pid), "-o", "comm="],
                                                capture_output=True, text=True, check=True, timeout=5)
                    # ps can report the invoked alias for the historical
                    # symlink launcher. A copied launcher remains a distinct
                    # real path, so it still must exec the selected release.
                    assert Path(executable.stdout.strip()).resolve() == retained / BIN / "agentdocker", executable.stdout
                    process.stdin.close()
                    assert process.wait(timeout=5) == 0
                finally:
                    if process.poll() is None:
                        process.terminate()
                        process.wait(timeout=5)
                    process.stdin.close()
                    process.stdout.close()
            result["scenarios"].append("legacy bundle hooks and MCP work through generation " + generation)

        try:
            assert cli("status")["installation"] is None
            preview = cli("install", "--from", first, "--preview")
            assert not prefix.exists(), "read-only preview created an installation"
            first_id = preview["candidate"]["id"]
            cli("install", "--from", first, "--expect-release", first_id, "--expect-current", "none")
            controller = source / BIN / "agentdocker"
            result["scenarios"].append("preview without writes and pinned initial installation")
            root_install = prefix / ".local/share/agentdocker/desktop"
            assert root_install.stat().st_mode & 0o777 == 0o700
            assert (root_install / "current/activation.json").stat().st_mode & 0o777 == 0o600
            if MAC and not legacy_first:
                # Reinstall the same release over the old managed wrapper:
                # repair its signature without losing the rollback record.
                launcher = prefix / "Applications/AgentDocker.app"
                activation = (root_install / "current/activation.json").read_bytes()
                shutil.rmtree(launcher)
                (launcher / "Contents/Resources").mkdir(parents=True)
                (launcher / "Contents/Resources/managed-launcher.json").write_text(json.dumps({
                    "format": 1, "product": "agentdocker", "root": str(root_install)}))
                (launcher / BIN).mkdir()
                for name in ["agentdocker", "agentd", "agentdocker-ui"]:
                    (launcher / BIN / name).symlink_to(root_install / "current/payload" / BIN / name)
                cli("install", "--from", first, "--expect-release", first_id, "--expect-current", first_id)
                assert (root_install / "current/activation.json").read_bytes() == activation
                result["scenarios"].append("same-release repair replaces the old wrapper and preserves activation")
            binaries = prefix / ".local/bin"
            with (args.output / "daemon.log").open("wb") as daemon_log:
                daemon = subprocess.Popen([str(binaries / "agentd"), "--home", environment["AGENTDOCKER_HOME"],
                                           "--socket", environment["AGENTDOCKER_SOCKET"]], env=environment,
                                          stdin=subprocess.DEVNULL, stdout=daemon_log, stderr=daemon_log,
                                          start_new_session=True)
                deadline = time.monotonic() + 15
                while True:
                    try:
                        assert rpc(sock, "ping")["type"] == "pong"
                        break
                    except (OSError, AssertionError):
                        assert daemon.poll() is None and time.monotonic() < deadline, "fixture daemon did not become ready"
                        time.sleep(.05)
                check_bundle_commands(first_id)
                preview = cli("install", "--from", second, "--preview")
                second_id = preview["candidate"]["id"]
                assert second_id != first_id
                if not args.previous_source:
                    spec = {"name": "keeper", "workdir": str(root), "command": ["sleep", "600"]}
                    keeper = rpc(sock, "run", spec=spec)["agent"]
                activate("install", "--from", second, "--expect-release", second_id, "--expect-current", first_id)
                assert cli("status")["installation"]["current"]["id"] == second_id
                check_bundle_commands(second_id)
                cli("install", "--from", first, "--expect-current", first_id, success=False)
                cli("install", "--from", first, "--expect-release", second_id, success=False)
                assert cli("status")["installation"]["current"]["id"] == second_id
                result["scenarios"].append("changed preview payload and active generation are refused")
                rollback = cli("rollback", "--preview")
                assert rollback["candidate"]["id"] == first_id
                activate("rollback", "--expect-release", first_id, "--expect-current", second_id)
                assert cli("status")["installation"]["current"]["id"] == first_id
                for name in ["agentdocker", "agentd", "agentdocker-ui"]:
                    assert (binaries / name).resolve() == root_install / "versions" / first_id / PAYLOAD / BIN / name
                assert (root_install / "versions" / second_id).is_dir()
                result["scenarios"].append("compatible rollback switches all commands and retains both releases")
                check_bundle_commands(first_id, second_id if legacy_first else None)
                with (second / BIN / "agentdocker").open("ab") as executable:
                    executable.write(b"corrupt fixture\n")
                cli("install", "--from", second, success=False)
                assert cli("status")["installation"]["current"]["id"] == first_id
                result["scenarios"].append("tampered executable is refused without changing activation")
                if not MAC:
                    subprocess.run(["desktop-file-validate", str(prefix / ".local/share/applications/agentdocker.desktop")], check=True)
                if json.loads((source / META).read_text()).get("installation_lock") == 1:
                    # Real binaries, synthetic metadata generations: make the
                    # running first release neither current nor rollback.
                    # Target another home for these two activations so the
                    # running daemon keeps its pin on the rolled-back binaries.
                    other = {**environment, "AGENTDOCKER_SOCKET": str(root / "other.sock"),
                             "AGENTDOCKER_HOME": str(root / "other")}
                    extra_ids = []
                    for generation in [3, 4]:
                        extra = root / f"generation-{generation}" / PAYLOAD
                        if MAC:
                            subprocess.run(["/usr/bin/ditto", str(source), str(extra)], check=True)
                        else:
                            shutil.copytree(source, extra)
                        metadata = json.loads((extra / META).read_text())
                        metadata["installation_acceptance_generation"] = generation
                        (extra / META).write_text(json.dumps(metadata, indent=2) + "\n")
                        if MAC:
                            subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", str(extra)], check=True)
                        installed = cli("install", "--from", extra, env=other)
                        extra_ids.append(installed["candidate"]["id"])
                        assert installed["retention"]["completed"], installed["retention"]
                        assert installed["retention"]["removed_versions"] == int(generation == 3)
                        # The cleanup after an activation also sweeps: of the
                        # activation records, the one in use and the one the
                        # pointer just left stay, and a prune leaves no stage.
                        assert installed["retention"]["swept"] >= 1, installed["retention"]
                        assert "unswept" not in installed["retention"], installed["retention"]
                        assert len(list((root_install / "generations").iterdir())) == 2
                        assert not any((root_install / "retired").iterdir())
                    cleanup = cli("prune", "--preview")
                    second_path = root_install / "versions" / second_id
                    assert not second_path.exists(), "activation must prune the obsolete unpinned version"
                    assert cleanup["maintenance"]["remove"] == []
                    first_retained = next(entry for entry in cleanup["maintenance"]["retained"]
                                          if Path(entry["path"]).name == first_id)
                    pinned = json.loads((first / META).read_text()).get("installation_lock") == 1
                    assert first_retained["reason"] == ("running process uses this version" if pinned
                                                        else "older release has no lifetime pin contract")
                    # The record the last activation left is the prune's to sweep.
                    assert [entry["kind"] for entry in cleanup["maintenance"]["sweep"]] == ["generation"]
                    cli("prune", "--expect-plan", cleanup["plan_id"])
                    assert not second_path.exists()
                    assert len(list((root_install / "generations").iterdir())) == 1
                    assert cli("status")["installation"]["current"]["id"] == extra_ids[-1]
                    assert rpc(sock, "ping")["type"] == "pong"
                    result["scenarios"].append("automatic activation cleanup removes obsolete binaries and retains active, rollback and running or legacy binaries")
                    removal = cli("uninstall", "--preview")
                    cli("uninstall", "--expect-plan", removal["plan_id"])
                    assert cli("status")["installation"] is None
                    assert all(not (binaries / name).is_symlink()
                               for name in ["agentdocker", "agentd", "agentdocker-ui"])
                    assert not (prefix / "Applications/AgentDocker.app").exists()
                    assert rpc(sock, "ping")["type"] == "pong"
                    assert Path(environment["AGENTDOCKER_HOME"]).is_dir()
                    result["scenarios"].append("uninstall preserves the live daemon and its state")
                    before_exit = cli("prune", "--preview")
                    stop_fixture()
                    daemon = None
                    if pinned:
                        cli("prune", "--expect-plan", before_exit["plan_id"], success=False)
                        result["scenarios"].append("daemon exit releases its pin and invalidates stale cleanup preview")
                    after_exit = cli("prune", "--preview")
                    cli("prune", "--expect-plan", after_exit["plan_id"])
                    remaining = {entry.name for entry in (root_install / "versions").iterdir()}
                    assert remaining == (set() if pinned else {first_id})
                    assert all((root_install / "pins" / f"{identity}.lock").exists()
                               for identity in [second_id, *extra_ids])
                    assert Path(environment["AGENTDOCKER_HOME"]).is_dir()
                    result["scenarios"].append("unused payloads removed; permanent pins and daemon state retained")
                result["first"] = preview["previous"]
                result["second"] = preview["candidate"]
                result["passed"] = True
        finally:
            if daemon is not None:
                try:
                    stop_fixture()
                except (OSError, subprocess.TimeoutExpired):
                    if daemon.poll() is None:
                        os.killpg(daemon.pid, signal.SIGTERM)
                        daemon.wait(timeout=10)
            (args.output / "result.json").write_text(json.dumps(result, indent=2) + "\n")
            for path in args.output.iterdir():
                path.chmod(0o600)
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--previous-source", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    print(json.dumps(trial(parser.parse_args()), indent=2))
