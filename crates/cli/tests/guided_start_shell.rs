//! End-to-end Unix PTY and shell-wrapper tests for `AD-168` PR 2:
//! - `setup --shell` wrapper fallback when `agentdocker` is absent from `PATH`
//!   (and never re-running on non-zero exit);
//! - `agentdocker start --from-shell` interactive PTY allow-list pass-throughs
//!   (including Fold-in #1 single-word prompt/subcommand rule and Fold-in #2
//!   bare `codex resume`), unreachable-daemon fail-open, `Esc` plain launch,
//!   `Ctrl-C` exit 130 + cooked `termios` restoration, private `0600`
//!   `<home>/guided-start.json` project mute + `--unmute`, and in-place
//!   `exec` `PrepareLaunch` role binding (`record.pid == picker_pid`).
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;

use agentdocker_host::runtimes::shell;

#[test]
fn shell_wrapper_falls_back_when_agentdocker_absent_and_never_reruns_on_nonzero_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let count_file = tmp.path().join("calls.log");

    for tool in ["claude", "codex", "agy"] {
        let stub = bin_dir.join(tool);
        let script = format!(
            "#!/bin/sh\necho \"{tool}:$*\" >> '{}'\nif [ \"$1\" = \"--fail-seven\" ]; then exit 7; fi\nexit 0\n",
            count_file.display()
        );
        fs::write(&stub, script).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let rc = tmp.path().join("rc.sh");
    fs::write(&rc, shell::block("bash")).unwrap();

    // `PATH` has stub tools + basic `/bin` utilities, but NO `agentdocker`.
    let clean_path = format!("{}:/usr/bin:/bin", bin_dir.display());
    let ok = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(
            ". '{}'; claude --version; codex exec task; agy acp",
            rc.display()
        ))
        .env("PATH", &clean_path)
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );

    // Non-zero exit from the underlying tool must propagate as-is and execute once.
    fs::write(&count_file, "").unwrap();
    let failed = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(". '{}'; claude --fail-seven", rc.display()))
        .env("PATH", &clean_path)
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(7));
    let lines: Vec<_> = fs::read_to_string(&count_file)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        lines,
        vec!["claude:--fail-seven"],
        "wrapper must invoke underlying tool once on non-zero exit"
    );
}

const PTY_HARNESS: &str = r#"
import errno, fcntl, json, os, pty, select, shutil, signal, socket, struct, subprocess, sys, tempfile, termios, time
from pathlib import Path

exe = Path(sys.argv[1])
out_path = Path(sys.argv[2])

STRIP_EXACT = {
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "CODEX_THREAD_ID",
    "ANTIGRAVITY_CONVERSATION_ID",
    "CI",
}

def run_suite():
    base = Path(tempfile.mkdtemp(prefix="ad168-it-", dir="/tmp"))
    try:
        user_home = base / "uhome"
        state_home = base / "shome"
        bin_dir = base / "bin"
        repo_dir = base / "repo"
        for d in (user_home, state_home, bin_dir, repo_dir):
            d.mkdir(parents=True, mode=0o700)

        (bin_dir / "agentdocker").symlink_to(exe)
        (bin_dir / "agentd").symlink_to(exe)

        subprocess.run(["git", "init", "-q"], cwd=repo_dir, check=True)

        # Wire minimal Claude Code config in scratch HOME so `tool.wired` is true
        # without ever reading or touching the host user's real home.
        claude_dir = user_home / ".claude"
        claude_dir.mkdir(mode=0o700)

        # Stub `claude`, `codex`, and `agy`: record PID, argv, and optionally register
        # `claude` in `agentd` under its own PID to verify `PrepareLaunch` PID binding.
        invocations = base / "invocations.jsonl"
        stub_body = f'''#!/usr/bin/env python3
import json, os, subprocess, sys
from pathlib import Path
tool = os.path.basename(sys.argv[0])
if tool == "claude" and sys.argv[1:5] == ["mcp", "add", "--scope", "user"]:
    env_k, env_v = sys.argv[7].split("=", 1)
    sep = sys.argv.index("--")
    cfg_path = Path(os.environ["HOME"]) / ".claude.json"
    cfg = json.loads(cfg_path.read_text(encoding="utf-8")) if cfg_path.exists() else {{}}
    cfg.setdefault("mcpServers", {{}})["agentdocker"] = {{
        "type": "stdio",
        "command": sys.argv[sep + 1],
        "args": sys.argv[sep + 2:],
        "env": {{env_k: env_v}},
    }}
    cfg_path.write_text(json.dumps(cfg), encoding="utf-8")
    sys.exit(0)
rec = {{
    "tool": tool,
    "pid": os.getpid(),
    "args": sys.argv[1:],
    "channel_env": os.environ.get("AGENTDOCKER_CLAUDE_CHANNEL_INPUT"),
}}
with open({str(invocations)!r}, "a", encoding="utf-8") as f:
    f.write(json.dumps(rec) + "\\n")
if tool == "claude" and os.environ.get("AD168_REGISTER_SELF") == "1":
    subprocess.run(
        [
            {str(bin_dir / "agentdocker")!r},
            "register",
            "--name",
            "stub-claude",
            "--runtime",
            "claude-code",
            "--pid",
            str(os.getpid()),
        ],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    # Stay alive briefly so the test observes the live record and its granted role.
    import time
    if os.environ.get("AD279_HOLD") == "1":
        import select
        print("STUB_HOLD", flush=True)
        select.select([sys.stdin], [], [], 15)
    else:
        time.sleep(1.5)
print(f"STUB_OK:{{tool}}:{{os.getpid()}}:{{' '.join(sys.argv[1:])}}", flush=True)
'''
        for tool in ("claude", "codex", "agy"):
            p = bin_dir / tool
            p.write_text(stub_body, encoding="utf-8")
            p.chmod(0o755)

        sock_path = state_home / "agentd.sock"
        env = {}
        for k, v in os.environ.items():
            if k.startswith("AGENTDOCKER_") or k in STRIP_EXACT:
                continue
            env[k] = v
        env["HOME"] = str(user_home)
        env["SHELL"] = "/bin/bash"
        env["TERM"] = "xterm-256color"
        env["AGENTDOCKER_HOME"] = str(state_home)
        env["AGENTDOCKER_SOCKET"] = str(sock_path)
        env["AGENTDOCKER_NO_NOTIFICATIONS"] = "1"
        env["PATH"] = f"{bin_dir}:/usr/bin:/bin"

        # Wire claude-code in scratch HOME using `agentdocker setup claude-code`.
        (user_home / ".claude.json").write_text("{}", encoding="utf-8")
        subprocess.run(
            [str(bin_dir / "agentdocker"), "setup", "claude-code"],
            cwd=repo_dir,
            env={**env, "AGENTDOCKER_NO_AUTOSTART": "1"},
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

        # Start isolated `agentd` (person check ON).
        subprocess.run(
            [str(bin_dir / "agentdocker"), "daemon", "start"],
            cwd=repo_dir,
            env=env,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

        def drain(fd, timeout=0.05):
            buf = bytearray()
            end = time.monotonic() + timeout
            while True:
                rem = end - time.monotonic()
                if rem <= 0:
                    break
                r, _, _ = select.select([fd], [], [], rem)
                if not r:
                    break
                try:
                    chunk = os.read(fd, 8192)
                except OSError as e:
                    if e.errno in (errno.EIO, errno.EAGAIN):
                        break
                    raise
                if not chunk:
                    break
                buf.extend(chunk)
            return bytes(buf)

        def wait_text(fd, needle, timeout=8.0):
            buf = bytearray()
            end = time.monotonic() + timeout
            while time.monotonic() < end:
                c = drain(fd, 0.08)
                if c:
                    buf.extend(c)
                    txt = buf.decode("utf-8", errors="replace")
                    if needle in txt:
                        return txt
            raise RuntimeError(f"timeout waiting for {needle!r}: {buf.decode('utf-8', errors='replace')}")

        def spawn_pty(argv, custom_env=None):
            m_fd, s_fd = pty.openpty()
            fcntl.ioctl(s_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 28, 100, 0, 0))
            pid = os.fork()
            if pid == 0:
                os.close(m_fd)
                os.setsid()
                fcntl.ioctl(s_fd, termios.TIOCSCTTY, 0)
                os.dup2(s_fd, 0)
                os.dup2(s_fd, 1)
                os.dup2(s_fd, 2)
                if s_fd > 2:
                    os.close(s_fd)
                os.chdir(repo_dir)
                os.execvpe(argv[0], argv, custom_env or env)
            os.close(s_fd)
            return pid, m_fd

        def list_agents():
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                s.settimeout(5.0)
                s.connect(str(sock_path))
                s.sendall(b'{"op":"list","all":false}\n')
                data = bytearray()
                while b"\n" not in data:
                    c = s.recv(65536)
                    if not c:
                        break
                    data.extend(c)
            return json.loads(data.split(b"\n", 1)[0].decode("utf-8")).get("agents", [])

        # 1. Non-session pass-throughs (including Fold-in #1 single-word prompt `hello` & Fold-in #2 bare `codex resume`)
        for rt, tool, args in [
            ("claude-code", "claude", ["doctor"]),
            ("claude-code", "claude", ["hello"]),
            ("claude-code", "claude", ["-p", "explain this"]),
            ("codex", "codex", ["exec", "run tests"]),
            ("codex", "codex", ["resume"]),
            ("antigravity", "agy", ["acp"]),
        ]:
            invocations.write_text("", encoding="utf-8")
            pid, fd = spawn_pty([str(bin_dir / "agentdocker"), "start", "--from-shell", rt, "--", *args])
            txt = wait_text(fd, f"STUB_OK:{tool}:")
            _, st = os.waitpid(pid, 0)
            os.close(fd)
            assert os.waitstatus_to_exitcode(st) == 0
            assert "Step 1: Role" not in txt, f"unexpected menu on {rt} {args}: {txt}"
            call = json.loads(invocations.read_text(encoding="utf-8").splitlines()[-1])
            if rt == "claude-code":
                assert call["channel_env"] == "1"
                assert "--dangerously-load-development-channels" in call["args"]
                assert call["args"][-len(args):] == args
            else:
                assert call["channel_env"] is None
                assert call["args"] == args

        # 2. Unreachable daemon fail-open (preserves channel flag + env on Claude)
        invocations.write_text("", encoding="utf-8")
        dead_env = {**env, "AGENTDOCKER_SOCKET": str(base / "dead.sock"), "AGENTDOCKER_NO_AUTOSTART": "1"}
        pid, fd = spawn_pty(
            [str(bin_dir / "agentdocker"), "start", "--from-shell", "claude-code", "--", "fix the bug"],
            dead_env,
        )
        txt = wait_text(fd, "STUB_OK:claude:")
        _, st = os.waitpid(pid, 0)
        os.close(fd)
        assert os.waitstatus_to_exitcode(st) == 0
        assert "guided start unavailable" in txt
        assert "fix the bug" in txt
        dead_call = json.loads(invocations.read_text(encoding="utf-8").splitlines()[-1])
        assert dead_call["channel_env"] == "1"
        assert "--dangerously-load-development-channels" in dead_call["args"]

        # 3. Esc on Step 1 ("Esc start plain") keeps Claude channel flag + env so idle wake is preserved
        invocations.write_text("", encoding="utf-8")
        pid, fd = spawn_pty([str(bin_dir / "agentdocker"), "start", "--from-shell", "claude-code", "--", "fix the bug"])
        wait_text(fd, "Esc start plain")
        os.write(fd, b"\x1b")
        wait_text(fd, "STUB_OK:claude:")
        _, st = os.waitpid(pid, 0)
        os.close(fd)
        assert os.waitstatus_to_exitcode(st) == 0
        last_call = json.loads(invocations.read_text(encoding="utf-8").splitlines()[-1])
        assert last_call["channel_env"] == "1"
        assert last_call["args"] == [
            "--dangerously-load-development-channels",
            "server:agentdocker",
            "fix the bug",
        ]

        # Each new picker starts at Ask. Esc from Permissions launches
        # plain with exactly the original prompt, even after moving to Full.
        for key, full in [(b"\x1b[B\r", True), (b"\r", False), (b"\x1b[B\x1b", False)]:
            pid, fd = spawn_pty([str(bin_dir / "agentdocker"), "start", "--from-shell", "claude-code", "--", "fix the bug"])
            wait_text(fd, "Step 1: Role")
            os.write(fd, b"\r")
            screen = wait_text(fd, "Esc start plain")
            assert "Permissions" in screen and "❯ Ask before acting" in screen, screen
            assert "outside" in screen and "--dangerously-skip-permissions" in screen, screen
            os.write(fd, key)
            if key.endswith(b"\r"):
                wait_text(fd, "Name [lead]")
                os.write(fd, b"\r")
            wait_text(fd, "STUB_OK:claude:")
            _, st = os.waitpid(pid, 0)
            os.close(fd)
            assert os.waitstatus_to_exitcode(st) == 0
            launched = json.loads(invocations.read_text(encoding="utf-8").splitlines()[-1])
            assert launched["args"].count("--dangerously-skip-permissions") == int(full), launched
            assert launched["args"][-1] == "fix the bug"

        # 4. Ctrl-C on Step 1 restores cooked termios and exits 130 starting nothing
        invocations.write_text("", encoding="utf-8")
        pid, fd = spawn_pty([str(bin_dir / "agentdocker"), "start", "--from-shell", "claude-code"])
        wait_text(fd, "Step 1: Role")
        os.write(fd, b"\x03")
        _, st = os.waitpid(pid, 0)
        drain(fd, 0.05)
        lflag = termios.tcgetattr(fd)[3]
        os.close(fd)
        assert os.waitstatus_to_exitcode(st) == 130
        assert (lflag & termios.ICANON) != 0 and (lflag & termios.ECHO) != 0
        assert invocations.read_text(encoding="utf-8") == ""

        # 5. Mute ("Start plain (don't ask again in this project)") + guided-start.json (0600) + --unmute
        pid, fd = spawn_pty([str(bin_dir / "agentdocker"), "start", "--from-shell", "claude-code", "--", "fix the bug"])
        wait_text(fd, "Start plain (don't ask again in this project)")
        for _ in range(6):
            os.write(fd, b"\x1b[B")
            time.sleep(0.02)
        os.write(fd, b"\r")
        wait_text(fd, "STUB_OK:claude:")
        os.waitpid(pid, 0)
        os.close(fd)

        prefs_path = state_home / "guided-start.json"
        assert prefs_path.exists()
        assert (prefs_path.stat().st_mode & 0o777) == 0o600
        assert json.loads(prefs_path.read_text(encoding="utf-8"))["format"] == 1

        # Next call skips menu while muted (and still keeps Claude's channel flag + env)
        invocations.write_text("", encoding="utf-8")
        pid, fd = spawn_pty([str(bin_dir / "agentdocker"), "start", "--from-shell", "claude-code", "--", "fix the bug"])
        txt = wait_text(fd, "STUB_OK:claude:")
        os.waitpid(pid, 0)
        os.close(fd)
        assert "Step 1: Role" not in txt
        muted_call = json.loads(invocations.read_text(encoding="utf-8").splitlines()[-1])
        assert muted_call["channel_env"] == "1"
        assert "--dangerously-load-development-channels" in muted_call["args"]

        # `--unmute` re-enables
        unm = subprocess.run(
            [str(bin_dir / "agentdocker"), "start", "--unmute"],
            cwd=repo_dir,
            env=env,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        assert "Re-enabled guided shell start" in unm.stdout

        # 6. Guided launch of `claude` as `lead`: in-place `exec` preserves `picker_pid`
        # and `PrepareLaunch` grants `lead` to the registered record (`record.pid == picker_pid`).
        invocations.write_text("", encoding="utf-8")
        reg_env = {**env, "AD168_REGISTER_SELF": "1"}
        picker_pid, fd = spawn_pty(
            [str(bin_dir / "agentdocker"), "start", "--from-shell", "claude-code", "--", "fix the bug"],
            reg_env,
        )
        wait_text(fd, "Step 1: Role")
        os.write(fd, b"\r")  # Select default index 0 (`Lead`)

        wait_text(fd, "Step 3: Permissions")
        os.write(fd, b"\r")
        wait_text(fd, "Name [lead]")
        os.write(fd, b"role:lead\r")
        wait_text(fd, "pick another")
        os.write(fd, b"\r")
        matched = None
        end = time.monotonic() + 8.0
        while time.monotonic() < end:
            drain(fd, 0.05)
            for a in list_agents():
                if a.get("spec", {}).get("runtime") == "claude-code":
                    matched = a
                    break
            if matched:
                break
            time.sleep(0.05)
        os.waitpid(picker_pid, 0)
        os.close(fd)

        assert matched is not None, f"stub-claude never registered: {list_agents()}"
        assert matched["pid"] == picker_pid, f"expected record.pid == picker_pid ({picker_pid}), got {matched['pid']}"
        roles = list(matched.get("roles") or [])
        lbl_role = matched.get("spec", {}).get("labels", {}).get("role")
        if lbl_role and lbl_role not in roles:
            roles.append(lbl_role)
        assert matched["spec"]["name"] == "lead", matched
        assert matched["spec"]["labels"]["name"] == "chosen", matched
        assert roles == ["lead"], f"expected roles=['lead'], got {matched}"
        last_call = json.loads(invocations.read_text(encoding="utf-8").splitlines()[-1])
        assert last_call["pid"] == picker_pid
        assert last_call["channel_env"] == "1"
        assert "--dangerously-load-development-channels" in last_call["args"]
        assert "fix the bug" in last_call["args"]

        # 7. Antigravity pre-spawn fail-open (`agy::prepare_guided`): wire antigravity,
        # open the guided menu, degrade Stop hook timeout below `ANTIGRAVITY_STOP_TIMEOUT_SECONDS`
        # before confirming 8h standby, and verify `--from-shell` warns once and runs plain `agy`.
        subprocess.run(
            [str(bin_dir / "agentdocker"), "setup", "antigravity"],
            cwd=repo_dir,
            env={**env, "AGENTDOCKER_NO_AUTOSTART": "1"},
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        invocations.write_text("", encoding="utf-8")
        agy_pid, agy_fd = spawn_pty(
            [str(bin_dir / "agentdocker"), "start", "--from-shell", "antigravity", "--", "investigate the crash"]
        )
        wait_text(agy_fd, "Step 1: Role")
        os.write(agy_fd, b"\r")
        wait_text(agy_fd, "Step 3: Permissions")
        os.write(agy_fd, b"\x1b[B\r")
        wait_text(agy_fd, "Step 4: Idle wake")
        os.write(agy_fd, b"\x7f")
        wait_text(agy_fd, "❯ Ask before acting")
        os.write(agy_fd, b"\x1b[B\r")
        wait_text(agy_fd, "Step 4: Idle wake")

        agy_hooks_path = user_home / ".gemini" / "config" / "hooks.json"
        agy_hooks = json.loads(agy_hooks_path.read_text(encoding="utf-8"))
        for group in agy_hooks.values():
            if isinstance(group, dict) and isinstance(group.get("Stop"), list):
                for h in group["Stop"]:
                    if isinstance(h, dict) and "timeout" in h:
                        h["timeout"] = 5
        agy_hooks_path.write_text(json.dumps(agy_hooks), encoding="utf-8")

        os.write(agy_fd, b"\r")  # Confirm 8h standby -> triggers pre-spawn hooks-room error -> fail-open plain `agy`
        wait_text(agy_fd, "Name [")
        os.write(agy_fd, b"my agy\r")
        agy_txt = wait_text(agy_fd, "STUB_OK:agy:")
        _, agy_st = os.waitpid(agy_pid, 0)
        os.close(agy_fd)
        assert os.waitstatus_to_exitcode(agy_st) == 0
        assert "guided start unavailable" in agy_txt
        assert "not set up with room for a standby" in agy_txt
        agy_call = json.loads(invocations.read_text(encoding="utf-8").splitlines()[-1])
        assert agy_call["tool"] == "agy"
        assert agy_call["args"] == ["investigate the crash"]

        # An explicit name in the person's terminal can skip the guide.
        # Pin a live name while we try both collision paths.
        named = [str(bin_dir / "agentdocker"), "start", "--tool", "claude",
                 "--no-guide", "--name", "test writer"]
        owner, owner_fd = spawn_pty(named, {**reg_env, "AD279_HOLD": "1"})
        try:
            wait_text(owner_fd, "STUB_HOLD")
            assert any(a.get("pid") == owner and a["spec"]["name"] == "test writer"
                       for a in list_agents()), list_agents()
            note = "test writer is held by a live session; test writer-2 is free"
            refused, fd = spawn_pty(named)
            wait_text(fd, note)
            _, status = os.waitpid(refused, 0)
            os.close(fd)
            assert os.waitstatus_to_exitcode(status) != 0
            retry, fd = spawn_pty([str(bin_dir / "agentdocker"), "start", "--tool", "claude"])
            wait_text(fd, "Step 1:")
            os.write(fd, b"\r")
            wait_text(fd, "Step 3: Permissions")
            os.write(fd, b"\r")
            wait_text(fd, "Name [")
            os.write(fd, b"test writer\r")
            wait_text(fd, note)
            os.write(fd, "jay kél".encode() + b"\r")
            wait_text(fd, "STUB_OK:claude:")
            _, status = os.waitpid(retry, 0)
            os.close(fd)
            assert os.waitstatus_to_exitcode(status) == 0
        finally:
            os.write(owner_fd, b"\r")
            os.waitpid(owner, 0)
            os.close(owner_fd)

        subprocess.run(
            [str(bin_dir / "agentdocker"), "daemon", "stop"],
            cwd=repo_dir,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        return {"ok": True}
    finally:
        shutil.rmtree(base, ignore_errors=True)

mid = os.fork()
if mid > 0:
    os.waitpid(mid, 0)
    deadline = time.monotonic() + 45.0
    while not out_path.exists():
        if time.monotonic() >= deadline:
            sys.stderr.write("pty harness timed out\n")
            sys.exit(124)
        time.sleep(0.02)
    res = json.loads(out_path.read_text(encoding="utf-8"))
    if not res.get("ok"):
        sys.stderr.write(res.get("error", "unknown failure") + "\n")
        sys.exit(1)
    sys.exit(0)

os.setsid()
parent_mid = os.getpid()
grand = os.fork()
if grand > 0:
    os._exit(0)
deadline = time.monotonic() + 2.0
while os.getppid() == parent_mid and time.monotonic() < deadline:
    time.sleep(0.005)

try:
    payload = run_suite()
except Exception as exc:
    import traceback
    payload = {"ok": False, "error": traceback.format_exc()}

tmp = out_path.with_suffix(".tmp")
tmp.write_text(json.dumps(payload), encoding="utf-8")
os.replace(tmp, out_path)
os._exit(0)
"#;

#[test]
fn from_shell_pty_end_to_end_passthrough_fail_open_esc_ctrl_c_mute_and_exec_pid_grant() {
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("harness.py");
    let out = tmp.path().join("result.json");
    fs::write(&script, PTY_HARNESS).unwrap();

    let status = Command::new("python3")
        .arg(&script)
        .arg(env!("CARGO_BIN_EXE_agentdocker"))
        .arg(&out)
        .status()
        .expect("python3 must be available for Unix PTY integration test");
    assert!(status.success(), "PTY integration harness failed");
}
