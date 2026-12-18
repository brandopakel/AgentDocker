//! The ordinary CLI must leave the same reviewable, undoable receipt as the app.
//! Every subprocess uses private provider/state homes and cannot start a daemon.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agentdocker"));
    command
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("CODEX_HOME", root.join("codex"))
        .env("CLAUDE_CONFIG_DIR", root.join("claude"))
        .env("AGENTDOCKER_HOME", root.join("state"))
        .env("AGENTDOCKER_NO_AUTOSTART", "1")
        .env("AGENTDOCKER_NO_NOTIFICATIONS", "1")
        .env("SHELL", "/bin/zsh")
        .env("PATH", root.join("empty-bin"));
    command
}

fn cli(root: &Path, args: &[&str]) -> Output {
    command(root).args(args).output().unwrap()
}

fn success(output: Output) -> Output {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn value(root: &Path, args: &[&str]) -> Value {
    serde_json::from_slice(&success(cli(root, args)).stdout).unwrap()
}

#[test]
fn plain_setup_is_reviewable_idempotent_and_undo_preserves_user_edits() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("codex")).unwrap();
    let config = root.join("codex/config.toml");
    let before = "# Keep this comment\nmodel = 'example'\n[mcp_servers.other]\ncommand = 'private-test-secret'\n";
    fs::write(&config, before).unwrap();

    let first = success(cli(root, &["setup", "codex"]));
    let id = String::from_utf8(first.stdout).unwrap().trim().to_owned();
    uuid::Uuid::parse_str(&id).unwrap();
    let stderr = String::from_utf8(first.stderr).unwrap();
    assert!(stderr.contains(&format!("setup --undo {id}")));
    assert!(!stderr.contains("private-test-secret"));
    let shown = value(root, &["setup", "--show", &id, "--json"]);
    assert_eq!(shown["phase"], "applied");
    assert!(!shown.to_string().contains("private-test-secret"));
    let receipt = root.join("state/setup").join(format!("{id}.json"));
    assert_eq!(
        fs::metadata(receipt).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(root.join("state/setup"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let after = fs::read_to_string(&config).unwrap();
    assert!(after.contains("mcp_servers.agentdocker"));
    assert!(after.contains("private-test-secret"));
    let hooks = root.join("codex/hooks.json");
    let skill = root.join("codex/skills/agentdocker/SKILL.md");
    let installed_hooks = fs::read(&hooks).unwrap();
    let installed_skill = fs::read(&skill).unwrap();

    // A repeated install owns no earlier writes and must not remove them.
    let repeat = value(root, &["setup", "codex", "--json"]);
    assert_eq!(repeat["phase"], "applied");
    assert!(repeat["changes"].as_array().unwrap().is_empty());
    value(
        root,
        &["setup", "--undo", repeat["id"].as_str().unwrap(), "--json"],
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), after);
    assert_eq!(fs::read(&hooks).unwrap(), installed_hooks);
    assert_eq!(fs::read(&skill).unwrap(), installed_skill);

    let edited = format!("{after}\n# The person's later edit\n");
    fs::write(&config, &edited).unwrap();
    let refused = cli(root, &["setup", "--undo", &id]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("retained for review"));
    assert_eq!(fs::read_to_string(&config).unwrap(), edited);
    assert_eq!(fs::read(&hooks).unwrap(), installed_hooks);
    assert_eq!(fs::read(&skill).unwrap(), installed_skill);
    assert_eq!(
        value(root, &["setup", "--show", &id, "--json"])["phase"],
        "applied"
    );

    // Exact undo after restoring the expected state; unrelated settings survive.
    fs::write(&config, after).unwrap();
    assert_eq!(
        value(root, &["setup", "--undo", &id, "--json"])["phase"],
        "undone"
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), before);
    assert!(!hooks.exists());
    assert!(!skill.exists());
}

#[test]
fn invalid_plain_setup_does_not_partially_install_hooks_or_skills() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("codex")).unwrap();
    let config = root.join("codex/config.toml");
    fs::write(&config, "[unfinished").unwrap();
    let output = cli(root, &["setup", "codex", "--json"]);
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(config).unwrap(), "[unfinished");
    assert!(!root.join("codex/hooks.json").exists());
    assert!(!root.join("codex/skills/agentdocker/SKILL.md").exists());
    let listed = value(root, &["setup", "--list", "--json"]);
    let plans = listed["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 1, "{listed}");
    assert_eq!(plans[0]["phase"], "refused");
    assert_eq!(plans[0]["refusal_kind"], "other");
    assert!(plans[0]["changes"].as_array().unwrap().is_empty());
    assert_eq!(
        plans[0]["next_command"],
        "agentdocker setup codex --preview"
    );
    assert!(
        plans[0]["reason"]
            .as_str()
            .unwrap()
            .contains("is not valid TOML")
    );
}

#[test]
fn plain_claude_setup_refuses_unverified_mcp_before_changing_hooks() {
    for contents in [
        "{invalid",
        r#"{"mcpServers":{"agentdocker":{"command":"somebody-elses-server"}}}"#,
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("claude")).unwrap();
        let config = root.join("claude/.claude.json");
        fs::write(&config, contents).unwrap();
        let output = cli(root, &["setup", "claude-code", "--json"]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("MCP configuration needs review"));
        assert_eq!(fs::read_to_string(&config).unwrap(), contents);
        assert!(!root.join("claude/settings.json").exists());
        assert!(!root.join("claude/skills/agentdocker/SKILL.md").exists());
    }
}

#[test]
fn shell_setup_and_explicit_preview_still_wait_for_apply() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let shell = value(root, &["setup", "--shell", "--json"]);
    assert_eq!(shell["phase"], "prepared");
    assert!(!root.join(".zshrc").exists());
    let provider = value(root, &["setup", "codex", "--preview", "--json"]);
    assert_eq!(provider["phase"], "prepared");
    assert!(!root.join("codex/config.toml").exists());
    assert!(!root.join("codex/hooks.json").exists());
    assert!(!root.join("codex/skills/agentdocker/SKILL.md").exists());
    assert!(
        !cli(root, &["setup", "codex", "--dry-run", "--json"])
            .status
            .success()
    );
}

/// Rewrite the phase word of a saved receipt, as an interruption or a hand
/// edit leaves it. Returns the receipt as it now stands.
fn set_phase(root: &Path, id: &str, from: &str, to: &str) -> String {
    let receipt = root.join("state/setup").join(format!("{id}.json"));
    let saved = fs::read_to_string(&receipt).unwrap();
    let from = format!(r#""phase": "{from}""#);
    assert_eq!(saved.matches(&from).count(), 1);
    let edited = saved.replace(&from, &format!(r#""phase": "{to}""#));
    fs::write(&receipt, &edited).unwrap();
    edited
}

fn applied_codex_setup(root: &Path) -> String {
    fs::create_dir(root.join("codex")).unwrap();
    fs::write(root.join("codex/config.toml"), "model = 'example'\n").unwrap();
    let id = String::from_utf8(success(cli(root, &["setup", "codex"])).stdout).unwrap();
    id.trim().to_owned()
}

/// A plan whose undo stopped part-way is half undone, not undone: apply
/// says so and names the command that finishes it, and that command does.
#[test]
fn a_half_undone_plan_refuses_apply_and_names_the_undo_that_finishes_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let id = applied_codex_setup(root);
    let config = root.join("codex/config.toml");
    let after = fs::read_to_string(&config).unwrap();
    set_phase(root, &id, "applied", "undoing");

    let refused = cli(root, &["setup", "--apply", &id]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains(&format!(
            "this plan's undo was interrupted and is not finished; finish it with \
             `agentdocker setup --undo {id}`, then create a fresh preview to apply again"
        )),
        "{stderr}"
    );
    assert!(!stderr.contains("was undone"), "{stderr}");
    assert_eq!(fs::read_to_string(&config).unwrap(), after);
    assert_eq!(
        value(root, &["setup", "--show", &id, "--json"])["phase"],
        "undoing"
    );

    assert_eq!(
        value(root, &["setup", "--undo", &id, "--json"])["phase"],
        "undone"
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), "model = 'example'\n");
    let refused = cli(root, &["setup", "--apply", &id]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("this plan was undone; create a fresh preview to apply again")
    );
}

/// A receipt whose phase this version does not know is unreadable: show,
/// apply and undo refuse it by that word, the list counts it, and neither
/// the receipt nor the configuration it describes is touched.
#[test]
fn a_receipt_with_an_unknown_phase_is_refused_as_unreadable_and_counted() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let id = applied_codex_setup(root);
    let config = root.join("codex/config.toml");
    let after = fs::read_to_string(&config).unwrap();
    let edited = set_phase(root, &id, "applied", "paused");

    for command in ["--show", "--apply", "--undo"] {
        let refused = cli(root, &["setup", command, &id, "--json"]);
        assert!(!refused.status.success(), "{command}");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("unreadable setup receipt: unknown phase `paused`"),
            "{command}: {stderr}"
        );
        assert!(!stderr.contains("was undone"), "{command}: {stderr}");
    }
    let listed = value(root, &["setup", "--list", "--json"]);
    assert!(listed["plans"].as_array().unwrap().is_empty());
    assert_eq!(listed["skipped_receipts"], 1);
    let receipt = root.join("state/setup").join(format!("{id}.json"));
    assert_eq!(fs::read_to_string(receipt).unwrap(), edited);
    assert_eq!(fs::read_to_string(&config).unwrap(), after);
}

#[test]
fn refused_plain_setup_is_listed_reported_by_offline_health_and_cleared_on_apply() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // Unknown runtime leaves no receipt and does not create `<home>/setup`.
    let bad = cli(root, &["setup", "not-a-runtime"]);
    assert!(!bad.status.success());
    assert!(!root.join("state/setup").exists());

    // Plain `agentdocker setup` stops on unverified Claude Code MCP and leaves a `refused` receipt.
    let bin = root.join("empty-bin");
    fs::create_dir_all(&bin).unwrap();
    let claude_cli = bin.join("claude");
    fs::write(&claude_cli, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&claude_cli, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(root.join("claude")).unwrap();
    fs::write(
        root.join("claude/.claude.json"),
        r#"{"mcpServers":{"agentdocker":{"command":"/bin/other","args":[]}}}"#,
    )
    .unwrap();

    let stopped = cli(root, &["setup"]);
    assert!(!stopped.status.success());
    let stderr = String::from_utf8_lossy(&stopped.stderr);
    assert!(
        stderr.contains("MCP configuration needs review"),
        "{stderr}"
    );
    assert!(
        stderr.contains("refusal recorded as setup receipt"),
        "{stderr}"
    );

    // `setup --list` and `setup --show` surface the refusal with reason and next command.
    let listed = value(root, &["setup", "--list", "--json"]);
    let plans = listed["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 1, "{listed}");
    let id = plans[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(plans[0]["phase"], "refused");
    assert_eq!(plans[0]["refusal_kind"], "claude_mcp_needs_review");
    assert_eq!(
        plans[0]["next_command"],
        "agentdocker setup claude-code --health"
    );
    let receipt = root.join("state/setup").join(format!("{id}.json"));
    assert_eq!(
        fs::metadata(&receipt).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let shown = value(root, &["setup", "--show", &id, "--json"]);
    assert_eq!(shown["phase"], "refused");
    assert_eq!(
        shown["next_command"],
        "agentdocker setup claude-code --health"
    );

    // `--apply` refuses naming reason + next command; `--undo` stays `refused`.
    let apply_refused = cli(root, &["setup", "--apply", &id]);
    assert!(!apply_refused.status.success());
    let apply_err = String::from_utf8_lossy(&apply_refused.stderr);
    assert!(apply_err.contains("needs review"), "{apply_err}");
    assert!(
        apply_err.contains("agentdocker setup claude-code --health"),
        "{apply_err}"
    );
    let undo_stay = value(root, &["setup", "--undo", &id, "--json"]);
    assert_eq!(undo_stay["phase"], "refused");

    // `setup --health` works with daemon down and distinguishes `never written`.
    let health = value(root, &["setup", "claude-code", "--health", "--json"]);
    assert_eq!(health["daemon_reachable"], false);
    let claude = &health["runtimes"][0];
    assert_eq!(claude["unfinished_setup"]["id"], id);
    assert_eq!(claude["unfinished_setup"]["write_state"], "never_written");
    let setup_check = claude["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["channel"] == "setup")
        .expect("setup check in health output");
    assert_eq!(setup_check["status"], "incomplete");
    let detail = setup_check["detail"].as_str().unwrap();
    assert!(detail.contains("never written"), "{detail}");
    assert!(
        detail.contains("agentdocker setup claude-code --health"),
        "{detail}"
    );

    // Resolving the issue and applying plain setup removes the refusal receipt and clears health.
    fs::remove_file(root.join("claude/.claude.json")).unwrap();
    fs::write(
        root.join("claude/.claude.json"),
        format!(
            r#"{{"mcpServers":{{"agentdocker":{{"type":"stdio","command":"{}","args":["mcp","--runtime","claude-code","--claude-channel"]}}}}}}"#,
            env!("CARGO_BIN_EXE_agentdocker")
        ),
    )
    .unwrap();
    let applied = value(root, &["setup", "--json"]);
    assert_eq!(applied["phase"], "applied");
    let listed_after = value(root, &["setup", "--list", "--json"]);
    assert!(
        listed_after["plans"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["phase"] != "refused"),
        "{listed_after}"
    );
    let health_after = value(root, &["setup", "claude-code", "--health", "--json"]);
    assert!(
        health_after["runtimes"][0]
            .get("unfinished_setup")
            .is_none()
    );
}

#[test]
fn no_receipt_left_when_setup_folder_uncreatable_or_lock_held() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // 1. Uncreatable setup folder (`AGENTDOCKER_HOME` points at a regular file):
    // real `agentdocker setup` exits non-zero and writes no receipt anywhere.
    let blocked_home = root.join("blocked-home");
    fs::write(&blocked_home, "not a directory").unwrap();
    let blocked_out = Command::new(env!("CARGO_BIN_EXE_agentdocker"))
        .args(["setup", "codex"])
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("CODEX_HOME", root.join("codex"))
        .env("AGENTDOCKER_HOME", &blocked_home)
        .env("AGENTDOCKER_NO_AUTOSTART", "1")
        .env("AGENTDOCKER_NO_NOTIFICATIONS", "1")
        .env("PATH", root.join("empty-bin"))
        .output()
        .unwrap();
    assert!(!blocked_out.status.success());
    assert!(blocked_home.is_file());

    // 2. Another setup holding `setup.lock`: real `agentdocker setup` refuses
    // with the busy-lock message and leaves zero receipts in `<home>/setup/`.
    let setup_dir = root.join("state/setup");
    agentdocker_host::dirs::secure_state_dir(&root.join("state")).unwrap();
    agentdocker_host::dirs::secure_state_dir(&setup_dir).unwrap();
    let lock_path = setup_dir.join("setup.lock");
    agentdocker_host::dirs::private_file(&lock_path, true, false).unwrap();
    let held = agentdocker_host::lock::try_exclusive(&lock_path)
        .unwrap()
        .expect("acquire setup.lock before invoking CLI");

    // Plant malformed codex config so if lock acquisition were bypassed it would write a refusal receipt.
    fs::create_dir(root.join("codex")).unwrap();
    fs::write(root.join("codex/config.toml"), "[broken").unwrap();

    let locked_out = cli(root, &["setup", "codex"]);
    assert!(!locked_out.status.success());
    let stderr = String::from_utf8_lossy(&locked_out.stderr);
    assert!(
        stderr.contains("another setup operation is in progress"),
        "{stderr}"
    );
    drop(held);

    let listed = value(root, &["setup", "--list", "--json"]);
    assert!(
        listed["plans"].as_array().unwrap().is_empty(),
        "held setup.lock must leave zero receipts: {listed}"
    );
}

fn hold_config_lock(target: &Path) -> agentdocker_host::lock::Lock {
    use sha2::{Digest, Sha256};

    let canonical = agentdocker_host::project::try_canonical(target).unwrap();
    // SAFETY: geteuid has no preconditions.
    let lock_dir = std::path::PathBuf::from(format!("/tmp/agentdocker-config-locks-{}", unsafe {
        libc::geteuid()
    }));
    agentdocker_host::dirs::ensure_private_dir(&lock_dir).unwrap();
    let key = format!(
        "{:x}",
        Sha256::digest(canonical.as_os_str().as_encoded_bytes())
    );
    let lock_path = lock_dir.join(format!("{key}.lock"));
    agentdocker_host::dirs::private_file(&lock_path, true, false).unwrap();
    agentdocker_host::lock::try_exclusive_existing(&lock_path)
        .unwrap()
        .expect("acquire target configuration lock")
}

#[test]
fn blocked_apply_and_undo_under_config_lock_contention_leave_receipt_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("codex")).unwrap();
    let config = root.join("codex/config.toml");
    let before = "model = 'example'\n";
    fs::write(&config, before).unwrap();

    // Prepare a preview plan, then contend on its target configuration lock.
    let prepared = value(root, &["setup", "codex", "--preview", "--json"]);
    assert_eq!(prepared["phase"], "prepared");
    let id = prepared["id"].as_str().unwrap().to_owned();
    let receipt = root.join("state/setup").join(format!("{id}.json"));
    let prepared_bytes = fs::read(&receipt).unwrap();

    let held = hold_config_lock(&config);
    let blocked_apply = cli(root, &["setup", "--apply", &id, "--json"]);
    assert!(!blocked_apply.status.success());
    let stderr = String::from_utf8_lossy(&blocked_apply.stderr);
    assert!(
        stderr.contains("another AgentDocker setup operation"),
        "{stderr}"
    );
    assert_eq!(
        fs::read(&receipt).unwrap(),
        prepared_bytes,
        "contended setup --apply must leave the saved prepared receipt byte-for-byte unchanged"
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), before);
    assert!(!root.join("codex/hooks.json").exists());
    drop(held);

    // Once contention clears, the unchanged prepared plan applies cleanly.
    let applied = value(root, &["setup", "--apply", &id, "--json"]);
    assert_eq!(applied["phase"], "applied");
    let applied_bytes = fs::read(&receipt).unwrap();
    let after = fs::read_to_string(&config).unwrap();

    // Contention during `--undo` likewise leaves the applied receipt and config untouched.
    let held = hold_config_lock(&config);
    let blocked_undo = cli(root, &["setup", "--undo", &id, "--json"]);
    assert!(!blocked_undo.status.success());
    let stderr = String::from_utf8_lossy(&blocked_undo.stderr);
    assert!(
        stderr.contains("another AgentDocker setup operation"),
        "{stderr}"
    );
    assert_eq!(
        fs::read(&receipt).unwrap(),
        applied_bytes,
        "contended setup --undo must leave the saved applied receipt byte-for-byte unchanged"
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), after);
    drop(held);

    let undone = value(root, &["setup", "--undo", &id, "--json"]);
    assert_eq!(undone["phase"], "undone");
    assert_eq!(fs::read_to_string(&config).unwrap(), before);
}

#[test]
fn shell_last_line_distinguishes_preview_apply_no_change_and_refusal() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let rc = root.join(".zshrc");
    let before = "# private-example\n";
    fs::write(&rc, before).unwrap();
    let preview = success(cli(root, &["setup", "--shell"]));
    let stdout = String::from_utf8(preview.stdout).unwrap();
    let id = stdout.trim();
    uuid::Uuid::parse_str(id).unwrap();
    assert_eq!(stdout, format!("{id}\n"));
    let report = String::from_utf8(preview.stderr).unwrap();
    assert_eq!(
        report.lines().last().unwrap(),
        format!("Nothing changed. To install the wrappers, run `agentdocker setup --apply {id}`.")
    );
    assert_eq!(fs::read_to_string(&rc).unwrap(), before);
    let health = || value(root, &["setup", "--health", "--json"])["shell_status"].clone();
    assert_eq!(
        health()["message"],
        format!("Nothing is installed yet. Run `agentdocker setup --apply {id}`.")
    );
    let installed = format!(
        "The wrappers are in {}. New terminals that read this file load them.",
        rc.display()
    );
    for args in [&["setup", "--apply", id][..], &["setup", "--shell"]] {
        let output = success(cli(root, args));
        assert_eq!(
            String::from_utf8(output.stderr)
                .unwrap()
                .lines()
                .last()
                .unwrap(),
            installed
        );
    }
    assert_eq!(health()["message"], installed);
    // Even a matching PID cannot turn this test process into a shell.
    let output = success(
        command(root)
            .args(["setup", "--health", "--json"])
            .env(
                "AGENTDOCKER_SHELL_WRAPPERS",
                format!("v1:zsh:{}", std::process::id()),
            )
            .output()
            .unwrap(),
    );
    let non_shell: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(non_shell["shell_status"]["message"], installed);
    let undo = success(cli(root, &["setup", "--undo", id]));
    assert!(!String::from_utf8_lossy(&undo.stderr).contains(&installed));
    assert_eq!(fs::read_to_string(&rc).unwrap(), before);
    let plan = value(root, &["setup", "--shell", "--json"]);
    assert_eq!(plan["phase"], "prepared");
    assert!(plan.get("shell_status").is_none());
    fs::write(&rc, "# edited after preview\n").unwrap();
    let stale = health();
    assert_eq!(
        stale["message"],
        "The saved shell plan no longer matches. Run `agentdocker setup --shell` again."
    );
    assert!(!stale.to_string().contains("private-example"));
    let refused = cli(root, &["setup", "--apply", plan["id"].as_str().unwrap()]);
    assert!(!refused.status.success());
    assert!(!String::from_utf8_lossy(&refused.stderr).contains(&installed));
    assert_eq!(fs::read_to_string(&rc).unwrap(), "# edited after preview\n");
}

#[test]
fn both_older_blocks_offer_an_upgrade_and_undo_restores_the_original() {
    use agentdocker_host::runtimes::shell;
    let previous = shell::block("zsh").replace("export AGENTDOCKER_SHELL_WRAPPERS=v1:zsh:$$\n", "");
    for (old, all_three) in [
        (previous, true),
        (shell::legacy_blocks("zsh")[0].clone(), false),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let rc = root.join(".zshrc");
        let original = format!("# before\n{old}# after\n");
        fs::write(&rc, &original).unwrap();
        let report = &value(root, &["setup", "--health", "--json"])["shell_status"];
        assert_eq!(report["installed"], all_three);
        assert_eq!(
            report["message"],
            format!(
                "The AgentDocker block in {} is an older version. Run `agentdocker setup --shell` to preview an update.",
                rc.display()
            )
        );
        let plan = value(root, &["setup", "--shell", "--json"]);
        assert_eq!(plan["phase"], "prepared");
        assert_eq!(fs::read_to_string(&rc).unwrap(), original);
        let id = plan["id"].as_str().unwrap();
        success(cli(root, &["setup", "--apply", id]));
        assert_eq!(
            fs::read_to_string(&rc).unwrap(),
            format!("# before\n{}# after\n", shell::block("zsh"))
        );
        success(cli(root, &["setup", "--undo", id]));
        assert_eq!(fs::read_to_string(&rc).unwrap(), original);
    }
}

#[test]
fn shell_diagnostics_only_offer_the_latest_preview_for_the_selected_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let rc = root.join(".zshrc");
    let older = value(root, &["setup", "--shell", "--json"]);
    let receipt = root
        .join("state/setup")
        .join(format!("{}.json", older["id"].as_str().unwrap()));
    // Give the first receipt a distinct earlier time even on a coarse filesystem.
    fs::File::options()
        .write(true)
        .open(&receipt)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1))
        .unwrap();
    let preview = |dot: &Path| {
        let output = success(
            command(root)
                .env("ZDOTDIR", dot)
                .args(["setup", "--shell", "--json"])
                .output()
                .unwrap(),
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let newest = preview(Path::new("relative"));
    assert_eq!(newest["changes"][0]["path"], serde_json::json!(rc));
    let dot = root.join("another directory");
    let other = preview(&dot);
    assert_eq!(
        other["changes"][0]["path"],
        serde_json::json!(dot.join(".zshrc"))
    );
    let health = value(root, &["setup", "--health", "--json"]);
    assert_eq!(
        health["shell_status"]["message"],
        format!(
            "Nothing is installed yet. Run `agentdocker setup --apply {}`.",
            newest["id"].as_str().unwrap()
        )
    );
    let id = other["id"].as_str().unwrap();
    let applied = success(cli(root, &["setup", "--apply", id]));
    assert_eq!(
        String::from_utf8(applied.stderr)
            .unwrap()
            .lines()
            .last()
            .unwrap(),
        format!(
            "The wrappers are in {}. New terminals that read this file load them.",
            dot.join(".zshrc").display()
        )
    );
    assert!(dot.join(".zshrc").exists());
    assert!(!rc.exists());
    success(cli(root, &["setup", "--undo", id]));
    assert!(!dot.join(".zshrc").exists());
    let unknown = success(
        command(root)
            .env("SHELL", "/bin/tcsh")
            .args(["setup", "--shell"])
            .output()
            .unwrap(),
    );
    let stderr = String::from_utf8(unknown.stderr).unwrap();
    assert!(
        stderr
            .lines()
            .last()
            .unwrap()
            .contains("not one `setup --shell` knows")
    );
    assert!(!stderr.contains("--apply"));
}
