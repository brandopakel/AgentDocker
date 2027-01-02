//! Exercise the real CLI's reconnect request without starting a provider or
//! borrowing any account/profile. The private daemon records the exact launch.
#![cfg(unix)]

#[path = "support/person.rs"]
mod person;

use agentdocker_core::{AgentRecord, AgentSpec, AgentStatus};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

fn record(root: &Path) -> AgentRecord {
    let mut spec = AgentSpec {
        name: "restricted-claude".into(),
        runtime: "claude-code".into(),
        command: [
            "recorded-claude",
            "--strict-mcp-config",
            "--permission-mode",
            "dontAsk",
            "--tools",
            "",
            "--allowed-tools=Read",
            "--session-id",
            "old-selector",
            "--",
            "original private prompt",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        env: std::collections::BTreeMap::from([(
            "CLAUDE_CONFIG_DIR".into(),
            root.join("profile").to_string_lossy().into_owned(),
        )]),
        workdir: Some(root.into()),
        tty: true,
        ..Default::default()
    };
    spec.labels
        .insert("session_id".into(), "bound-conversation".into());
    agentdocker_host::provider_input::enable_claude_channel(
        &mut spec,
        Path::new(env!("CARGO_BIN_EXE_agentdocker")),
    )
    .unwrap();
    let mut record = AgentRecord::new(spec, true, chrono::Utc::now());
    record.status = AgentStatus::Exited { code: Some(0) };
    record
}

/// Bound both accept and reads, join the worker, and retain complete requests.
fn serve(socket: &Path, record: AgentRecord, count: usize) -> std::thread::JoinHandle<Vec<Value>> {
    serve_many(socket, vec![record], count)
}

fn serve_many(
    socket: &Path,
    records: Vec<AgentRecord>,
    count: usize,
) -> std::thread::JoinHandle<Vec<Value>> {
    let listener = UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let mut requests = Vec::new();
        for _ in 0..count {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "reconnect did not contact its private daemon"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut input = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut input)
                .unwrap();
            let req: Value = serde_json::from_str(&input).unwrap();
            let reply = match req["op"].as_str() {
                Some("list") => json!({"type": "agents", "agents": records, "unadopted": []}),
                Some("resume_session") | Some("inspect") => {
                    let target = req["agent"].as_str().unwrap_or_default();
                    let found = records
                        .iter()
                        .find(|r| r.id.as_str() == target || r.spec.name == target)
                        .unwrap_or(&records[0]);
                    json!({"type": "agent", "agent": found})
                }
                _ => json!({"type": "agent", "agent": records[0]}),
            };
            requests.push(req);
            writeln!(stream, "{reply}").unwrap();
        }
        requests
    })
}

fn cli(root: &Path, socket: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_agentdocker"))
        .args(args)
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("AGENTDOCKER_HOME", root.join("state"))
        .env("AGENTDOCKER_SOCKET", socket)
        .env("AGENTDOCKER_NO_AUTOSTART", "1")
        .output()
        .unwrap()
}

#[test]
fn reconnect_cli_preserves_recorded_options_and_environment_with_explicit_executable_override() {
    for override_program in [false, true] {
        let root = tempfile::Builder::new()
            .prefix("ad-reconnect-")
            .tempdir_in("/tmp")
            .unwrap();
        let socket = root.path().join("d.sock");
        let record = record(root.path());
        let worker = serve(&socket, record.clone(), 2);
        let id = record.id.to_string();
        let mut arguments = vec!["reconnect", id.as_str()];
        if override_program {
            arguments.extend(["--claude", "chosen-claude"]);
        }
        let output = cli(root.path(), &socket, &arguments);
        let requests = worker.join().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), id);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!(
                "Bringing back restricted-claude ({},",
                record.id.short()
            )),
            "reconnect must name the resolved session on stderr: {stderr}"
        );
        assert!(
            stderr.contains(&agentdocker_core::readiness::claude_prompt_notice(
                "agentdocker attach restricted-claude"
            )),
            "channel reconnect must print the single shared attach notice on stderr: {stderr}"
        );
        assert_eq!(requests[0]["op"], "list");
        assert_eq!(requests[1]["op"], "resume_session");
        assert_eq!(requests[1]["agent"], id);
        let launch = &requests[1]["spec"];
        assert_eq!(
            launch["env"],
            serde_json::to_value(&record.spec.env).unwrap()
        );
        assert_eq!(
            launch["command"][0],
            if override_program {
                "chosen-claude"
            } else {
                "recorded-claude"
            }
        );
        assert_eq!(
            &launch["command"].as_array().unwrap()[5..],
            json!([
                "--strict-mcp-config",
                "--permission-mode",
                "dontAsk",
                "--tools",
                "",
                "--allowed-tools=Read",
                "--resume",
                "bound-conversation"
            ])
            .as_array()
            .unwrap()
        );
        assert!(!launch.to_string().contains("original private prompt"));
        assert!(!launch.to_string().contains("old-selector"));
        assert_eq!(
            launch["workdir"],
            serde_json::to_value(root.path()).unwrap()
        );
    }
}

#[test]
fn inline_tool_selection_never_replays_the_original_prompt_through_the_cli() {
    let root = tempfile::Builder::new()
        .prefix("ad-reconnect-")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = root.path().join("d.sock");
    let mut record = record(root.path());
    record.spec.command = [
        "claude",
        "--tools=Read",
        "initial-input",
        "--permission-mode",
        "dontAsk",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let worker = serve(&socket, record.clone(), 2);
    let output = cli(root.path(), &socket, &["reconnect", record.id.as_str()]);
    let requests = worker.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        &requests[1]["spec"]["command"].as_array().unwrap()[5..],
        json!([
            "--tools=Read",
            "--permission-mode",
            "dontAsk",
            "--resume",
            "bound-conversation"
        ])
        .as_array()
        .unwrap()
    );
    assert!(!requests[1].to_string().contains("initial-input"));
}

#[test]
fn a_recorded_conversation_option_is_refused_before_a_resume_request() {
    let root = tempfile::Builder::new()
        .prefix("ad-reconnect-")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = root.path().join("d.sock");
    let mut record = record(root.path());
    record.spec.labels.insert(
        "session_id".into(),
        "--permission-mode=bypassPermissions".into(),
    );
    let worker = serve(&socket, record.clone(), 1);
    let output = cli(root.path(), &socket, &["reconnect", record.id.as_str()]);
    let requests = worker.join().unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("Claude reconnect needs its recorded conversation"),
        "{error}"
    );
    assert!(!error.contains("bypassPermissions"));
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["op"], "list");
}

#[test]
fn ambiguous_recorded_options_are_refused_before_a_resume_request() {
    let root = tempfile::Builder::new()
        .prefix("ad-reconnect-")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = root.path().join("d.sock");
    let mut record = record(root.path());
    record.spec.command = ["claude", "--unknown-private-option", "private-value"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let worker = serve(&socket, record.clone(), 1);
    let output = cli(root.path(), &socket, &["reconnect", record.id.as_str()]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("unsupported option is recorded"), "{error}");
    assert!(!error.contains("private-value"));
    assert!(!error.contains("unknown-private-option"));
    let requests = worker.join().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["op"], "list");
}

#[test]
fn codex_and_antigravity_reconnect_cli_preserve_options_and_resolve_namesakes() {
    let root = tempfile::Builder::new()
        .prefix("ad-reconnect-")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = root.path().join("d.sock");
    let now = chrono::Utc::now();
    let project = agentdocker_core::ProjectRef::directory(root.path());

    // 1. Codex detached reconnect preserves --yolo, CODEX_HOME, and chooses newest namesake.
    let old_uuid = "11111111-1111-4111-8111-111111111111";
    let new_uuid = "22222222-2222-4222-8222-222222222222";
    let make_codex = |uuid: &str, ended_mins_ago: i64| {
        let mut spec = AgentSpec {
            name: "codex".into(),
            runtime: "codex".into(),
            command: vec!["/opt/codex".into(), "--yolo".into()],
            env: std::collections::BTreeMap::from([(
                "CODEX_HOME".into(),
                root.path()
                    .join("codex-home")
                    .to_string_lossy()
                    .into_owned(),
            )]),
            workdir: Some(root.path().to_path_buf()),
            ..Default::default()
        };
        spec.labels.insert("session_id".into(), uuid.into());
        let mut rec = AgentRecord::new(
            spec,
            false,
            now - chrono::Duration::minutes(ended_mins_ago + 10),
        );
        rec.project = Some(project.clone());
        rec.status = AgentStatus::Exited { code: Some(0) };
        rec.finished_at = Some(now - chrono::Duration::minutes(ended_mins_ago));
        rec
    };
    let older = make_codex(old_uuid, 30);
    let newer = make_codex(new_uuid, 5);
    // An env-cleared child of the test process can still have a provider
    // ancestor. Exercise both callers explicitly against the private socket.
    let worker = serve_many(&socket, vec![older, newer.clone()], 4);
    let home = root.path().join("state");
    let args = ["reconnect", "codex", "--detach"];
    let human = person::run_as_person(root.path(), &home, &socket, &args, &[]);
    assert!(human.success(), "{}", human.stderr);
    let agent = person::run_direct(
        root.path(),
        &home,
        &socket,
        &args,
        &[("AGENTDOCKER_AGENT_ID", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")],
    );
    assert!(agent.success(), "{}", agent.stderr);
    let requests = worker.join().unwrap();
    for (output, request, full) in [(&human, &requests[1], true), (&agent, &requests[3], false)] {
        assert_eq!(output.stdout.trim(), newer.id.as_str());
        assert!(
            output
                .stderr
                .contains(&format!("Bringing back codex ({},", newer.id.short()))
        );
        assert!(output.stderr.contains("agentdocker attach codex"));
        assert_eq!(
            output.stderr.contains("The bypass option was omitted."),
            !full
        );
        assert_eq!(request["op"], "resume_session");
        assert_eq!(request["agent"], newer.id.as_str());
        let cmd = request["spec"]["command"].as_array().unwrap();
        assert!(cmd.iter().any(|w| w == new_uuid));
        for setting in [
            "approval_policy=\"never\"",
            "sandbox_mode=\"danger-full-access\"",
        ] {
            assert_eq!(cmd.iter().any(|w| w == setting), full, "{cmd:?}");
        }
    }

    // 2. Antigravity detached reconnect resumes /clear conversation, preserves recorded program,
    //    leaves spec.allow_agentdocker_tools false (so daemon carries it only for the person),
    //    and reports on stderr when the daemon drops --allow-agentdocker-tools.
    let socket_agy = root.path().join("d-agy.sock");
    let fake_agy = root.path().join("recorded-agy");
    std::fs::write(&fake_agy, "#!/bin/sh\n").unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fake_agy_str = fake_agy.to_string_lossy().into_owned();
    let mut agy_spec = AgentSpec {
        name: "lumo".into(),
        runtime: "antigravity".into(),
        command: vec![
            fake_agy_str.clone(),
            "--model".into(),
            "gemini-example-high".into(),
        ],
        workdir: Some(root.path().to_path_buf()),
        allow_agentdocker_tools: true,
        ..Default::default()
    };
    agy_spec
        .labels
        .insert("session_id".into(), "conv-initial".into());
    let mut agy = AgentRecord::new(agy_spec, false, now - chrono::Duration::minutes(20));
    agy.project = Some(project.clone());
    agy.conversation = Some("conv-after-clear".into());
    agy.status = AgentStatus::Exited { code: Some(0) };
    agy.finished_at = Some(now - chrono::Duration::minutes(3));
    let worker = serve(&socket_agy, agy.clone(), 2);
    let output = cli(root.path(), &socket_agy, &["reconnect", "lumo", "--detach"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = worker.join().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        agy.id.as_str()
    );
    let agy_stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !agy_stderr.contains("--allow-agentdocker-tools"),
        "person-carried opt-in must not print drop note: {agy_stderr}"
    );
    assert_eq!(requests[1]["op"], "resume_session");
    assert_eq!(
        requests[1]["spec"].get("allow_agentdocker_tools"),
        None,
        "CLI must not set allow_agentdocker_tools=true on ResumeSession; daemon carries it only for the person"
    );
    let agy_cmd = requests[1]["spec"]["command"].as_array().unwrap();
    assert!(agy_cmd.iter().any(|w| w == "--managed-program"));
    assert!(agy_cmd.iter().any(|w| w == fake_agy_str.as_str()));
    assert!(agy_cmd.iter().any(|w| w == "conv-after-clear"));

    // 2b. When the daemon drops allow_agentdocker_tools (non-person reconnect), stderr says so.
    let socket_agy_drop = root.path().join("d-agy-drop.sock");
    let listener = UnixListener::bind(&socket_agy_drop).unwrap();
    let agy_listed = agy.clone();
    let mut agy_dropped = agy.clone();
    agy_dropped.spec.allow_agentdocker_tools = false;
    let drop_worker = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut input = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut input)
                .unwrap();
            let req: Value = serde_json::from_str(&input).unwrap();
            let reply = match req["op"].as_str() {
                Some("list") => json!({"type": "agents", "agents": [agy_listed], "unadopted": []}),
                _ => json!({"type": "agent", "agent": agy_dropped}),
            };
            writeln!(stream, "{reply}").unwrap();
        }
    });
    let output = cli(
        root.path(),
        &socket_agy_drop,
        &["reconnect", "lumo", "--detach"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    drop_worker.join().unwrap();
    let drop_stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        drop_stderr
            .lines()
            .filter(|line| line.contains("--allow-agentdocker-tools"))
            .collect::<Vec<_>>(),
        [
            "Brought back without --allow-agentdocker-tools: only the person's own launch lets AgentDocker's tools run without asking, so lumo will ask before it uses them."
        ],
        "{drop_stderr}"
    );

    // 3. Unsupported runtime refuses naming tool & alternatives with zero board card keys.
    let socket_oc = root.path().join("d-oc.sock");
    let mut oc_spec = AgentSpec {
        name: "oc-1".into(),
        runtime: "opencode".into(),
        workdir: Some(root.path().to_path_buf()),
        ..Default::default()
    };
    oc_spec.labels.insert("session_id".into(), "oc-conv".into());
    let mut oc = AgentRecord::new(oc_spec, false, now - chrono::Duration::minutes(10));
    oc.project = Some(project.clone());
    oc.status = AgentStatus::Exited { code: Some(0) };
    let worker = serve(&socket_oc, oc, 1);
    let output = cli(root.path(), &socket_oc, &["reconnect", "oc-1"]);
    let requests = worker.join().unwrap();
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("OpenCode"), "{err}");
    assert!(err.contains("opencode --session <id>"), "{err}");
    assert!(err.contains("same record"), "{err}");
    assert!(!err.contains("agentdocker start"), "{err}");
    assert!(!err.contains("--take-over-from"), "{err}");
    assert!(
        !err.contains("AD-"),
        "no card keys in binary refusal: {err}"
    );
    assert_eq!(requests.len(), 1);

    // 4. Cross-project reconnect names the target project's folder before starting.
    let other_dir = root.path().join("other-project");
    std::fs::create_dir_all(&other_dir).unwrap();
    let other_project = agentdocker_core::ProjectRef::directory(&other_dir);
    let mut other_spec = AgentSpec {
        name: "zindle".into(),
        runtime: "codex".into(),
        command: vec!["/opt/codex".into()],
        workdir: Some(other_dir.clone()),
        ..Default::default()
    };
    other_spec
        .labels
        .insert("session_id".into(), new_uuid.into());
    let mut other_zindle = AgentRecord::new(other_spec, false, now - chrono::Duration::minutes(15));
    other_zindle.project = Some(other_project);
    other_zindle.status = AgentStatus::Exited { code: Some(0) };
    other_zindle.finished_at = Some(now - chrono::Duration::minutes(2));
    let socket_cross = root.path().join("d-cross.sock");
    let worker = serve(&socket_cross, other_zindle.clone(), 2);
    let output = cli(
        root.path(),
        &socket_cross,
        &["reconnect", "zindle", "--detach"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = worker.join().unwrap();
    let cross_stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        cross_stderr.contains(&format!(
            "Bringing back zindle ({}, in {},",
            other_zindle.id.short(),
            other_dir.display()
        )),
        "cross-project reconnect must name the other project folder: {cross_stderr}"
    );

    // 5. `reconnect <name>` when a different conversation of that name is live must not claim
    //    "this conversation is already live", and must point to the ended namesake's short id.
    let mut live_zindle_spec = AgentSpec {
        name: "zindle".into(),
        runtime: "codex".into(),
        command: vec!["/opt/codex".into()],
        workdir: Some(root.path().to_path_buf()),
        ..Default::default()
    };
    live_zindle_spec
        .labels
        .insert("session_id".into(), old_uuid.into());
    let mut live_zindle =
        AgentRecord::new(live_zindle_spec, false, now - chrono::Duration::minutes(10));
    live_zindle.project = Some(project.clone());
    live_zindle.status = AgentStatus::Running;
    live_zindle.pid = Some(4242);

    let mut ended_zindle_spec = AgentSpec {
        name: "zindle".into(),
        runtime: "codex".into(),
        command: vec!["/opt/codex".into()],
        workdir: Some(root.path().to_path_buf()),
        ..Default::default()
    };
    ended_zindle_spec
        .labels
        .insert("session_id".into(), new_uuid.into());
    let mut ended_zindle = AgentRecord::new(
        ended_zindle_spec,
        false,
        now - chrono::Duration::minutes(40),
    );
    ended_zindle.project = Some(project);
    ended_zindle.status = AgentStatus::Exited { code: Some(0) };
    ended_zindle.finished_at = Some(now - chrono::Duration::minutes(20));

    let socket_live_dup = root.path().join("d-live-dup.sock");
    let worker = serve_many(&socket_live_dup, vec![live_zindle, ended_zindle.clone()], 1);
    let output = cli(root.path(), &socket_live_dup, &["reconnect", "zindle"]);
    let requests = worker.join().unwrap();
    assert!(!output.status.success());
    let live_err = String::from_utf8_lossy(&output.stderr);
    assert!(
        !live_err.contains("this conversation is already live"),
        "different-conversation live namesake must not misread as same conversation: {live_err}"
    );
    assert!(live_err.contains("zindle is already live"), "{live_err}");
    assert!(
        live_err.contains(&format!(
            "agentdocker reconnect {}",
            ended_zindle.id.short()
        )),
        "refusal must include ended namesake reconnect command: {live_err}"
    );
    assert_eq!(requests.len(), 1);
}

#[test]
fn reconnect_cli_restores_each_sessions_reported_model_in_either_order_across_runtimes() {
    use agentdocker_core::evidence::{ReportSource, ReportedModel};
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::Builder::new()
        .prefix("ad-reconnect-models-")
        .tempdir_in("/tmp")
        .unwrap();
    let now = chrono::Utc::now();
    let project = agentdocker_core::ProjectRef::directory(root.path());

    let fake_agy = root.path().join("fake-agy");
    std::fs::write(&fake_agy, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fake_agy_str = fake_agy.to_string_lossy().into_owned();

    let empty_claude_cfg = root.path().join("empty-claude-cfg");
    let empty_claude_cfg_str = empty_claude_cfg.to_string_lossy().into_owned();
    let make = |name: &str,
                runtime: &str,
                command: Vec<String>,
                launch_model: Option<&str>,
                session: &str,
                reported: &str,
                source: ReportSource| {
        let mut spec = AgentSpec {
            name: name.into(),
            runtime: runtime.into(),
            model: launch_model.map(str::to_owned),
            command,
            workdir: Some(root.path().to_path_buf()),
            tty: runtime == "claude-code",
            ..Default::default()
        };
        if runtime == "claude-code" {
            spec.env
                .insert("CLAUDE_CONFIG_DIR".into(), empty_claude_cfg_str.clone());
        }
        spec.labels.insert("session_id".into(), session.into());
        let mut rec = AgentRecord::new(spec, false, now - chrono::Duration::minutes(10));
        rec.project = Some(project.clone());
        rec.status = AgentStatus::Exited { code: Some(0) };
        rec.finished_at = Some(now - chrono::Duration::minutes(1));
        rec.reported_model = Some(ReportedModel {
            model: reported.into(),
            session: session.into(),
            turn: "t-1".into(),
            observed_at: now - chrono::Duration::minutes(2),
            source,
        });
        rec
    };

    // 1. Two Antigravity sessions with no launch `--model` flag and different
    //    reported models (`carbon` vs `neon`), reconnected in both orders.
    let agy_carbon = make(
        "carbon",
        "antigravity",
        vec![
            fake_agy_str.clone(),
            "--conversation".into(),
            "conv-carbon".into(),
        ],
        None,
        "conv-carbon",
        "gemini-4-carbon-high",
        ReportSource::AntigravityHook,
    );
    let agy_neon = make(
        "neon",
        "antigravity",
        vec![
            fake_agy_str.clone(),
            "--conversation".into(),
            "conv-neon".into(),
        ],
        None,
        "conv-neon",
        "gemini-4-neon-xhigh",
        ReportSource::AntigravityHook,
    );
    for (idx, order) in [
        [
            ("carbon", "gemini-4-carbon-high"),
            ("neon", "gemini-4-neon-xhigh"),
        ],
        [
            ("neon", "gemini-4-neon-xhigh"),
            ("carbon", "gemini-4-carbon-high"),
        ],
    ]
    .iter()
    .enumerate()
    {
        let sock = root.path().join(format!("agy-order-{idx}.sock"));
        let worker = serve_many(&sock, vec![agy_carbon.clone(), agy_neon.clone()], 4);
        for &(name, _) in order {
            let out = cli(root.path(), &sock, &["reconnect", name, "--detach"]);
            assert!(
                out.status.success(),
                "{name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let reqs = worker.join().unwrap();
        for (pair_idx, &(_, expected_model)) in order.iter().enumerate() {
            let resume = &reqs[pair_idx * 2 + 1];
            assert_eq!(resume["op"], "resume_session");
            assert_eq!(resume["spec"]["model"], expected_model);
            let cmd: Vec<&str> = resume["spec"]["command"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(cmd.iter().filter(|&&w| w == "--model").count(), 1);
            assert!(cmd.windows(2).any(|w| w == ["--model", expected_model]));
        }
    }

    // 2. Two Claude Code sessions with no launch `--model` flag and different
    //    reported models (`product` vs `reviewer`), reconnected in both orders.
    let claude_product = make(
        "product",
        "claude-code",
        vec!["recorded-claude".into()],
        None,
        "sess-product",
        "claude-sonnet-4-6",
        ReportSource::ClaudeHook,
    );
    let claude_reviewer = make(
        "reviewer",
        "claude-code",
        vec!["recorded-claude".into()],
        None,
        "sess-reviewer",
        "claude-opus-4-6",
        ReportSource::ClaudeHook,
    );
    for (idx, order) in [
        [
            ("product", "claude-sonnet-4-6"),
            ("reviewer", "claude-opus-4-6"),
        ],
        [
            ("reviewer", "claude-opus-4-6"),
            ("product", "claude-sonnet-4-6"),
        ],
    ]
    .iter()
    .enumerate()
    {
        let sock = root.path().join(format!("claude-order-{idx}.sock"));
        let worker = serve_many(
            &sock,
            vec![claude_product.clone(), claude_reviewer.clone()],
            4,
        );
        for &(name, _) in order {
            let out = cli(root.path(), &sock, &["reconnect", name, "--detach"]);
            assert!(
                out.status.success(),
                "{name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let reqs = worker.join().unwrap();
        for (pair_idx, &(_, expected_model)) in order.iter().enumerate() {
            let resume = &reqs[pair_idx * 2 + 1];
            assert_eq!(resume["op"], "resume_session");
            assert_eq!(resume["spec"]["model"], expected_model);
            let cmd: Vec<&str> = resume["spec"]["command"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(cmd.iter().filter(|&&w| w == "--model").count(), 1);
            assert!(cmd.windows(2).any(|w| w == ["--model", expected_model]));
        }
    }

    // 3. Two Codex sessions with no launch `--model` flag and different
    //    reported models, reconnected in both orders, plus stale `--model A`
    //    replaced by reported `B` without duplicating model config.
    let codex_uuid_a = "11111111-1111-4111-8111-111111111111";
    let codex_uuid_b = "22222222-2222-4222-8222-222222222222";
    let codex_a = make(
        "codex-a",
        "codex",
        vec!["/opt/codex".into()],
        None,
        codex_uuid_a,
        "gpt-5.4",
        ReportSource::CodexHook,
    );
    let codex_b = make(
        "codex-b",
        "codex",
        vec!["/opt/codex".into(), "--model".into(), "gpt-5.2".into()],
        Some("gpt-5.2"),
        codex_uuid_b,
        "gpt-5.3-codex",
        ReportSource::CodexHook,
    );
    for (idx, order) in [
        [("codex-a", "gpt-5.4"), ("codex-b", "gpt-5.3-codex")],
        [("codex-b", "gpt-5.3-codex"), ("codex-a", "gpt-5.4")],
    ]
    .iter()
    .enumerate()
    {
        let sock = root.path().join(format!("codex-order-{idx}.sock"));
        let worker = serve_many(&sock, vec![codex_a.clone(), codex_b.clone()], 4);
        for &(name, _) in order {
            let out = cli(root.path(), &sock, &["reconnect", name, "--detach"]);
            assert!(
                out.status.success(),
                "{name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let reqs = worker.join().unwrap();
        for (pair_idx, &(_, expected_model)) in order.iter().enumerate() {
            let resume = &reqs[pair_idx * 2 + 1];
            assert_eq!(resume["op"], "resume_session");
            assert_eq!(resume["spec"]["model"], expected_model);
            let expected_kv = format!("model=\"{expected_model}\"");
            let cmd: Vec<&str> = resume["spec"]["command"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(cmd.iter().filter(|w| w.starts_with("model=")).count(), 1);
            assert!(cmd.windows(2).any(|w| w == ["-c", expected_kv.as_str()]));
        }
    }

    // 4. Claude `[1m]` context window from `settings.json` is preserved when
    //    the transcript hook reports the bare id, and an unmapped reported
    //    model prints the actionable default-fallback notice on stderr.
    let claude_cfg = root.path().join("claude-1m-cfg");
    std::fs::create_dir_all(&claude_cfg).unwrap();
    std::fs::write(
        claude_cfg.join("settings.json"),
        r#"{"model":"claude-opus-4-6[1m]"}"#,
    )
    .unwrap();
    let mut claude_1m = make(
        "claude-1m",
        "claude-code",
        vec!["recorded-claude".into()],
        None,
        "sess-1m",
        "claude-opus-4-6",
        ReportSource::ClaudeHook,
    );
    claude_1m.spec.env.insert(
        "CLAUDE_CONFIG_DIR".into(),
        claude_cfg.to_string_lossy().into_owned(),
    );
    let claude_unmapped = make(
        "claude-unmapped",
        "claude-code",
        vec!["recorded-claude".into()],
        None,
        "sess-unmapped",
        "<synthetic>",
        ReportSource::ClaudeHook,
    );
    let sock_extra = root.path().join("claude-extra.sock");
    let worker = serve_many(&sock_extra, vec![claude_1m, claude_unmapped], 4);
    let out_1m = cli(
        root.path(),
        &sock_extra,
        &["reconnect", "claude-1m", "--detach"],
    );
    assert!(
        out_1m.status.success(),
        "{}",
        String::from_utf8_lossy(&out_1m.stderr)
    );
    let out_unmapped = cli(
        root.path(),
        &sock_extra,
        &["reconnect", "claude-unmapped", "--detach"],
    );
    assert!(
        out_unmapped.status.success(),
        "{}",
        String::from_utf8_lossy(&out_unmapped.stderr)
    );
    let unmapped_stderr = String::from_utf8_lossy(&out_unmapped.stderr);
    assert!(
        unmapped_stderr.contains("<synthetic>") && unmapped_stderr.contains("current default"),
        "expected actionable unmapped notice on stderr: {unmapped_stderr}"
    );
    let extra_reqs = worker.join().unwrap();
    assert_eq!(extra_reqs[1]["spec"]["model"], "claude-opus-4-6[1m]");
    let cmd_1m: Vec<&str> = extra_reqs[1]["spec"]["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        cmd_1m
            .windows(2)
            .any(|w| w == ["--model", "claude-opus-4-6[1m]"])
    );
    assert_eq!(extra_reqs[3]["spec"]["model"], Value::Null);
}
