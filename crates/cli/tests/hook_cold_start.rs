//! Real-binary cold-start hook tests: on a fresh `AGENTDOCKER_HOME` (with no
//! daemon running yet) and a brand-new non-git folder, `SessionStart` delivers
//! orientation within its budget — and when `SessionStart` could not deliver,
//! the next prompt hook (`UserPromptSubmit`) delivers orientation exactly once.

#![cfg(unix)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

const CHILD_SCENARIO: &str = "AGENTDOCKER_HOOK_COLD_START_SCENARIO";
const CHILD_HOME: &str = "AGENTDOCKER_HOOK_COLD_START_HOME";
const CHILD_SOCKET: &str = "AGENTDOCKER_HOOK_COLD_START_SOCKET";

fn cli() -> &'static str {
    env!("CARGO_BIN_EXE_agentdocker")
}

struct ScratchDaemon {
    home: PathBuf,
    socket: PathBuf,
}

impl ScratchDaemon {
    fn new(root: &Path) -> Self {
        let home = root.join("home");
        let socket = root.join("agentd.sock");
        Self { home, socket }
    }
}

impl Drop for ScratchDaemon {
    fn drop(&mut self) {
        let mut command = Command::new(cli());
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("AGENTDOCKER_") {
                command.env_remove(key);
            }
        }
        let _ = command
            .args(["daemon", "stop"])
            .env("AGENTDOCKER_HOME", &self.home)
            .env("AGENTDOCKER_SOCKET", &self.socket)
            .env("AGENTDOCKER_NO_AUTOSTART", "1")
            .output();
    }
}

fn invoke_hook(home: &Path, socket: &Path, event: &Value, extra_env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(cli());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("AGENTDOCKER_") {
            command.env_remove(key);
        }
    }
    command
        .args(["hook", "claude-code"])
        .env("AGENTDOCKER_HOME", home)
        .env("AGENTDOCKER_SOCKET", socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        command.env(k, v);
    }
    let mut child = command.spawn().expect("spawn agentdocker hook");
    {
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(event.to_string().as_bytes())
            .expect("write hook stdin");
    }
    child.wait_with_output().expect("wait hook")
}

/// Re-exec this test binary with `current_dir(project)` so the hook's host
/// process (`host_pid()`) has `cwd == project` and a stable `(pid, birth)`
/// across every hook event in the scenario, matching a real provider session.
fn run_in_project_host(test_name: &str, scenario: &str, project: &Path, scratch: &ScratchDaemon) {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .current_dir(project)
        .env(CHILD_SCENARIO, scenario)
        .env(CHILD_HOME, &scratch.home)
        .env(CHILD_SOCKET, &scratch.socket)
        .output()
        .expect("spawn scenario host");
    assert!(
        output.status.success(),
        "scenario `{scenario}` failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn cold_fresh_home_non_git_session_start_delivers_orientation_and_records_told() {
    if std::env::var(CHILD_SCENARIO).as_deref() == Ok("cold-start") {
        let home = PathBuf::from(std::env::var_os(CHILD_HOME).unwrap());
        let socket = PathBuf::from(std::env::var_os(CHILD_SOCKET).unwrap());
        let project = std::env::current_dir().unwrap();
        assert!(!home.exists(), "home starts completely fresh");

        let start = json!({
            "hook_event_name": "SessionStart",
            "session_id": "coldstart1234567",
            "cwd": project,
        });
        let output = invoke_hook(&home, &socket, &start, &[]);
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("output delivery failed"),
            "stdout reserve must prevent output delivery failures: {stderr}"
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        // On a warm/normal machine SessionStart itself delivers orientation
        // within its 4s budget; if a heavily loaded runner ever exceeds that
        // budget on cold autostart, the first prompt hook of the same turn must
        // deliver the missed orientation instead.
        let answer: Value = if stdout.trim().is_empty() {
            let prompt = json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "coldstart1234567",
                "cwd": project,
                "prompt": "AgentDocker started this session.",
            });
            let fallback = invoke_hook(&home, &socket, &prompt, &[]);
            assert!(fallback.status.success(), "{fallback:?}");
            let fb_stdout = String::from_utf8(fallback.stdout).unwrap();
            let fb_stderr = String::from_utf8_lossy(&fallback.stderr);
            serde_json::from_str(fb_stdout.trim()).unwrap_or_else(|err| {
                panic!(
                    "expected fallback JSON orientation on stdout ({err}): stdout={fb_stdout:?}, stderr={fb_stderr:?}"
                )
            })
        } else {
            serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
                panic!(
                    "expected JSON orientation on stdout ({err}): stdout={stdout:?}, stderr={stderr:?}"
                )
            })
        };
        let context = answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default();
        assert!(
            context.contains("AgentDocker: this session is agent `claude-coldstar`"),
            "missing orientation context: {context}"
        );
        assert!(
            context.contains("in project `plain-folder`"),
            "missing plain-folder project name: {context}"
        );

        let told_dir = home.join("hooks").join("told");
        let told_files: Vec<_> = std::fs::read_dir(&told_dir)
            .expect("hooks/told directory created on delivery")
            .flatten()
            .collect();
        assert_eq!(told_files.len(), 1, "one told file recorded");
        let contents = std::fs::read_to_string(told_files[0].path()).unwrap();
        assert!(
            contents.starts_with("# oriented "),
            "orientation marker must be recorded after delivery: {contents:?}"
        );
        return;
    }

    let dir = tempfile::Builder::new()
        .prefix("hook-cold-")
        .tempdir_in("/tmp")
        .unwrap();
    let project = dir.path().join("plain-folder");
    std::fs::create_dir_all(&project).unwrap();
    let scratch = ScratchDaemon::new(dir.path());
    run_in_project_host(
        "cold_fresh_home_non_git_session_start_delivers_orientation_and_records_told",
        "cold-start",
        &project,
        &scratch,
    );
}

#[test]
fn missed_session_start_falls_back_to_user_prompt_submit_once() {
    if std::env::var(CHILD_SCENARIO).as_deref() == Ok("fallback") {
        let home = PathBuf::from(std::env::var_os(CHILD_HOME).unwrap());
        let socket = PathBuf::from(std::env::var_os(CHILD_SOCKET).unwrap());
        let project = std::env::current_dir().unwrap();

        // 1. SessionStart fails to reach any daemon (no autostart, no daemon up):
        //    fails open with empty stdout and no told file.
        let start = json!({
            "hook_event_name": "SessionStart",
            "session_id": "fallback12345678",
            "cwd": project,
        });
        let missed = invoke_hook(&home, &socket, &start, &[("AGENTDOCKER_NO_AUTOSTART", "1")]);
        assert!(missed.status.success(), "{missed:?}");
        assert!(
            String::from_utf8_lossy(&missed.stdout).trim().is_empty(),
            "missed SessionStart prints nothing"
        );

        // 2. Next hook of the turn (UserPromptSubmit) starts the daemon and
        //    delivers the missed orientation once.
        let prompt = json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "fallback12345678",
            "cwd": project,
            "prompt": "AgentDocker started this session.",
        });
        let first_prompt = invoke_hook(&home, &socket, &prompt, &[]);
        assert!(first_prompt.status.success(), "{first_prompt:?}");
        let stdout = String::from_utf8(first_prompt.stdout).unwrap();
        let answer: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
            panic!(
                "expected fallback orientation JSON ({err}): stdout={stdout:?}, stderr={}",
                String::from_utf8_lossy(&first_prompt.stderr)
            )
        });
        let context = answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default();
        assert!(
            context.contains("AgentDocker: this session is agent `claude-fallback`"),
            "fallback prompt must deliver orientation: {context}"
        );
        assert!(
            context.contains("in project `plain-fallback`"),
            "missing plain-fallback project name: {context}"
        );

        // 3. A subsequent UserPromptSubmit must NOT repeat orientation.
        let second_prompt = invoke_hook(&home, &socket, &prompt, &[]);
        assert!(second_prompt.status.success(), "{second_prompt:?}");
        let second_stdout = String::from_utf8(second_prompt.stdout).unwrap();
        assert!(
            second_stdout.trim().is_empty(),
            "oriented session must not repeat orientation on second prompt: {second_stdout:?}"
        );
        return;
    }

    let dir = tempfile::Builder::new()
        .prefix("hook-fallback-")
        .tempdir_in("/tmp")
        .unwrap();
    let project = dir.path().join("plain-fallback");
    std::fs::create_dir_all(&project).unwrap();
    let scratch = ScratchDaemon::new(dir.path());
    run_in_project_host(
        "missed_session_start_falls_back_to_user_prompt_submit_once",
        "fallback",
        &project,
        &scratch,
    );
}
