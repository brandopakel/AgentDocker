//! Run the CLI against a private home and socket with known caller ancestry.
use serde_json::Value;
use std::{fs, path::Path, process::Command};

const DETACHED_RUNNER: &str = r#"
import json, os, subprocess, sys, time

spec_path = sys.argv[1]
out_path = sys.argv[2]
with open(spec_path, "r", encoding="utf-8") as f:
    spec = json.load(f)

mid_pid = os.fork()
if mid_pid > 0:
    os.waitpid(mid_pid, 0)
    deadline = time.monotonic() + 30.0
    while not os.path.exists(out_path):
        if time.monotonic() >= deadline:
            sys.stderr.write("detached runner timed out waiting for output\n")
            sys.exit(124)
        time.sleep(0.01)
    sys.exit(0)

os.setsid()
parent_mid = os.getpid()
grand_pid = os.fork()
if grand_pid > 0:
    os._exit(0)

# Wait briefly until reparented away from the intermediate process.
deadline = time.monotonic() + 2.0
while os.getppid() == parent_mid and time.monotonic() < deadline:
    time.sleep(0.005)

proc = subprocess.run(
    spec["argv"],
    cwd=spec["cwd"],
    env=spec["env"],
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
)
tmp_path = out_path + ".tmp"
with open(tmp_path, "w", encoding="utf-8") as f:
    json.dump(
        {
            "code": proc.returncode,
            "stdout": proc.stdout.decode("utf-8", errors="replace"),
            "stderr": proc.stderr.decode("utf-8", errors="replace"),
        },
        f,
    )
os.replace(tmp_path, out_path)
os._exit(0)
"#;

pub(super) struct RunOut {
    pub(super) code: i32,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

impl RunOut {
    pub(super) fn success(&self) -> bool {
        self.code == 0
    }
}

pub(super) fn base_env(
    home: &Path,
    socket: &Path,
    extra: &[(&str, &str)],
) -> Vec<(String, String)> {
    let mut env = std::collections::BTreeMap::new();
    for (key, val) in std::env::vars() {
        if key.starts_with("AGENTDOCKER_")
            || matches!(
                key.as_str(),
                "CLAUDECODE"
                    | "CLAUDE_CODE_SESSION_ID"
                    | "CLAUDE_CONFIG_DIR"
                    | "CODEX_HOME"
                    | "CODEX_THREAD_ID"
                    | "ANTIGRAVITY_CONVERSATION_ID"
            )
        {
            continue;
        }
        env.insert(key, val);
    }
    env.insert(
        "HOME".into(),
        home.with_file_name("user-home").display().to_string(),
    );
    env.insert("AGENTDOCKER_HOME".into(), home.display().to_string());
    env.insert("AGENTDOCKER_SOCKET".into(), socket.display().to_string());
    env.insert("AGENTDOCKER_NO_AUTOSTART".into(), "1".into());
    env.insert("AGENTDOCKER_NO_NOTIFICATIONS".into(), "1".into());
    for (k, v) in extra {
        env.insert((*k).to_owned(), (*v).to_owned());
    }
    env.into_iter().collect()
}

/// Run `agentdocker` directly as a child of the test process (for commands that
/// do not require being outside an agent's process ancestry, or to test
/// refusal under explicit provider env vars / `--as`).
pub(super) fn run_direct(
    cwd: &Path,
    home: &Path,
    socket: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> RunOut {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentdocker"));
    cmd.args(args).current_dir(cwd).env_clear();
    for (k, v) in base_env(home, socket, extra_env) {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run agentdocker");
    RunOut {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// Run `agentdocker` double-forked (reparented away from any provider session
/// hosting the test suite) with provider environment variables stripped, so
/// person-only checks pass faithfully without any env-var bypass.
pub(super) fn run_as_person(
    cwd: &Path,
    home: &Path,
    socket: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> RunOut {
    let ipc = tempfile::tempdir_in("/tmp").unwrap();
    let spec_path = ipc.path().join("spec.json");
    let out_path = ipc.path().join("out.json");
    let mut argv = vec![env!("CARGO_BIN_EXE_agentdocker").to_owned()];
    argv.extend(args.iter().map(|s| (*s).to_owned()));
    let env_map: serde_json::Map<String, Value> = base_env(home, socket, extra_env)
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    let spec = serde_json::json!({
        "argv": argv,
        "cwd": cwd.display().to_string(),
        "env": env_map,
    });
    fs::write(&spec_path, serde_json::to_vec(&spec).unwrap()).unwrap();

    let status = Command::new("python3")
        .arg("-c")
        .arg(DETACHED_RUNNER)
        .arg(&spec_path)
        .arg(&out_path)
        .output()
        .expect("run detached python3 helper");
    assert!(
        status.status.success(),
        "detached runner failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let parsed: Value = serde_json::from_slice(&fs::read(&out_path).unwrap()).unwrap();
    RunOut {
        code: parsed["code"].as_i64().unwrap() as i32,
        stdout: parsed["stdout"].as_str().unwrap().to_owned(),
        stderr: parsed["stderr"].as_str().unwrap().to_owned(),
    }
}
