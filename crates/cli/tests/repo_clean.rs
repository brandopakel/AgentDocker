//! End-to-end CLI tests for `agentdocker repo`, `agentdocker repo clean`,
//! `agentdocker agentfile upgrade` receipts, and `--include-setup`.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use agentdocker_core::paths;
use agentdocker_core::repo::{
    EXCLUDE_COMMENT, SETUP_REMOVE_HINT, WITNESS_HOOK_CHAINED, WITNESS_HOOK_LOCK, WITNESS_HOOK_MARK,
};
use agentdocker_host::presence::OwnerRecord;
use agentdocker_host::repo as host_repo;
use serde_json::Value;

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

struct RunOut {
    code: i32,
    stdout: String,
    stderr: String,
}

impl RunOut {
    fn success(&self) -> bool {
        self.code == 0
    }
}

fn base_env(home: &Path, socket: &Path, extra: &[(&str, &str)]) -> Vec<(String, String)> {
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
fn run_direct(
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
fn run_as_person(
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

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let null_cfg = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let out = Command::new("git")
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", null_cfg)
        .env("GIT_CONFIG_SYSTEM", null_cfg)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init_repo(dir: &Path) -> (PathBuf, PathBuf) {
    fs::create_dir_all(dir).unwrap();
    git_ok(dir, &["init", "-q", "-b", "main"]);
    git_ok(dir, &["config", "user.email", "test@example.invalid"]);
    git_ok(dir, &["config", "user.name", "Tester"]);
    fs::write(dir.join("README.md"), "hello\n").unwrap();
    git_ok(dir, &["add", "README.md"]);
    git_ok(dir, &["commit", "-qm", "initial"]);
    host_repo::resolve_repo(dir).unwrap()
}

struct TestDaemon {
    child: Child,
}

impl TestDaemon {
    fn start(home: &Path, socket: &Path) -> Self {
        fs::create_dir_all(home).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentdocker"));
        cmd.args([
            "daemon",
            "run",
            "--home",
            &home.display().to_string(),
            "--socket",
            &socket.display().to_string(),
        ])
        .env_clear();
        for (k, v) in base_env(home, socket, &[]) {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let daemon = Self {
            child: cmd.spawn().expect("spawn test agentd"),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let ping = run_direct(home, home, socket, &["ping"], &[]);
            if ping.success() {
                return daemon;
            }
            assert!(
                Instant::now() < deadline,
                "test agentd did not become ready at {}: {}",
                socket.display(),
                ping.stderr
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn offline_repo_inspect_preview_apply_show_list_and_leftovers() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let home = tmp.path().join("home");
    let socket = tmp.path().join("d.sock");
    let (root, common) = init_repo(&tmp.path().join("repo"));

    // Set up custom exclude (no trailing newline) + AgentDocker block, recorded in ledger.
    let info_dir = common.join("info");
    fs::create_dir_all(&info_dir).unwrap();
    let exclude_path = info_dir.join("exclude");
    let exclude_orig = "*.secret-exclude";
    fs::write(
        &exclude_path,
        format!("{exclude_orig}\n{EXCLUDE_COMMENT}\n/.agentdocker/worktrees/\n"),
    )
    .unwrap();

    // Set up custom hook moved to chained + witness hook + lock.
    let hooks_dir = common.join("hooks");
    fs::create_dir_all(&hooks_dir).unwrap();
    let hook_orig = "#!/bin/sh\necho custom-hook\n";
    let chained_path = hooks_dir.join(WITNESS_HOOK_CHAINED);
    let hook_path = hooks_dir.join("post-commit");
    let lock_path = hooks_dir.join(WITNESS_HOOK_LOCK);
    fs::write(&chained_path, hook_orig).unwrap();
    fs::set_permissions(&chained_path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        &hook_path,
        format!("#!/bin/sh\n{WITNESS_HOOK_MARK}\nexit 0\n"),
    )
    .unwrap();
    fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(&lock_path, "").unwrap();

    // Create two linked worktrees under .agentdocker/worktrees/: one clean, one hand-deleted (dangling).
    let wt_home = root.join(".agentdocker/worktrees");
    fs::create_dir_all(&wt_home).unwrap();
    let wt_clean = wt_home.join("wt-clean");
    let wt_dangling = wt_home.join("wt-dangling");
    git_ok(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent/clean",
            "--",
            &wt_clean.display().to_string(),
            "HEAD",
        ],
    );
    git_ok(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent/dangling",
            "--",
            &wt_dangling.display().to_string(),
            "HEAD",
        ],
    );
    fs::remove_dir_all(&wt_dangling).unwrap();

    // Record repository ledger.
    let ledger_lock = host_repo::acquire_lock(&home, &common, Duration::from_secs(2)).unwrap();
    host_repo::update_ledger_locked(&home, &common, &root, &ledger_lock, |ledger| {
        ledger.record_dir(root.join(".agentdocker"));
        ledger.record_dir(wt_home.clone());
        ledger.record_exclude(true, false, "/.agentdocker/worktrees/".to_owned());
        ledger.record_witness_hook(true);
    })
    .unwrap();
    drop(ledger_lock);

    // One stale probe (>10m) and one fresh probe.
    let stale_probe = root.join(".agentdocker-probe-stale");
    let fresh_probe = root.join(".agentdocker-mount-fresh");
    fs::write(&stale_probe, b"old").unwrap();
    fs::write(&fresh_probe, b"new").unwrap();
    let old_time = filetime::FileTime::from_unix_time(1_600_000_000, 0);
    filetime::set_file_mtime(&stale_probe, old_time).unwrap();

    // 1. Inspect without starting a daemon.
    let inspect = run_direct(&root, &home, &socket, &["repo", "--json"], &[]);
    assert!(inspect.success(), "{}", inspect.stderr);
    assert!(!socket.exists(), "inspect must never start agentd");
    let fp: Value = serde_json::from_str(&inspect.stdout).unwrap();
    assert_eq!(fp["ledger_present"], true);
    assert_eq!(fp["witness_hook"]["hook_is_ours"], true);
    assert_eq!(fp["witness_hook"]["chained_present"], true);
    assert_eq!(fp["exclude"]["rules"][0], "/.agentdocker/worktrees/");
    assert_eq!(fp["worktrees"].as_array().unwrap().len(), 2);

    // `--leftovers` exits 1 when AgentDocker footprint is present.
    let left_before = run_direct(&root, &home, &socket, &["repo", "--leftovers"], &[]);
    assert_eq!(left_before.code, 1);

    // 2. Offline preview (as person) saves prepared receipt without mutating repo.
    let preview = run_as_person(
        &root,
        &home,
        &socket,
        &["repo", "clean", "--preview", "--json"],
        &[],
    );
    assert!(preview.success(), "{}", preview.stderr);
    let preview_val: Value = serde_json::from_str(&preview.stdout).unwrap();
    let id = preview_val["id"].as_str().unwrap().to_owned();
    assert_eq!(preview_val["phase"], "prepared");
    assert_eq!(preview_val["offline"], true);
    assert!(wt_clean.exists(), "preview must not remove worktree");
    assert!(stale_probe.exists(), "preview must not remove probe");

    // Receipt file is private (`0600`), and `--show` / `--list` never leak private file bytes.
    let receipt_file = home.join("repos/receipts").join(format!("{id}.json"));
    assert_eq!(
        fs::metadata(&receipt_file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let shown = run_direct(
        &root,
        &home,
        &socket,
        &["repo", "clean", "--show", &id, "--json"],
        &[],
    );
    assert!(shown.success(), "{}", shown.stderr);
    assert!(!shown.stdout.contains("secret-exclude"), "{}", shown.stdout);
    let listed = run_direct(
        &root,
        &home,
        &socket,
        &["repo", "clean", "--list", "--json"],
        &[],
    );
    assert!(listed.success(), "{}", listed.stderr);
    let list_val: Value = serde_json::from_str(&listed.stdout).unwrap();
    assert!(
        list_val["receipts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == id),
        "{list_val}"
    );

    // 3. Apply the prepared receipt offline (from outside the repo to verify receipt path lookup).
    let applied = run_as_person(
        tmp.path(),
        &home,
        &socket,
        &["repo", "clean", "--apply", &id, "--json"],
        &[],
    );
    assert!(applied.success(), "{}", applied.stderr);
    let applied_val: Value = serde_json::from_str(&applied.stdout).unwrap();
    assert_eq!(applied_val["phase"], "applied");
    assert_eq!(applied_val["offline"], true);
    assert!(!wt_clean.exists());
    assert!(!root.join(".agentdocker").exists());
    assert_eq!(fs::read_to_string(&exclude_path).unwrap(), exclude_orig);
    assert_eq!(fs::read_to_string(&hook_path).unwrap(), hook_orig);
    assert!(!chained_path.exists());
    assert!(!lock_path.exists());
    assert!(!stale_probe.exists());
    assert!(fresh_probe.exists(), "fresh probe must stay offline");

    // After removing the kept fresh probe, `repo --leftovers` exits 0.
    fs::remove_file(&fresh_probe).unwrap();
    let left_after = run_direct(&root, &home, &socket, &["repo", "--leftovers"], &[]);
    assert!(
        left_after.success(),
        "expected clean repo: stdout={} stderr={}",
        left_after.stdout,
        left_after.stderr
    );
}

#[test]
fn online_repo_clean_uses_daemon_fenced_request_and_refuses_agent_caller() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let home = tmp.path().join("home");
    let socket = tmp.path().join("d.sock");
    let (root, common) = init_repo(&tmp.path().join("repo"));

    let _daemon = TestDaemon::start(&home, &socket);

    // Register an agent, create a witnessed worktree through the daemon, then deregister it.
    let reg = run_as_person(
        &root,
        &home,
        &socket,
        &[
            "register",
            "--name",
            "worker",
            "--runtime",
            "custom",
            "--workdir",
            &root.display().to_string(),
        ],
        &[],
    );
    assert!(reg.success(), "{}", reg.stderr);
    let agent_id = reg.stdout.trim().to_owned();

    let wt = run_as_person(
        &root,
        &home,
        &socket,
        &[
            "worktree-create",
            "--as",
            &agent_id,
            "--branch",
            "agent/online",
        ],
        &[],
    );
    assert!(wt.success(), "{}", wt.stderr);
    let wt_path = PathBuf::from(wt.stdout.trim());
    assert!(wt_path.exists());
    assert!(common.join("hooks/post-commit").exists());

    let dereg = run_as_person(
        &root,
        &home,
        &socket,
        &["deregister", "--as", &agent_id],
        &[],
    );
    assert!(dereg.success(), "{}", dereg.stderr);

    // Agent caller is refused online (`--as <agent>`).
    let refused_online = run_as_person(
        &root,
        &home,
        &socket,
        &["repo", "clean", "--as", &agent_id],
        &[],
    );
    assert!(
        !refused_online.success(),
        "agent caller must be refused online"
    );
    assert!(wt_path.exists(), "refused clean must not remove worktree");

    // Provider environment variable is refused offline too.
    let vacant_sock = tmp.path().join("vacant.sock");
    let refused_env = run_as_person(
        &root,
        &home,
        &vacant_sock,
        &["repo", "clean"],
        &[("CLAUDECODE", "1")],
    );
    assert!(
        !refused_env.success(),
        "provider env must be refused offline"
    );
    assert!(
        refused_env.stderr.contains("only the person"),
        "{}",
        refused_env.stderr
    );

    // Person runs online clean through the live daemon.
    let cleaned = run_as_person(&root, &home, &socket, &["repo", "clean", "--json"], &[]);
    assert!(cleaned.success(), "{}", cleaned.stderr);
    let val: Value = serde_json::from_str(&cleaned.stdout).unwrap();
    assert_eq!(val["phase"], "applied");
    assert!(!val["offline"].as_bool().unwrap_or(false), "{val}");
    assert!(!wt_path.exists());
    assert!(!common.join("hooks/post-commit").exists());
    assert!(!common.join("hooks").join(WITNESS_HOOK_LOCK).exists());

    // `repo --leftovers` is clean now.
    let left = run_direct(&root, &home, &socket, &["repo", "--leftovers"], &[]);
    assert!(left.success(), "{}", left.stderr);

    // Daemon event log emitted `repo_cleaned` with this receipt id.
    let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    std::io::Write::write_all(&mut stream, b"{\"op\":\"events\",\"replay\":20}\n").unwrap();
    let mut reader = std::io::BufReader::new(stream);
    let mut found_repo_cleaned = false;
    let receipt_id = val["id"].as_str().unwrap();
    while !found_repo_cleaned {
        let mut line = String::new();
        match std::io::BufRead::read_line(&mut reader, &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if let Ok(agentdocker_core::Response::Event { event }) =
                    serde_json::from_str::<agentdocker_core::Response>(&line)
                    && let agentdocker_core::EventKind::RepoCleaned { receipt_id: id, .. } =
                        event.kind
                    && id == receipt_id
                {
                    found_repo_cleaned = true;
                }
            }
        }
    }
    assert!(
        found_repo_cleaned,
        "expected repo_cleaned event for receipt {receipt_id}"
    );
}

#[test]
fn offline_clean_refuses_ambiguous_daemon_state() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let home = tmp.path().join("home");
    let socket = tmp.path().join("d.sock");
    let (root, _) = init_repo(&tmp.path().join("repo"));

    // Write a live owner record to the daemon lock file with no socket listening
    // (`Reading::Held`, as during startup or shutdown).
    fs::create_dir_all(&home).unwrap();
    let daemon_lock = paths::daemon_lock(&home, &socket);
    let owner = OwnerRecord::this_process();
    fs::write(
        &daemon_lock,
        format!("{}\n", serde_json::to_string(&owner).unwrap()),
    )
    .unwrap();

    let probe = root.join(".agentdocker-probe-ambig");
    fs::write(&probe, b"x").unwrap();
    filetime::set_file_mtime(&probe, filetime::FileTime::from_unix_time(1_600_000_000, 0)).unwrap();

    let out = run_as_person(&root, &home, &socket, &["repo", "clean"], &[]);
    assert!(
        !out.success(),
        "ambiguous daemon state must refuse offline clean"
    );
    assert!(
        out.stderr.contains("ambiguous"),
        "expected ambiguous refusal, got: {}",
        out.stderr
    );
    assert!(probe.exists(), "refused clean must leave repository intact");
}

#[test]
fn agentfile_upgrade_writes_setup_receipt_supports_undo_and_excluded_from_leftovers() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let home = tmp.path().join("home");
    let socket = tmp.path().join("d.sock");
    let (root, _) = init_repo(&tmp.path().join("repo"));

    let agentfile = root.join("Agentfile.toml");
    let v1 =
        "# Team file\n[agents.worker]\nruntime = \"custom\"\ncommand = [\"echo\", \"$HOME\"]\n";
    fs::write(&agentfile, v1).unwrap();

    let upgraded = run_direct(&root, &home, &socket, &["agentfile", "upgrade"], &[]);
    assert!(upgraded.success(), "{}", upgraded.stderr);
    let undo_line = upgraded
        .stdout
        .lines()
        .find(|l| l.contains("agentdocker setup --undo "))
        .unwrap_or_else(|| panic!("expected undo hint in stdout:\n{}", upgraded.stdout));
    let plan_id = undo_line
        .split("agentdocker setup --undo ")
        .nth(1)
        .unwrap()
        .trim()
        .to_owned();
    uuid::Uuid::parse_str(&plan_id).unwrap();

    let v2 = fs::read_to_string(&agentfile).unwrap();
    assert!(v2.contains("version = 2"), "{v2}");
    let receipt = home.join("setup").join(format!("{plan_id}.json"));
    assert_eq!(
        fs::metadata(&receipt).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // `agentdocker repo` shows the upgrade undo id, while `repo --leftovers` and `setup --leftovers` both exit 0.
    let inspect = run_direct(&root, &home, &socket, &["repo", "--json"], &[]);
    assert!(inspect.success(), "{}", inspect.stderr);
    let fp: Value = serde_json::from_str(&inspect.stdout).unwrap();
    let setup_entries = fp["repo_setup"].as_array().unwrap();
    assert_eq!(setup_entries.len(), 1, "{fp}");
    assert_eq!(setup_entries[0]["is_agentfile_upgrade"], true);
    assert_eq!(setup_entries[0]["receipt_id"], plan_id);

    let repo_left = run_direct(&root, &home, &socket, &["repo", "--leftovers"], &[]);
    assert!(
        repo_left.success(),
        "agentfile upgrade alone must never trigger repo --leftovers: {}",
        repo_left.stderr
    );

    let setup_left = run_direct(
        &root,
        &home,
        &socket,
        &["setup", "--leftovers"],
        &[
            ("HOME", &tmp.path().join("fake-home").display().to_string()),
            (
                "CODEX_HOME",
                &tmp.path().join("fake-codex").display().to_string(),
            ),
            (
                "CLAUDE_CONFIG_DIR",
                &tmp.path().join("fake-claude").display().to_string(),
            ),
            ("SHELL", "/bin/zsh"),
        ],
    );
    assert!(
        setup_left.success(),
        "agentfile upgrade must never trigger setup --leftovers: {}",
        setup_left.stderr
    );

    // `setup --undo <id>` restores version 1 verbatim, and `repo` stops listing it.
    let undone = run_direct(&root, &home, &socket, &["setup", "--undo", &plan_id], &[]);
    assert!(undone.success(), "{}", undone.stderr);
    assert_eq!(fs::read_to_string(&agentfile).unwrap(), v1);

    let inspect_after = run_direct(&root, &home, &socket, &["repo", "--json"], &[]);
    assert!(inspect_after.success(), "{}", inspect_after.stderr);
    let fp_after: Value = serde_json::from_str(&inspect_after.stdout).unwrap();
    assert!(
        fp_after["repo_setup"].as_array().is_none_or(Vec::is_empty),
        "undone upgrade must not stay listed: {fp_after}"
    );
}

#[test]
fn repo_lists_setup_entries_keeps_them_by_default_and_include_setup_preserves_history() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let home = tmp.path().join("home");
    let socket = tmp.path().join("d.sock");
    let (root, common) = init_repo(&tmp.path().join("repo"));

    // Existing user pre-commit hook and repo-local Claude settings.
    let hooks_dir = common.join("hooks");
    fs::create_dir_all(&hooks_dir).unwrap();
    let pre_commit = hooks_dir.join("pre-commit");
    let orig_pre_commit = "#!/bin/sh\necho user-pre-commit\n";
    fs::write(&pre_commit, orig_pre_commit).unwrap();
    fs::set_permissions(&pre_commit, fs::Permissions::from_mode(0o755)).unwrap();

    fs::create_dir_all(root.join(".claude")).unwrap();
    let claude_settings = root.join(".claude/settings.json");
    fs::write(
        &claude_settings,
        "{\n  \"permissions\": {\n    \"allow\": [\"Read\"]\n  }\n}\n",
    )
    .unwrap();

    // Wire repo-local hooks and git pre-commit hook via setup/hook install.
    let hi = run_direct(
        &root,
        &home,
        &socket,
        &["hook", "install", "claude-code"],
        &[],
    );
    assert!(hi.success(), "{}", hi.stderr);

    let gh = run_direct(
        &root,
        &home,
        &socket,
        &["setup", "--git-hook", "--json"],
        &[],
    );
    assert!(gh.success(), "{}", gh.stderr);
    let gh_val: Value = serde_json::from_str(&gh.stdout).unwrap();
    let gh_id = gh_val["id"].as_str().unwrap();
    let gh_apply = run_direct(&root, &home, &socket, &["setup", "--apply", gh_id], &[]);
    assert!(gh_apply.success(), "{}", gh_apply.stderr);
    assert!(
        fs::read_to_string(&pre_commit)
            .unwrap()
            .contains("agentdocker"),
        "pre-commit block should be installed after setup --apply"
    );

    // Also place a witness hook + lock so `repo clean` has repo footprint to clean.
    fs::write(
        hooks_dir.join("post-commit"),
        format!("#!/bin/sh\n{WITNESS_HOOK_MARK}\nexit 0\n"),
    )
    .unwrap();
    fs::write(hooks_dir.join(WITNESS_HOOK_LOCK), "").unwrap();

    // `agentdocker repo` lists both repo-local setup entries with SETUP_REMOVE_HINT.
    let inspect = run_direct(&root, &home, &socket, &["repo"], &[]);
    assert!(inspect.success(), "{}", inspect.stderr);
    assert!(
        inspect.stdout.contains(SETUP_REMOVE_HINT),
        "expected setup remove hint:\n{}",
        inspect.stdout
    );
    assert_eq!(
        run_direct(&root, &home, &socket, &["repo", "--leftovers"], &[]).code,
        1
    );

    // Default `repo clean` removes witness hook/lock and leaves repo-local setup untouched.
    let default_clean = run_as_person(&root, &home, &socket, &["repo", "clean", "--json"], &[]);
    assert!(default_clean.success(), "{}", default_clean.stderr);
    let default_val: Value = serde_json::from_str(&default_clean.stdout).unwrap();
    assert!(default_val.get("setup_plan_id").is_none() || default_val["setup_plan_id"].is_null());
    assert!(!hooks_dir.join("post-commit").exists());
    assert!(
        fs::read_to_string(&pre_commit)
            .unwrap()
            .contains("agentdocker"),
        "default repo clean must leave pre-commit setup block intact"
    );
    assert!(
        fs::read_to_string(&claude_settings)
            .unwrap()
            .contains("agentdocker"),
        "default repo clean must leave repo-local hooks intact"
    );
    assert_eq!(
        run_direct(&root, &home, &socket, &["repo", "--leftovers"], &[]).code,
        1
    );

    // `--include-setup` delegates to setup's own Format-2 removal plan in `<home>/setup/`.
    let with_setup = run_as_person(
        &root,
        &home,
        &socket,
        &["repo", "clean", "--include-setup", "--json"],
        &[],
    );
    assert!(with_setup.success(), "{}", with_setup.stderr);
    let with_setup_val: Value = serde_json::from_str(&with_setup.stdout).unwrap();
    let setup_plan_id = with_setup_val["setup_plan_id"]
        .as_str()
        .expect("setup_plan_id recorded")
        .to_owned();
    assert!(
        home.join("setup")
            .join(format!("{setup_plan_id}.json"))
            .exists(),
        "setup removal receipt must live in <home>/setup/"
    );
    assert_eq!(fs::read_to_string(&pre_commit).unwrap(), orig_pre_commit);
    let cleaned_claude = fs::read_to_string(&claude_settings).unwrap();
    assert!(!cleaned_claude.contains("agentdocker"), "{cleaned_claude}");
    assert!(cleaned_claude.contains("permissions"), "{cleaned_claude}");

    // Repository is now completely clean.
    assert!(
        run_direct(&root, &home, &socket, &["repo", "--leftovers"], &[]).success(),
        "repo should have zero leftovers after --include-setup"
    );

    // Setup's History & undo still work cleanly on the removal plan.
    let undo_setup = run_direct(
        &root,
        &home,
        &socket,
        &["setup", "--undo", &setup_plan_id],
        &[],
    );
    assert!(undo_setup.success(), "{}", undo_setup.stderr);
    assert!(
        fs::read_to_string(&pre_commit)
            .unwrap()
            .contains("agentdocker")
    );
    assert!(
        fs::read_to_string(&claude_settings)
            .unwrap()
            .contains("agentdocker")
    );
}
