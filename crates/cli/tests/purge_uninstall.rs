//! End-to-end Unix CLI integration tests for `desktop uninstall --purge`,
//! service file ownership verification, Funnel uninstall dry-run, and
//! repository/state-home safeguards.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agentdocker_core::paths;
use agentdocker_host::{dirs, lock};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn base_env(
    user_home: &Path,
    state_home: &Path,
    socket: &Path,
    tmpdir: &Path,
    extra: &[(&str, &str)],
) -> Vec<(String, String)> {
    let mut env = BTreeMap::new();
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
                    | "DBUS_SESSION_BUS_ADDRESS"
                    | "XDG_RUNTIME_DIR"
                    | "XDG_CONFIG_HOME"
                    | "XDG_DATA_HOME"
                    | "XDG_DATA_DIRS"
                    | "XDG_CACHE_HOME"
                    | "XDG_STATE_HOME"
            )
        {
            continue;
        }
        env.insert(key, val);
    }
    env.insert("HOME".into(), user_home.display().to_string());
    env.insert("TMPDIR".into(), tmpdir.display().to_string());
    // Keep PATH restricted to standard system utilities (`ps`, `git`, `sh`) so
    // purge tests stay independent of host provider CLIs or user-bus helpers.
    env.insert("PATH".into(), "/usr/bin:/bin".into());
    env.insert("AGENTDOCKER_HOME".into(), state_home.display().to_string());
    env.insert("AGENTDOCKER_SOCKET".into(), socket.display().to_string());
    env.insert("AGENTDOCKER_NO_AUTOSTART".into(), "1".into());
    env.insert("AGENTDOCKER_NO_NOTIFICATIONS".into(), "1".into());
    for (k, v) in extra {
        env.insert((*k).to_owned(), (*v).to_owned());
    }
    env.into_iter().collect()
}

struct RunOut {
    code: i32,
    stdout: String,
    stderr: String,
}

fn run_cli(
    user_home: &Path,
    state_home: &Path,
    socket: &Path,
    tmpdir: &Path,
    args: &[&str],
    extra: &[(&str, &str)],
) -> RunOut {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentdocker"));
    cmd.args(args).env_clear();
    for (k, v) in base_env(user_home, state_home, socket, tmpdir, extra) {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run agentdocker");
    RunOut {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn file_hash(path: &Path) -> String {
    let mut file = fs::File::open(path).unwrap();
    let mut digest = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    format!("{:x}", digest.finalize())
}

fn tree_hash(root: &Path) -> String {
    fn visit(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                visit(root, &path, files);
            } else {
                let exec = meta.permissions().mode() & 0o111;
                files.insert(
                    path.strip_prefix(root).unwrap().to_owned(),
                    format!("{exec:o}:{}", file_hash(&path)),
                );
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    let mut hash = Sha256::new();
    for (path, digest) in files {
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update([0]);
        hash.update(digest.as_bytes());
        hash.update([0]);
    }
    format!("{:x}", hash.finalize())
}

struct ScratchInstall {
    root: PathBuf,
    bin: PathBuf,
    version_dir: PathBuf,
}

/// Build a structurally valid managed desktop installation under `prefix` using
/// lightweight executable stubs so `checked_version` and `tree_hash` verify the
/// full release layout without hashing multi-hundred-MiB unoptimized debug
/// binaries on every preview/apply pass.
fn populate_managed_install(prefix: &Path) -> ScratchInstall {
    let prefix = fs::canonicalize(prefix).unwrap();
    let root = prefix.join(".local/share/agentdocker/desktop");
    let bin = prefix.join(".local/bin");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&bin).unwrap();
    dirs::secure_state_dir(&root).unwrap();
    dirs::secure_state_dir(&root.join("versions")).unwrap();
    dirs::secure_state_dir(&root.join("generations")).unwrap();

    let payload_name = if cfg!(target_os = "macos") {
        "AgentDocker.app"
    } else {
        "agentdocker-desktop"
    };
    let bin_subdir = if cfg!(target_os = "macos") {
        "Contents/MacOS"
    } else {
        "bin"
    };
    let stage = prefix.join(".stage-payload").join(payload_name);
    let bin_dir = stage.join(bin_subdir);
    fs::create_dir_all(&bin_dir).unwrap();

    for name in ["agentdocker", "agentd", "agentdocker-ui"] {
        let p = bin_dir.join(name);
        fs::write(&p, format!("#!/bin/sh\n# stub {name}\nexit 0\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let target = if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "aarch64-apple-darwin"
        } else {
            "x86_64-apple-darwin"
        }
    } else if cfg!(target_arch = "aarch64") {
        "aarch64-unknown-linux-gnu"
    } else {
        "x86_64-unknown-linux-gnu"
    };
    let build_json = json!({
        "format": 1,
        "product": "agentdocker",
        "version": "0.1.0-test",
        "source_commit": "0123456789abcdef0123456789abcdef01234567",
        "state_schema": agentd::STATE_SCHEMA_VERSION,
        "target": target,
        "installation_lock": 1,
        "launcher_redirect": 1,
        "binary_sha256": {
            "agentdocker": file_hash(&bin_dir.join("agentdocker")),
            "agentd": file_hash(&bin_dir.join("agentd")),
            "agentdocker-ui": file_hash(&bin_dir.join("agentdocker-ui")),
        }
    });
    let build_meta = if cfg!(target_os = "macos") {
        stage.join("Contents/Resources/build.json")
    } else {
        stage.join("build.json")
    };
    fs::create_dir_all(build_meta.parent().unwrap()).unwrap();
    fs::write(&build_meta, serde_json::to_vec_pretty(&build_json).unwrap()).unwrap();

    let id = tree_hash(&stage);
    let version_dir = root.join("versions").join(&id);
    fs::create_dir_all(&version_dir).unwrap();
    fs::rename(&stage, version_dir.join(payload_name)).unwrap();
    let _ = fs::remove_dir(prefix.join(".stage-payload"));

    let gen_dir = root
        .join("generations")
        .join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(&gen_dir).unwrap();
    let activation = json!({
        "format": 1,
        "current": {
            "id": id,
            "version": "0.1.0-test",
            "source_commit": "0123456789abcdef0123456789abcdef01234567",
            "state_schema": agentd::STATE_SCHEMA_VERSION,
            "target": target,
            "tree_sha256": id,
            "installation_lock": 1,
            "launcher_redirect": 1,
            "payload": payload_name,
        },
        "previous": Value::Null,
    });
    fs::write(
        gen_dir.join("activation.json"),
        serde_json::to_vec_pretty(&activation).unwrap(),
    )
    .unwrap();
    symlink(version_dir.join(payload_name), gen_dir.join("payload")).unwrap();
    symlink(&gen_dir, root.join("current")).unwrap();

    for name in ["agentdocker", "agentd", "agentdocker-ui"] {
        symlink(
            root.join("current/payload").join(bin_subdir).join(name),
            bin.join(name),
        )
        .unwrap();
    }

    ScratchInstall {
        root,
        bin,
        version_dir,
    }
}

fn seed_state_db(home: &Path) {
    dirs::secure_state_dir(home).unwrap();
    let db_path = home.join("state.db");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(&format!(
        "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE agents (id TEXT PRIMARY KEY);
         CREATE TABLE documents (id TEXT PRIMARY KEY, kind TEXT NOT NULL);
         INSERT INTO meta (key, value) VALUES ('schema_version', '{}');
         INSERT INTO documents (id, kind) VALUES ('doc-task-1', 'task');
         INSERT INTO documents (id, kind) VALUES ('doc-mem-1', 'memory');
         INSERT INTO documents (id, kind) VALUES ('doc-plan-1', 'plan');",
        agentd::STATE_SCHEMA_VERSION
    ))
    .unwrap();
    drop(conn);
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn purge_requires_preview_plan_id_reports_d3_counts_and_cleans_owned_while_preserving_foreign() {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let user_home = base.join("user-home");
    let prefix = base.join("prefix");
    let state_home = base.join("state-home");
    let socket = state_home.join("agentd.sock");
    let tmpdir = base.join("tmp");
    for d in [&user_home, &prefix, &state_home, &tmpdir] {
        fs::create_dir_all(d).unwrap();
    }

    let install = populate_managed_install(&prefix);
    seed_state_db(&state_home);

    // Dangling dropped-binary link into store + unrelated tool in bin + foreign file in state_home.
    let dangling = install.bin.join("agentdocker-dropped");
    symlink(
        install.root.join("current/payload/bin/agentdocker-dropped"),
        &dangling,
    )
    .unwrap();
    let foreign_bin = install.bin.join("unrelated-tool");
    fs::write(&foreign_bin, b"#!/bin/sh\necho keep\n").unwrap();
    let foreign_home_file = state_home.join("user-notes.txt");
    fs::write(&foreign_home_file, b"keep this note").unwrap();

    // App temporary file copy in isolated $TMPDIR/agentdocker-files.
    let app_temp = tmpdir.join("agentdocker-files");
    dirs::ensure_private_dir(&app_temp).unwrap();
    let copy_dir = app_temp.join("copy-1");
    dirs::ensure_private_dir(&copy_dir).unwrap();
    fs::write(copy_dir.join("view.txt"), b"temp").unwrap();

    let prefix_str = prefix.to_str().unwrap();

    // 1. --purge without --expect-plan must refuse.
    let no_plan = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &["desktop", "--prefix", prefix_str, "uninstall", "--purge"],
        &[],
    );
    assert_ne!(no_plan.code, 0, "stdout: {}", no_plan.stdout);
    assert!(
        no_plan.stderr.contains("--expect-plan") && no_plan.stderr.contains("--preview"),
        "stderr: {}",
        no_plan.stderr
    );

    // 2. --purge --preview reports D3 state.db counts, backup hint, dangling link, retained foreign file, and plan_id.
    let prev = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--preview",
        ],
        &[],
    );
    assert_eq!(prev.code, 0, "stderr: {}", prev.stderr);
    let report: Value = serde_json::from_str(&prev.stdout).expect("preview json");
    assert_eq!(report["preview"], true);
    let plan_id = report["plan_id"].as_str().expect("plan_id").to_owned();
    assert!(!plan_id.is_empty());
    let db = &report["maintenance"]["state_db"];
    assert_eq!(db["cards"], 1);
    assert_eq!(db["memories"], 1);
    assert_eq!(db["plans"], 1);
    assert!(
        report["backup_hint"]
            .as_str()
            .is_some_and(|s| s.contains("state.db"))
    );
    assert!(
        report["maintenance"]["remove"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some(dangling.to_str().unwrap())),
        "dangling link should be scheduled for removal: {}",
        prev.stdout
    );

    // 3. Mutating the store invalidates --expect-plan <old_id> (D4).
    let extra_link = install.bin.join("agentdocker-extra-dropped");
    symlink(
        install
            .root
            .join("current/payload/bin/agentdocker-extra-dropped"),
        &extra_link,
    )
    .unwrap();
    let stale = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--expect-plan",
            &plan_id,
        ],
        &[],
    );
    assert_ne!(stale.code, 0, "stale plan should fail: {}", stale.stdout);
    assert!(
        stale.stderr.contains("plan changed since preview"),
        "stderr: {}",
        stale.stderr
    );
    assert!(install.version_dir.exists(), "store must remain untouched");

    // 4. Fresh preview + apply removes store, links, app temp files, and state.db, while keeping foreign files (E3).
    let prev2 = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--preview",
        ],
        &[],
    );
    assert_eq!(prev2.code, 0, "stderr: {}", prev2.stderr);
    let report2: Value = serde_json::from_str(&prev2.stdout).unwrap();
    let plan_id2 = report2["plan_id"].as_str().unwrap();

    let applied = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--expect-plan",
            plan_id2,
        ],
        &[],
    );
    assert_eq!(applied.code, 0, "stderr: {}", applied.stderr);
    let done: Value = serde_json::from_str(&applied.stdout).unwrap();
    assert_eq!(done["purged"], true);
    assert!(!install.root.exists(), "desktop store should be gone");
    assert!(dangling.symlink_metadata().is_err());
    assert!(extra_link.symlink_metadata().is_err());
    assert!(!app_temp.exists(), "app temp dir should be gone");
    assert!(
        !state_home.join("state.db").exists(),
        "state.db should be gone"
    );
    // Foreign files preserved and reported in retained.
    assert_eq!(fs::read(&foreign_bin).unwrap(), b"#!/bin/sh\necho keep\n");
    assert_eq!(fs::read(&foreign_home_file).unwrap(), b"keep this note");
    assert!(
        done["maintenance"]["retained"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["path"].as_str() == Some(foreign_home_file.to_str().unwrap())),
        "foreign state home file should be in retained: {}",
        applied.stdout
    );
}

#[test]
fn d1_purge_refuses_live_mcp_process() {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let user_home = base.join("user-home");
    let prefix = base.join("prefix");
    let state_home = base.join("state-home");
    let socket = state_home.join("agentd.sock");
    let tmpdir = base.join("tmp");
    let scratch_bin = base.join("scratch-bin");
    for d in [&user_home, &prefix, &state_home, &tmpdir, &scratch_bin] {
        fs::create_dir_all(d).unwrap();
    }

    let install = populate_managed_install(&prefix);
    dirs::secure_state_dir(&state_home).unwrap();
    dirs::mark_state_home(&state_home);
    let prefix_str = prefix.to_str().unwrap();

    // Start a real scratch `agentd` (via symlink outside the store) so
    // `agentdocker mcp` registers and enters its live stdio pump loop, then
    // stop `agentd` so ONLY `agentdocker mcp` stays alive (reproducing the
    // exact D1 race where no daemon runs, only an MCP process).
    let scratch_agentd = scratch_bin.join("agentd");
    symlink(env!("CARGO_BIN_EXE_agentdocker"), &scratch_agentd).unwrap();
    let mut daemon_cmd = Command::new(&scratch_agentd);
    daemon_cmd
        .args([
            "--home",
            state_home.to_str().unwrap(),
            "--socket",
            socket.to_str().unwrap(),
        ])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in base_env(&user_home, &state_home, &socket, &tmpdir, &[]) {
        daemon_cmd.env(k, v);
    }
    let mut daemon = daemon_cmd.spawn().expect("spawn scratch agentd");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !socket.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(socket.exists(), "scratch agentd did not bind socket");

    // Start a real live `agentdocker mcp` process with argv[0] set to the
    // installed managed bin link in a clean non-git directory so registration
    // completes promptly and reliably.
    let mut mcp_cmd = Command::new(env!("CARGO_BIN_EXE_agentdocker"));
    mcp_cmd
        .arg0(install.bin.join("agentdocker"))
        .args(["mcp", "--name", "trial-mcp"])
        .current_dir(&user_home)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in base_env(&user_home, &state_home, &socket, &tmpdir, &[]) {
        mcp_cmd.env(k, v);
    }
    let mut mcp = mcp_cmd.spawn().expect("spawn live agentdocker mcp");
    let mcp_pid = mcp.id();
    // Wait until `agentdocker mcp` prints `serving as` on stderr (confirming
    // registration finished and it entered its stdio pump loop).
    let mcp_stderr = mcp.stderr.take().unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        for line in BufReader::new(mcp_stderr).lines().map_while(Result::ok) {
            if line.contains("serving as") {
                let _ = ready_tx.send(());
                break;
            }
        }
    });
    assert!(
        ready_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .is_ok(),
        "agentdocker mcp did not reach serving state"
    );
    assert!(
        mcp.try_wait().unwrap().is_none(),
        "agentdocker mcp exited prematurely"
    );

    // Stop the scratch daemon cleanly while leaving `agentdocker mcp` running.
    let _ = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &["daemon", "stop"],
        &[],
    );
    let stop_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while daemon.try_wait().unwrap().is_none() && std::time::Instant::now() < stop_deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if daemon.try_wait().unwrap().is_none() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    assert!(
        mcp.try_wait().unwrap().is_none(),
        "agentdocker mcp should stay alive after daemon stops"
    );

    let prev = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--preview",
        ],
        &[],
    );
    assert_eq!(prev.code, 0, "stderr: {}", prev.stderr);
    let report: Value = serde_json::from_str(&prev.stdout).unwrap();
    assert_eq!(report["blocked_by_live_processes"], true);
    assert!(
        report["maintenance"]["live_processes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["pid"].as_u64() == Some(u64::from(mcp_pid))
                && p["role"].as_str() == Some("agentdocker mcp")),
        "preview must list live MCP pid {mcp_pid}: {}",
        prev.stdout
    );
    let plan_id = report["plan_id"].as_str().unwrap();

    // Applying while MCP is alive must refuse without removing store or state home.
    let refused = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--expect-plan",
            plan_id,
        ],
        &[],
    );
    assert_ne!(refused.code, 0, "must refuse live mcp: {}", refused.stdout);
    assert!(
        refused
            .stderr
            .contains("while AgentDocker processes are running"),
        "stderr: {}",
        refused.stderr
    );
    assert!(install.version_dir.exists());

    // Stop MCP, re-preview clean, and verify purge completes.
    let _ = mcp.kill();
    let _ = mcp.wait();

    let prev_clean = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--preview",
        ],
        &[],
    );
    assert_eq!(prev_clean.code, 0, "stderr: {}", prev_clean.stderr);
    let clean_report: Value = serde_json::from_str(&prev_clean.stdout).unwrap();
    assert_eq!(clean_report["blocked_by_live_processes"], false);
    let clean_plan_id = clean_report["plan_id"].as_str().unwrap();

    let applied = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--expect-plan",
            clean_plan_id,
        ],
        &[],
    );
    assert_eq!(applied.code, 0, "stderr: {}", applied.stderr);
    assert!(!install.root.exists());
    assert!(!state_home.exists());
}

#[test]
fn d1_purge_refuses_held_daemon_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let user_home = base.join("user-home");
    let prefix = base.join("prefix");
    let state_home = base.join("state-home");
    let socket = state_home.join("agentd.sock");
    let tmpdir = base.join("tmp");
    for d in [&user_home, &prefix, &state_home, &tmpdir] {
        fs::create_dir_all(d).unwrap();
    }

    let install = populate_managed_install(&prefix);
    dirs::secure_state_dir(&state_home).unwrap();
    dirs::mark_state_home(&state_home);
    let prefix_str = prefix.to_str().unwrap();

    // Hold daemon.lock exclusively, preview so plan_id includes the lock file,
    // then verify Step 2 refuses before touching the store or state home.
    let lock_path = paths::daemon_lock(&state_home, &socket);
    dirs::private_file(&lock_path, true, false).unwrap();
    let held_daemon = lock::try_exclusive(&lock_path).unwrap().unwrap();
    let restart_path = paths::daemon_restart_lock(&socket);
    dirs::private_file(&restart_path, true, false).unwrap();

    let prev_with_lock = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--preview",
        ],
        &[],
    );
    assert_eq!(prev_with_lock.code, 0, "stderr: {}", prev_with_lock.stderr);
    let lock_plan_id = serde_json::from_str::<Value>(&prev_with_lock.stdout).unwrap()["plan_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let locked_out = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--expect-plan",
            &lock_plan_id,
        ],
        &[],
    );
    assert_ne!(locked_out.code, 0, "must refuse held daemon.lock");
    assert!(
        locked_out.stderr.contains("daemon instance lock"),
        "stderr: {}",
        locked_out.stderr
    );
    assert!(install.version_dir.exists());

    // A coordinator that has exited may already be coming back.
    drop(held_daemon);
    let restarting = lock::try_exclusive_existing(&restart_path)
        .unwrap()
        .unwrap();
    let blocked = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--expect-plan",
            &lock_plan_id,
        ],
        &[],
    );
    assert_ne!(blocked.code, 0);
    assert!(
        blocked.stderr.contains("restart is in progress"),
        "{}",
        blocked.stderr
    );
    assert!(install.version_dir.exists());
    assert!(restart_path.exists());
    drop(restarting);
    let applied = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--expect-plan",
            &lock_plan_id,
        ],
        &[],
    );
    assert_eq!(applied.code, 0, "stderr: {}", applied.stderr);
    assert!(!install.root.exists());
    assert!(!state_home.exists());
}

#[test]
fn d3_unverified_custom_home_is_preserved_during_purge() {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let user_home = base.join("user-home");
    let prefix = base.join("prefix");
    let foreign_home = base.join("my-documents");
    let socket = base.join("s.sock");
    let tmpdir = base.join("tmp");
    for d in [&user_home, &prefix, &foreign_home, &tmpdir] {
        fs::create_dir_all(d).unwrap();
    }
    fs::create_dir_all(foreign_home.join("logs")).unwrap();
    fs::write(foreign_home.join("logs/app.log"), b"important").unwrap();

    let install = populate_managed_install(&prefix);
    let prefix_str = prefix.to_str().unwrap();

    let prev = run_cli(
        &user_home,
        &foreign_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--preview",
        ],
        &[],
    );
    assert_eq!(prev.code, 0, "stderr: {}", prev.stderr);
    let report: Value = serde_json::from_str(&prev.stdout).unwrap();
    let plan_id = report["plan_id"].as_str().unwrap();

    let applied = run_cli(
        &user_home,
        &foreign_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--expect-plan",
            plan_id,
        ],
        &[],
    );
    assert_eq!(applied.code, 0, "stderr: {}", applied.stderr);
    assert!(!install.root.exists(), "desktop store should be removed");
    assert_eq!(
        fs::read(foreign_home.join("logs/app.log")).unwrap(),
        b"important",
        "unverified custom home must stay intact"
    );
}

#[test]
fn d4_repo_leftovers_block_purge_and_keep_repos_warns_about_ledgers() {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let user_home = base.join("user-home");
    let prefix = base.join("prefix");
    let state_home = base.join("state-home");
    let socket = state_home.join("agentd.sock");
    let tmpdir = base.join("tmp");
    let repo_dir = base.join("sample-repo");
    for d in [&user_home, &prefix, &state_home, &tmpdir, &repo_dir] {
        fs::create_dir_all(d).unwrap();
    }
    let _install = populate_managed_install(&prefix);
    dirs::secure_state_dir(&state_home).unwrap();
    dirs::mark_state_home(&state_home);

    // Initialize a real git repo and wire an AgentDocker exclude rule + ledger.
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo_dir)
        .status()
        .expect("git init");
    assert!(status.success());
    let common_git = fs::canonicalize(repo_dir.join(".git")).unwrap();
    let project_root = fs::canonicalize(&repo_dir).unwrap();
    let exclude = common_git.join("info/exclude");
    fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    fs::write(
        &exclude,
        format!(
            "{}\n.agentdocker/\n",
            agentdocker_core::repo::EXCLUDE_COMMENT
        ),
    )
    .unwrap();
    let repo_lock = agentdocker_host::repo::acquire_lock(
        &state_home,
        &common_git,
        std::time::Duration::from_secs(5),
    )
    .unwrap();
    agentdocker_host::repo::update_ledger_locked(
        &state_home,
        &common_git,
        &project_root,
        &repo_lock,
        |ledger| {
            ledger.exclude = Some(agentdocker_core::repo::ExcludeRecord {
                existed_before: false,
                had_trailing_newline: true,
                rules: vec![".agentdocker/".to_owned()],
            });
        },
    )
    .unwrap();
    drop(repo_lock);

    let prefix_str = prefix.to_str().unwrap();

    // Preview succeeds, surfaces the repo leftovers, and warns about <home>/repos/ ledgers.
    let previewed = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--preview",
        ],
        &[],
    );
    assert_eq!(previewed.code, 0, "stderr: {}", previewed.stderr);
    assert!(
        previewed.stderr.contains("repos/") || previewed.stderr.contains("ledgers"),
        "preview stderr must warn about removed ledgers: {}",
        previewed.stderr
    );
    let report: Value = serde_json::from_str(&previewed.stdout).unwrap();
    let leftovers = report["maintenance"]["repo_leftovers"].as_array().unwrap();
    assert_eq!(leftovers.len(), 1);
    let plan_id = report["plan_id"].as_str().unwrap().to_owned();

    // Apply without --keep-repos is refused!
    let blocked = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--expect-plan",
            &plan_id,
        ],
        &[],
    );
    assert_ne!(
        blocked.code, 0,
        "repo leftovers must block apply without --keep-repos"
    );
    assert!(
        blocked.stderr.contains("repo clean") || blocked.stderr.contains("--keep-repos"),
        "stderr: {}",
        blocked.stderr
    );

    // Apply with --keep-repos succeeds, warns about removed ledgers, and removes the store/home.
    let kept = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--expect-plan",
            &plan_id,
            "--keep-repos",
        ],
        &[],
    );
    assert_eq!(kept.code, 0, "stderr: {}", kept.stderr);
    assert!(
        kept.stderr.contains("repos/") || kept.stderr.contains("ledgers"),
        "apply stderr must warn about removed ledgers: {}",
        kept.stderr
    );
}

#[test]
fn d2_e2_service_ownership_refuses_edited_and_accepts_other_version_and_funnel_dry_run() {
    let tmp = tempfile::tempdir().unwrap();
    let user_home = tmp.path().join("user-home");
    let state_home = tmp.path().join("state-home");
    let socket = state_home.join("agentd.sock");
    let tmpdir = tmp.path().join("tmp");
    for d in [&user_home, &state_home, &tmpdir] {
        fs::create_dir_all(d).unwrap();
    }

    let (
        daemon_path,
        connector_path,
        edited_daemon,
        edited_connector,
        valid_other_daemon,
        valid_other_connector,
    ) = if cfg!(target_os = "macos") {
        let agents = user_home.join("Library/LaunchAgents");
        fs::create_dir_all(&agents).unwrap();
        let d_path = agents.join("dev.agentdocker.agentd.plist");
        let c_path = agents.join("dev.agentdocker.connector.plist");
        let edited_d = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict><key>Label</key><string>dev.agentdocker.agentd</string><key>CustomUserEdit</key><true/></dict></plist>\n".to_owned();
        let edited_c = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict><key>Label</key><string>dev.agentdocker.connector</string><key>CustomUserEdit</key><true/></dict></plist>\n".to_owned();
        let valid_d = concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
                "<plist version=\"1.0\">\n",
                "<dict>\n",
                "    <key>Label</key>\n",
                "    <string>dev.agentdocker.agentd</string>\n",
                "    <key>ProgramArguments</key>\n",
                "    <array>\n",
                "        <string>/opt/other-version/agentd</string>\n",
                "        <string>--home</string>\n",
                "        <string>/tmp/other-home</string>\n",
                "        <string>--socket</string>\n",
                "        <string>/tmp/other-home/agentd.sock</string>\n",
                "    </array>\n",
                "    <key>RunAtLoad</key>\n",
                "    <true/>\n",
                "    <key>KeepAlive</key>\n",
                "    <dict>\n",
                "        <key>SuccessfulExit</key>\n",
                "        <false/>\n",
                "    </dict>\n",
                "    <key>ProcessType</key>\n",
                "    <string>Background</string>\n",
                "    <key>StandardOutPath</key>\n",
                "    <string>/tmp/other-home/agentd.log</string>\n",
                "    <key>StandardErrorPath</key>\n",
                "    <string>/tmp/other-home/agentd.log</string>\n",
                "    <key>EnvironmentVariables</key>\n",
                "    <dict>\n",
                "        <key>RUST_LOG</key>\n",
                "        <string>info</string>\n",
                "    </dict>\n",
                "</dict>\n",
                "</plist>\n"
            )
            .to_owned();
        let valid_c = concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
                "<plist version=\"1.0\">\n",
                "<dict>\n",
                "    <key>Label</key>\n",
                "    <string>dev.agentdocker.connector</string>\n",
                "    <key>ProgramArguments</key>\n",
                "    <array>\n",
                "        <string>/opt/other-version/agentdocker</string>\n",
                "        <string>connector</string>\n",
                "        <string>serve</string>\n",
                "        <string>--tunnel</string>\n",
                "        <string>tailscale</string>\n",
                "    </array>\n",
                "    <key>RunAtLoad</key>\n",
                "    <true/>\n",
                "    <key>KeepAlive</key>\n",
                "    <dict>\n",
                "        <key>SuccessfulExit</key>\n",
                "        <false/>\n",
                "    </dict>\n",
                "    <key>ProcessType</key>\n",
                "    <string>Background</string>\n",
                "    <key>StandardOutPath</key>\n",
                "    <string>/tmp/other-home/connector/serve.log</string>\n",
                "    <key>StandardErrorPath</key>\n",
                "    <string>/tmp/other-home/connector/serve.log</string>\n",
                "    <key>EnvironmentVariables</key>\n",
                "    <dict>\n",
                "        <key>AGENTDOCKER_HOME</key>\n",
                "        <string>/tmp/other-home</string>\n",
                "        <key>PATH</key>\n",
                "        <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string>\n",
                "    </dict>\n",
                "</dict>\n",
                "</plist>\n"
            )
            .to_owned();
        (d_path, c_path, edited_d, edited_c, valid_d, valid_c)
    } else {
        let units = user_home.join(".config/systemd/user");
        fs::create_dir_all(&units).unwrap();
        let d_path = units.join("agentd.service");
        let c_path = units.join("agentdocker-connector.service");
        let edited_d =
            "[Unit]\nDescription=Hand edited\n[Service]\nExecStart=/usr/bin/true\n".to_owned();
        let edited_c =
            "[Unit]\nDescription=Hand edited\n[Service]\nExecStart=/usr/bin/true\n".to_owned();
        // Earlier-release pre-ExecStart=: daemon unit with another version's path/home/socket.
        let valid_d = concat!(
                "[Unit]\n",
                "Description=AgentDocker daemon\n",
                "Documentation=https://github.com/brandopakel/AgentDocker\n",
                "\n",
                "[Service]\n",
                "ExecStart=/opt/other-version/agentd --home /tmp/other-home --socket /tmp/other-home/agentd.sock\n",
                "Restart=on-failure\n",
                "RestartSec=2\n",
                "Environment=RUST_LOG=info\n",
                "\n",
                "[Install]\n",
                "WantedBy=default.target\n"
            )
            .to_owned();
        // Earlier-release pre-ExecStart=: connector unit with --allow-from @/path.
        let valid_c = concat!(
                "[Unit]\n",
                "Description=AgentDocker remote connector\n",
                "Documentation=https://github.com/brandopakel/AgentDocker\n",
                "\n",
                "[Service]\n",
                "ExecStart=/opt/other-version/agentdocker connector serve --tunnel tailscale --allow-from @/tmp/cidrs.txt\n",
                "Restart=on-failure\n",
                "RestartSec=2\n",
                "Environment=AGENTDOCKER_HOME=/tmp/other-home\n",
                "Environment=PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin\n",
                "\n",
                "[Install]\n",
                "WantedBy=default.target\n"
            )
            .to_owned();
        (d_path, c_path, edited_d, edited_c, valid_d, valid_c)
    };

    // Put an `agentd` link on PATH so `daemon install --dry-run` resolves it cleanly.
    let fake_bin = tmp.path().join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    symlink(env!("CARGO_BIN_EXE_agentdocker"), fake_bin.join("agentd")).unwrap();
    let path_env = format!("{}:/usr/bin:/bin", fake_bin.display());
    let extra = [("PATH", path_env.as_str())];

    // 1. Hand-edited service files must be refused by install --dry-run and uninstall --dry-run.
    fs::write(&daemon_path, &edited_daemon).unwrap();
    fs::write(&connector_path, &edited_connector).unwrap();

    for args in [
        &["daemon", "install", "--dry-run"][..],
        &["daemon", "uninstall", "--dry-run"][..],
        &["connector", "uninstall", "--dry-run"][..],
    ] {
        let out = run_cli(&user_home, &state_home, &socket, &tmpdir, args, &extra);
        assert_ne!(
            out.code, 0,
            "edited service must be refused for {args:?}: {}",
            out.stdout
        );
        assert!(
            out.stderr.contains("not written by AgentDocker") || out.stderr.contains("edited"),
            "args={args:?} stderr={}",
            out.stderr
        );
    }

    // 2. Valid earlier-release / other-version templates are accepted by dry-run!
    fs::write(&daemon_path, &valid_other_daemon).unwrap();
    fs::write(&connector_path, &valid_other_connector).unwrap();

    // Also plant a stale Funnel record in state_home so connector uninstall --dry-run previews it.
    agentdocker_host::connector::write_funnel(
        &state_home,
        &agentdocker_host::connector::FunnelRecord {
            pid: 999_999_001,
            https_port: 443,
            target: "127.0.0.1:41234".into(),
            process_started_at: None,
        },
    )
    .unwrap();

    for args in [
        &["daemon", "install", "--dry-run"][..],
        &["daemon", "uninstall", "--dry-run"][..],
    ] {
        let out = run_cli(&user_home, &state_home, &socket, &tmpdir, args, &extra);
        assert_eq!(out.code, 0, "args={args:?} stderr={}", out.stderr);
    }

    let c_out = run_cli(
        &user_home,
        &state_home,
        &socket,
        &tmpdir,
        &["connector", "uninstall", "--dry-run"],
        &extra,
    );
    assert_eq!(c_out.code, 0, "stderr: {}", c_out.stderr);
    assert!(
        c_out.stdout.contains("Tailscale Funnel"),
        "connector uninstall --dry-run should preview Funnel check: {}",
        c_out.stdout
    );
    assert!(
        agentdocker_host::connector::read_funnel(&state_home).is_some(),
        "--dry-run must not remove funnel.json"
    );
}

/// P2-1 drift guard: every production writer across all workspace crates that
/// joins a literal name directly onto an AgentDocker state home must appear in
/// `agentdocker_core::paths::{STATE_HOME_FILES, STATE_HOME_DIRS, LEGACY_HOME_WORKTREES_DIR}`,
/// and every name in `STATE_HOME_DIRS` must correspond to an actual writer in
/// the workspace (zero phantom entries).
#[test]
fn every_state_home_writer_is_listed_in_paths_constants() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let crates_root = manifest_dir.parent().expect("crates dir");

    const USER_HOME_ENTRIES: &[&str] = &[
        ".bashrc",
        ".cargo",
        ".claude",
        ".codex",
        ".config",
        ".docker",
        ".gemini",
        ".local",
        ".zshrc",
        "Applications",
        "AppData",
        "Library",
        "config.toml",
    ];

    fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().and_then(|n| n.to_str()) == Some("tests") {
                    continue;
                }
                collect_rs(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    let mut rs_files = Vec::new();
    for krate in ["core", "host", "agentd", "cli", "ui"] {
        collect_rs(&crates_root.join(krate).join("src"), &mut rs_files);
    }
    rs_files.sort();

    let mut all_prod_text = String::new();
    let mut violations = Vec::new();
    let receivers = [
        "dirs::home().join(\"",
        "state_home.join(\"",
        "daemon.home.join(\"",
        "self.home.join(\"",
        "home.join(\"",
    ];

    /// Remove `#[cfg(test)] mod ... { ... }` blocks by brace depth so
    /// production code appearing after an inline test module is still scanned.
    fn strip_cfg_test_modules(src: &str) -> String {
        let lines: Vec<&str> = src.lines().collect();
        let mut out = String::with_capacity(src.len());
        let mut i = 0;
        while i < lines.len() {
            let trimmed = lines[i].trim();
            let is_cfg_test = trimmed == "#[cfg(test)]" || trimmed.starts_with("#[cfg(all(test,");
            if is_cfg_test
                && i + 1 < lines.len()
                && lines[i + 1].trim_start().starts_with("mod ")
                && lines[i + 1].contains('{')
            {
                let mut depth: i32 = 0;
                i += 1;
                while i < lines.len() {
                    for b in lines[i].bytes() {
                        if b == b'{' {
                            depth += 1;
                        } else if b == b'}' {
                            depth -= 1;
                        }
                    }
                    i += 1;
                    if depth <= 0 {
                        break;
                    }
                }
                continue;
            }
            out.push_str(lines[i]);
            out.push('\n');
            i += 1;
        }
        out
    }

    for file in &rs_files {
        let rel = file.strip_prefix(crates_root).unwrap().to_string_lossy();
        if rel.ends_with("_tests.rs")
            || rel.ends_with("/tests.rs")
            || rel.ends_with("/testing.rs")
            || rel.ends_with("/sources.rs")
            || rel.contains("/windows")
            || rel.ends_with("windows.rs")
        {
            continue;
        }
        let raw = fs::read_to_string(file).unwrap();
        let prod = strip_cfg_test_modules(&raw);
        all_prod_text.push_str(&prod);
        all_prod_text.push('\n');

        let lines: Vec<&str> = prod.lines().collect();
        for (idx, line) in lines.iter().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") || (idx > 0 && lines[idx - 1].trim() == "#[cfg(test)]") {
                continue;
            }
            for rx in receivers {
                let mut rest = *line;
                while let Some(pos) = rest.find(rx) {
                    let prefix_ok = pos == 0
                        || rx != "home.join(\""
                        || (!rest.as_bytes()[pos - 1].is_ascii_alphanumeric()
                            && rest.as_bytes()[pos - 1] != b'_'
                            && rest.as_bytes()[pos - 1] != b'.');
                    let after = &rest[pos + rx.len()..];
                    if prefix_ok && let Some(end) = after.find('"') {
                        let literal = &after[..end];
                        let top = literal.split('/').next().unwrap_or(literal);
                        let listed = paths::STATE_HOME_FILES.contains(&top)
                            || paths::STATE_HOME_DIRS.contains(&top)
                            || top == paths::LEGACY_HOME_WORKTREES_DIR
                            || USER_HOME_ENTRIES.contains(&top);
                        if !listed {
                            violations.push(format!(
                                "{rel}:{}: unlisted state-home entry {top:?}",
                                idx + 1
                            ));
                        }
                    }
                    rest = after;
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "found state-home writers not listed in agentdocker_core::paths::STATE_HOME_{{FILES,DIRS}}:\n{}",
        violations.join("\n")
    );

    let dir_consts = [
        ("SETUP_DIR", paths::SETUP_DIR),
        ("REPOS_DIR", paths::REPOS_DIR),
        ("CONNECTOR_DIR", paths::CONNECTOR_DIR),
        ("HOOKS_DIR", paths::HOOKS_DIR),
        ("CHANNEL_INPUT_DIR", paths::CHANNEL_INPUT_DIR),
        ("CHANNEL_RECEIPTS_DIR", paths::CHANNEL_RECEIPTS_DIR),
        ("CODEX_INPUT_DIR", paths::CODEX_INPUT_DIR),
        ("CODEX_QUEUE_DIR", paths::CODEX_QUEUE_DIR),
        ("CODEX_NATIVE_DIR", paths::CODEX_NATIVE_DIR),
        ("LOGS_DIR", paths::LOGS_DIR),
        ("MOUNTS_DIR", paths::MOUNTS_DIR),
        ("SESSIONS_DIR", paths::SESSIONS_DIR),
        ("DRAFTS_DIR", paths::DRAFTS_DIR),
    ];
    for (const_name, dir_value) in dir_consts {
        assert!(
            paths::STATE_HOME_DIRS.contains(&dir_value),
            "constant {const_name} ({dir_value}) missing from STATE_HOME_DIRS"
        );
        let refs = all_prod_text.matches(const_name).count();
        assert!(
            refs >= 3,
            "state-home directory constant {const_name} ({dir_value}) appears unused by writers (refs={refs})"
        );
    }
}

#[test]
fn p3_unverified_home_with_existing_daemon_lock_is_fenced_and_lock_preserved() {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let user_home = base.join("user-home");
    let prefix = base.join("prefix");
    let foreign_home = base.join("unverified-home");
    let socket = foreign_home.join("agentd.sock");
    let tmpdir = base.join("tmp");
    for d in [&user_home, &prefix, &foreign_home, &tmpdir] {
        fs::create_dir_all(d).unwrap();
    }
    let install = populate_managed_install(&prefix);
    let prefix_str = prefix.to_str().unwrap();

    // Plant an existing agentd.lock file inside an UNVERIFIED home and hold it.
    let lock_path = paths::daemon_lock(&foreign_home, &socket);
    dirs::private_file(&lock_path, true, false).unwrap();
    let held = lock::try_exclusive(&lock_path).unwrap().unwrap();

    let prev = run_cli(
        &user_home,
        &foreign_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--preview",
        ],
        &[],
    );
    assert_eq!(prev.code, 0, "stderr: {}", prev.stderr);
    let plan_id = serde_json::from_str::<Value>(&prev.stdout).unwrap()["plan_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // While held: purge must refuse before touching the desktop store!
    let refused = run_cli(
        &user_home,
        &foreign_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--expect-plan",
            &plan_id,
        ],
        &[],
    );
    assert_ne!(
        refused.code, 0,
        "held lock in unverified home must block purge"
    );
    assert!(
        refused.stderr.contains("daemon instance lock"),
        "{}",
        refused.stderr
    );
    assert!(
        install.version_dir.exists(),
        "desktop store must remain intact"
    );

    // Once released: purge acquires the existing lock, removes store, reports daemon_lock_held=true,
    // and leaves the unverified home + its existing lock file untouched!
    drop(held);
    let applied = run_cli(
        &user_home,
        &foreign_home,
        &socket,
        &tmpdir,
        &[
            "desktop",
            "--prefix",
            prefix_str,
            "uninstall",
            "--purge",
            "--expect-plan",
            &plan_id,
        ],
        &[],
    );
    assert_eq!(applied.code, 0, "stderr: {}", applied.stderr);
    let report: Value = serde_json::from_str(&applied.stdout).unwrap();
    assert_eq!(report["daemon_lock_held"], true);
    assert!(!install.root.exists(), "desktop store should be removed");
    assert!(
        lock_path.exists(),
        "existing lock file in unverified home must not be unlinked"
    );
}
