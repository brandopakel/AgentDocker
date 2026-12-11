//! End-to-end binary checks for the hidden and gated `agentdocker team` command.
//!
//! Runs with daemon autostart explicitly allowed against a fresh scratch home
//! and socket to prove that no invocation of `agentdocker team` starts `agentd`
//! or creates state files.

use std::process::Command;

fn cli_cmd(
    user_home: &std::path::Path,
    state_home: &std::path::Path,
    socket: &std::path::Path,
    args: &[&str],
) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentdocker"));
    cmd.args(args)
        .env("HOME", user_home)
        .env("USERPROFILE", user_home)
        .env("AGENTDOCKER_HOME", state_home)
        .env("AGENTDOCKER_SOCKET", socket)
        .env("AGENTDOCKER_NO_NOTIFICATIONS", "1")
        // Autostart is deliberately allowed so any accidental daemon call is caught.
        .env_remove("AGENTDOCKER_NO_AUTOSTART")
        .env_remove("AGENTDOCKER_AGENT_ID");
    cmd.output().expect("run agentdocker")
}

#[test]
fn team_is_hidden_from_help_and_every_form_refuses_without_starting_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let user_home = tmp.path().join("user-home");
    let state_home = tmp.path().join("state-home");
    let socket = state_home.join("agentd.sock");
    std::fs::create_dir_all(&user_home).unwrap();

    // 1. `agentdocker --help` succeeds and omits `team`.
    let help = cli_cmd(&user_home, &state_home, &socket, &["--help"]);
    assert!(
        help.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&help.stderr)
    );
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(
        !help_stdout
            .lines()
            .any(|line| line.trim_start().starts_with("team ")),
        "`agentdocker --help` must not list `team`: {help_stdout}"
    );

    // 2. Every way of invoking `agentdocker team` refuses with the same message
    //    pointing to `Agentfile.toml` + `agentdocker up` and starts no daemon.
    for args in [
        &["team"][..],
        &["team", "--help"][..],
        &["team", "-h"][..],
        &["team", "help"][..],
        &["team", "accept", "k"][..],
        &["team", "add", "x"][..],
        &["team", "add", "--help"][..],
        &["team", "rm", "x"][..],
    ] {
        let out = cli_cmd(&user_home, &state_home, &socket, args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "`agentdocker {}` must fail; stdout={stdout} stderr={stderr}",
            args.join(" ")
        );
        assert!(
            stdout.is_empty(),
            "`agentdocker {}` wrote unexpected stdout: {stdout}",
            args.join(" ")
        );
        assert!(
            stderr.contains("Agentfile.toml") && stderr.contains("agentdocker up"),
            "`agentdocker {}` stderr must point to Agentfile.toml + agentdocker up: {stderr}",
            args.join(" ")
        );
        assert!(
            !stderr.contains("not started") && !stderr.contains("Usage:"),
            "`agentdocker {}` leaked unfinished team/clap output: {stderr}",
            args.join(" ")
        );
        assert!(
            !socket.exists(),
            "`agentdocker {}` must not create or start a daemon socket",
            args.join(" ")
        );
        assert!(
            !state_home.join("state.db").exists(),
            "`agentdocker {}` must not create state.db",
            args.join(" ")
        );
    }

    // 3. `agentdocker help team` also exposes no unfinished accept/add/rm surface.
    let help_team = cli_cmd(&user_home, &state_home, &socket, &["help", "team"]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&help_team.stdout),
        String::from_utf8_lossy(&help_team.stderr)
    );
    assert!(
        combined.contains("Agentfile.toml") && !combined.contains("accept"),
        "`agentdocker help team` must not expose unfinished subcommands: {combined}"
    );
    assert!(!socket.exists());
    assert!(!state_home.join("state.db").exists());
}
