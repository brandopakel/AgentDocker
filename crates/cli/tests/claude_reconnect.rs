//! Exercise the real CLI's reconnect request without starting a provider or
//! borrowing any account/profile. The private daemon records the exact launch.
#![cfg(unix)]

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
    let worker = serve_many(&socket, vec![older, newer.clone()], 2);
    let output = cli(root.path(), &socket, &["reconnect", "codex", "--detach"]);
    let requests = worker.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        newer.id.as_str()
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&format!("Bringing back codex ({},", newer.id.short())));
    assert!(stderr.contains("agentdocker attach codex"));
    assert_eq!(requests[1]["op"], "resume_session");
    assert_eq!(requests[1]["agent"], newer.id.as_str());
    let cmd = requests[1]["spec"]["command"].as_array().unwrap();
    assert!(cmd.iter().any(|w| w == new_uuid));
    assert!(cmd.iter().any(|w| w == "approval_policy=\"never\""));
    assert!(
        cmd.iter()
            .any(|w| w == "sandbox_mode=\"danger-full-access\"")
    );

    // 2. Antigravity detached reconnect resumes /clear conversation and preserves allow_agentdocker_tools.
    let socket_agy = root.path().join("d-agy.sock");
    let mut agy_spec = AgentSpec {
        name: "neon".into(),
        runtime: "antigravity".into(),
        command: vec![
            "/opt/agy".into(),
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
    let output = cli(root.path(), &socket_agy, &["reconnect", "neon", "--detach"]);
    let requests = worker.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        agy.id.as_str()
    );
    assert_eq!(requests[1]["op"], "resume_session");
    assert_eq!(requests[1]["spec"]["allow_agentdocker_tools"], true);
    let agy_cmd = requests[1]["spec"]["command"].as_array().unwrap();
    assert!(agy_cmd.iter().any(|w| w == "--managed-program"));
    assert!(agy_cmd.iter().any(|w| w == "conv-after-clear"));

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
    oc.project = Some(project);
    oc.status = AgentStatus::Exited { code: Some(0) };
    let worker = serve(&socket_oc, oc, 1);
    let output = cli(root.path(), &socket_oc, &["reconnect", "oc-1"]);
    let requests = worker.join().unwrap();
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("OpenCode"), "{err}");
    assert!(err.contains("agentdocker start"), "{err}");
    assert!(err.contains("opencode --session"), "{err}");
    assert!(
        !err.contains("AD-"),
        "no card keys in binary refusal: {err}"
    );
    assert_eq!(requests.len(), 1);
}
