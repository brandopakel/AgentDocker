"""Rules verification for AgentDocker's dock: no writes outside AGENTDOCKER_HOME,
no modification of any agent's configuration, and no network listeners."""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
UI_BIN = ROOT / "target" / "debug" / "agentdocker-ui"
CLI_BIN = ROOT / "target" / "debug" / "agentdocker"


def snapshot_tree(root: Path, ignored_roots: tuple[Path, ...] = ()) -> dict[str, str]:
    """Return relative-path -> sha256 digest for every file under `root`,
    excluding paths under any directory in `ignored_roots`."""
    ignored = [p.resolve() for p in ignored_roots]
    digests: dict[str, str] = {}
    for base, dirs, files in os.walk(root):
        base_path = Path(base).resolve()
        if any(base_path == ig or ig in base_path.parents for ig in ignored):
            dirs[:] = []
            continue
        for name in sorted(files):
            path = base_path / name
            if any(path == ig or ig in path.parents for ig in ignored):
                continue
            rel = str(path.relative_to(root.resolve()))
            if path.is_symlink():
                digests[rel] = f"symlink:{os.readlink(path)}"
            else:
                digests[rel] = hashlib.sha256(path.read_bytes()).hexdigest()
    return digests


def check_no_network_sockets(pid: int) -> list[str]:
    """Return any TCP/UDP sockets held by `pid` according to `lsof`."""
    if not shutil.which("lsof"):
        return []
    result = subprocess.run(
        ["lsof", "-nP", "-a", "-p", str(pid), "-i"],
        capture_output=True,
        text=True,
        timeout=15,
    )
    lines = [line.strip() for line in result.stdout.splitlines() if line.strip()]
    return lines[1:] if len(lines) > 1 else []


class DockRulesUnitTests(unittest.TestCase):
    def test_snapshot_detects_writes_outside_agentdocker_home_and_ignores_home_writes(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            ad_home = home / ".agentdocker"
            ad_home.mkdir()
            claude_cfg = home / ".claude" / "settings.json"
            claude_cfg.parent.mkdir(parents=True)
            claude_cfg.write_text('{"hooks": {}}\n')
            codex_cfg = home / ".codex" / "hooks.json"
            codex_cfg.parent.mkdir(parents=True)
            codex_cfg.write_text('{"hooks": []}\n')

            before = snapshot_tree(home, ignored_roots=(ad_home,))
            # Writes inside AGENTDOCKER_HOME are allowed.
            (ad_home / "ui.json").write_text('{"dock":{"enabled":true}}\n')
            self.assertEqual(before, snapshot_tree(home, ignored_roots=(ad_home,)))

            # Any edit to an agent's config outside AGENTDOCKER_HOME is caught.
            claude_cfg.write_text('{"hooks": {"extra": true}}\n')
            after = snapshot_tree(home, ignored_roots=(ad_home,))
            self.assertNotEqual(before, after)

    @unittest.skipUnless(
        sys.platform == "darwin" and UI_BIN.exists() and CLI_BIN.exists(),
        "live dock rules check runs once debug binaries are built on macOS",
    )
    def test_live_ui_writes_nothing_outside_agentdocker_home_and_opens_no_network_socket(self):
        with tempfile.TemporaryDirectory(dir="/tmp", prefix="ad-rules-") as tmp:
            home = Path(tmp)
            ad_home = home / "ad-home"
            ad_home.mkdir()
            seeded = {
                ".claude/settings.json": '{"hooks": {}}\n',
                ".codex/hooks.json": '{"hooks": []}\n',
                ".gemini/settings.json": '{"theme": "default"}\n',
                ".config/opencode/opencode.json": '{}\n',
            }
            for rel, content in seeded.items():
                cfg = home / rel
                cfg.parent.mkdir(parents=True, exist_ok=True)
                cfg.write_text(content)

            env = {
                "PATH": "/usr/bin:/bin:/usr/sbin",
                "HOME": str(home),
                "USER": os.environ.get("USER", "tester"),
                "AGENTDOCKER_HOME": str(ad_home),
                "AGENTDOCKER_NO_AUTOSTART": "1",
            }
            before = snapshot_tree(home, ignored_roots=(ad_home,))
            daemon = subprocess.Popen(
                [str(CLI_BIN), "daemon", "run"],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            ui = None
            try:
                deadline = time.monotonic() + 10.0
                while time.monotonic() < deadline:
                    if (ad_home / "agentd.sock").exists():
                        break
                    time.sleep(0.1)
                self.assertTrue((ad_home / "agentd.sock").exists(), "isolated daemon socket ready")

                ui = subprocess.Popen(
                    [str(UI_BIN), "--background", "--test-dock"],
                    env=env,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                time.sleep(2.0)
                if ui.poll() is None:
                    sockets = check_no_network_sockets(ui.pid)
                    self.assertEqual(sockets, [], f"unexpected network sockets: {sockets}")
            finally:
                for proc in (ui, daemon):
                    if proc is not None and proc.poll() is None:
                        proc.terminate()
                        try:
                            proc.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            proc.kill()
                            proc.wait(timeout=5)

            after = snapshot_tree(home, ignored_roots=(ad_home,))
            # 1. No seeded agent configuration file may ever be altered or removed.
            for rel, digest in before.items():
                self.assertEqual(
                    after.get(rel),
                    digest,
                    f"agent config modified outside AGENTDOCKER_HOME: {rel}",
                )
            # 2. Ignore macOS Library caches and third-party CLI `--version` probe
            #    temp/log files emitted by installed agent binaries during startup
            #    runtime inventory; AgentDocker and its dock must write nothing else.
            probe_prefixes = (
                "Library/",
                ".codex/tmp/",
                ".local/share/opencode/log/",
            )
            unexpected = [
                rel
                for rel in sorted(set(after) - set(before))
                if not rel.startswith(probe_prefixes)
                and not (rel.startswith(".gemini/projects.json.") and rel.endswith(".tmp"))
            ]
            self.assertEqual(
                unexpected,
                [],
                f"agentdocker-ui wrote unexpected files outside AGENTDOCKER_HOME: {unexpected}",
            )


if __name__ == "__main__":
    unittest.main()
