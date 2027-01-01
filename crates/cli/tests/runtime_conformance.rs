//! Runtime conformance gate.
//!
//! Every runtime in [`agentdocker_core::runtime::RUNTIMES`] declares the
//! capabilities in [`Capability::ALL`] it passes on this platform. This
//! suite registers an explicit test case per `(runtime, Capability)` pair —
//! for `Supported`, `Partial`, and `InventoryOnly` runtimes alike — and a
//! meta-test fails whenever a declared capability has no case or a case
//! exists for an undeclared capability.
//!
//! When invoked with `AGENTDOCKER_TEST_STANDIN=1` under a hard-linked
//! provider binary name (`claude`, `codex`, `agy`, `opencode`, `gemini`,
//! `cursor-agent`, `docker-agent`, …), this executable acts as a local
//! stand-in provider process so `procinfo::runtime_of`, `parent_id()`,
//! `channel_flag_on_parent()`, `hooks::antigravity`, `codex-input-bridge`,
//! and `task_start` observe real process names and parent-child trees
//! without touching any user home or external network.

#[cfg(not(unix))]
fn main() {
    println!("\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed");
}

#[cfg(unix)]
fn main() {
    let argv0_stem = std::env::args_os()
        .next()
        .and_then(|a| std::path::Path::new(&a).file_stem().map(|s| s.to_owned()))
        .unwrap_or_default();
    if std::env::var_os(standin::STANDIN_ENV).is_some()
        || !argv0_stem
            .to_string_lossy()
            .starts_with("runtime_conformance")
    {
        std::process::exit(standin::run());
    }
    unix_suite::run_harness();
}

#[cfg(unix)]
mod standin {
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    pub const STANDIN_ENV: &str = "AGENTDOCKER_TEST_STANDIN";
    pub const DRIVER_ENV: &str = "AGENTDOCKER_TEST_STANDIN_DRIVER";
    pub const CODEX_MOCK_ENV: &str = "AGENTDOCKER_TEST_CODEX_MOCK";
    pub const LAUNCH_DIR_ENV: &str = "AGENTDOCKER_TEST_LAUNCH_DIR";
    pub const HOOK_SOCKET: &str = "hook-driver.sock";
    pub const AGENTDOCKER_EXE_ENV: &str = "AGENTDOCKER_TEST_EXE";
    pub const AGY_TUI_SOCK_ENV: &str = "AGENTDOCKER_TEST_AGY_TUI_SOCK";

    pub fn run() -> i32 {
        let args: Vec<String> = std::env::args().collect();
        if args.iter().skip(1).any(|arg| arg == "--version") {
            println!("1.0.0-conformance");
            return 0;
        }
        if args.get(1).map(String::as_str) == Some("mcp") {
            return handle_claude_mcp(&args[2..]);
        }
        // A managed launch owns stdin/stdout. Drive hooks over a private
        // socket instead, from the actual supervised provider process.
        if std::path::Path::new(HOOK_SOCKET).exists() {
            let stream = std::os::unix::net::UnixStream::connect(HOOK_SOCKET).unwrap();
            return run_driver(BufReader::new(stream.try_clone().unwrap()), stream);
        }
        if args.get(1).map(String::as_str) == Some("app-server")
            && std::env::var_os(CODEX_MOCK_ENV).is_some()
        {
            return serve_codex_app_server();
        }
        if std::env::var_os(AGY_TUI_SOCK_ENV).is_some() {
            return run_agy_tui();
        }
        if std::env::var_os(DRIVER_ENV).as_deref() == Some(std::ffi::OsStr::new("1")) {
            return run_driver(std::io::stdin().lock(), std::io::stdout().lock());
        }
        if let Some(dir) = std::env::var_os(LAUNCH_DIR_ENV).map(PathBuf::from) {
            let record = json!({
                "pid": std::process::id(),
                "argv": args,
                "cwd": std::env::current_dir().ok(),
                "claude_channel_input": std::env::var("AGENTDOCKER_CLAUDE_CHANNEL_INPUT").ok(),
            });
            let _ = std::fs::write(
                dir.join(format!("launch-{}.json", std::process::id())),
                serde_json::to_vec(&record).unwrap(),
            );
            std::thread::sleep(Duration::from_secs(3));
            return 0;
        }
        0
    }

    fn run_driver(stdin: impl BufRead, mut stdout: impl Write) -> i32 {
        let exe =
            PathBuf::from(std::env::var_os(AGENTDOCKER_EXE_ENV).expect("AGENTDOCKER_TEST_EXE"));
        writeln!(stdout, "{}", json!({"pid": std::process::id()})).unwrap();
        stdout.flush().unwrap();
        let mut active_channel: Option<(
            std::process::Child,
            std::process::ChildStdin,
            BufReader<std::process::ChildStdout>,
        )> = None;
        let mut next_rpc_id: u64 = 10;

        for line in stdin.lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let cmd: Value = serde_json::from_str(&line).expect("driver JSON command");
            match cmd["kind"].as_str().unwrap_or_default() {
                "exit" => {
                    if let Some((mut child, child_in, _)) = active_channel.take() {
                        drop(child_in);
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    return 0;
                }
                "hook" => {
                    let runtime = cmd["runtime"].as_str().unwrap();
                    let cwd = cmd["cwd"].as_str().unwrap();
                    let payload = serde_json::to_vec(&cmd["event"]).unwrap();
                    let mut child = Command::new(&exe)
                        .args(["hook", runtime])
                        .current_dir(cwd)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                        .unwrap();
                    child.stdin.take().unwrap().write_all(&payload).unwrap();
                    let out = child.wait_with_output().unwrap();
                    writeln!(
                        stdout,
                        "{}",
                        json!({
                            "status": out.status.code().unwrap_or(-1),
                            "stdout": String::from_utf8_lossy(&out.stdout),
                            "stderr": String::from_utf8_lossy(&out.stderr),
                        })
                    )
                    .unwrap();
                    stdout.flush().unwrap();
                }
                "mcp_whoami" => {
                    let runtime = cmd["runtime"].as_str().unwrap();
                    let cwd = cmd["cwd"].as_str().unwrap();
                    let claude_channel = cmd["claude_channel"].as_bool().unwrap_or(false);
                    let channel_env = cmd["channel_env"].as_bool().unwrap_or(false);
                    let mut command = Command::new(&exe);
                    command.args(["mcp", "--runtime", runtime]).current_dir(cwd);
                    if claude_channel {
                        command.arg("--claude-channel");
                    }
                    if channel_env {
                        command.env("AGENTDOCKER_CLAUDE_CHANNEL_INPUT", "1");
                    } else {
                        command.env_remove("AGENTDOCKER_CLAUDE_CHANNEL_INPUT");
                    }
                    let mut child = command
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                        .unwrap();
                    let mut child_in = child.stdin.take().unwrap();
                    let mut child_out = BufReader::new(child.stdout.take().unwrap());
                    let init_resp = mcp_exchange(
                        &mut child_in,
                        &mut child_out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "initialize",
                            "params": {
                                "protocolVersion": "2025-06-18",
                                "capabilities": {},
                                "clientInfo": {"name": "conformance", "version": "1.0"}
                            }
                        }),
                    );
                    writeln!(
                        child_in,
                        "{}",
                        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
                    )
                    .unwrap();
                    child_in.flush().unwrap();
                    let whoami = mcp_exchange(
                        &mut child_in,
                        &mut child_out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": 2,
                            "method": "tools/call",
                            "params": {"name": "whoami", "arguments": {}}
                        }),
                    );
                    drop(child_in);
                    let _ = child.kill();
                    let _ = child.wait();
                    writeln!(
                        stdout,
                        "{}",
                        json!({"initialize": init_resp, "whoami": whoami})
                    )
                    .unwrap();
                    stdout.flush().unwrap();
                }
                "mcp_role_probe" => {
                    let runtime = cmd["runtime"].as_str().unwrap();
                    let cwd = cmd["cwd"].as_str().unwrap();
                    let mut child = Command::new(&exe)
                        .args(["mcp", "--runtime", runtime])
                        .current_dir(cwd)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                        .unwrap();
                    let mut child_in = child.stdin.take().unwrap();
                    let mut child_out = BufReader::new(child.stdout.take().unwrap());
                    let _ = mcp_exchange(
                        &mut child_in,
                        &mut child_out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "initialize",
                            "params": {
                                "protocolVersion": "2025-06-18",
                                "capabilities": {},
                                "clientInfo": {"name": "conformance", "version": "1.0"}
                            }
                        }),
                    );
                    writeln!(
                        child_in,
                        "{}",
                        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
                    )
                    .unwrap();
                    child_in.flush().unwrap();
                    let whoami = mcp_exchange(
                        &mut child_in,
                        &mut child_out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": 2,
                            "method": "tools/call",
                            "params": {"name": "whoami", "arguments": {}}
                        }),
                    );
                    let denied = mcp_exchange(
                        &mut child_in,
                        &mut child_out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": 3,
                            "method": "tools/call",
                            "params": {"name": "create_worktree", "arguments": {"branch": "nope"}}
                        }),
                    );
                    drop(child_in);
                    let _ = child.kill();
                    let _ = child.wait();
                    writeln!(stdout, "{}", json!({"whoami": whoami, "denied": denied})).unwrap();
                    stdout.flush().unwrap();
                }
                "claude_channel_start" => {
                    let cwd = cmd["cwd"].as_str().unwrap();
                    let mut child = Command::new(&exe)
                        .args(["mcp", "--runtime", "claude-code", "--claude-channel"])
                        .current_dir(cwd)
                        .env("AGENTDOCKER_CLAUDE_CHANNEL_INPUT", "1")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                        .unwrap();
                    let mut child_in = child.stdin.take().unwrap();
                    let mut child_out = BufReader::new(child.stdout.take().unwrap());
                    let _ = mcp_exchange(
                        &mut child_in,
                        &mut child_out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "initialize",
                            "params": {
                                "protocolVersion": "2025-06-18",
                                "capabilities": {},
                                "clientInfo": {"name": "claude-code", "version": "1.0"}
                            }
                        }),
                    );
                    writeln!(
                        child_in,
                        "{}",
                        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
                    )
                    .unwrap();
                    child_in.flush().unwrap();
                    let whoami = mcp_exchange(
                        &mut child_in,
                        &mut child_out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": 2,
                            "method": "tools/call",
                            "params": {"name": "whoami", "arguments": {}}
                        }),
                    );
                    active_channel = Some((child, child_in, child_out));
                    writeln!(stdout, "{}", json!({"ready": true, "whoami": whoami})).unwrap();
                    stdout.flush().unwrap();
                }
                "claude_channel_next" => {
                    let ack = cmd["ack"].as_bool().unwrap_or(false);
                    let (_, child_in, child_out) =
                        active_channel.as_mut().expect("active_channel not started");
                    let mut notification = Value::Null;
                    loop {
                        let mut frame_line = String::new();
                        if child_out.read_line(&mut frame_line).unwrap_or(0) == 0 {
                            break;
                        }
                        if let Ok(frame) = serde_json::from_str::<Value>(&frame_line)
                            && frame.get("method").and_then(Value::as_str).is_some()
                        {
                            notification = frame;
                            break;
                        }
                    }
                    if ack
                        && let Some(msg_id) = notification["params"]["meta"]["message_id"].as_str()
                    {
                        next_rpc_id += 1;
                        let _ = mcp_exchange(
                            child_in,
                            child_out,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": next_rpc_id,
                                "method": "tools/call",
                                "params": {
                                    "name": "acknowledge_messages",
                                    "arguments": {"messages": [msg_id]}
                                }
                            }),
                        );
                    }
                    writeln!(stdout, "{}", json!({"notification": notification})).unwrap();
                    stdout.flush().unwrap();
                }
                other => panic!("unknown driver command: {other}"),
            }
        }
        0
    }

    fn mcp_exchange(
        child_in: &mut std::process::ChildStdin,
        child_out: &mut BufReader<std::process::ChildStdout>,
        req: &Value,
    ) -> Value {
        let wanted = &req["id"];
        writeln!(child_in, "{req}").unwrap();
        child_in.flush().unwrap();
        loop {
            let mut line = String::new();
            let read = child_out.read_line(&mut line).unwrap();
            assert!(read > 0, "MCP server closed stdout waiting for {wanted}");
            let frame: Value = serde_json::from_str(&line).unwrap();
            if &frame["id"] == wanted {
                return frame;
            }
        }
    }

    fn serve_codex_app_server() -> i32 {
        let transcript = PathBuf::from(std::env::var_os(CODEX_MOCK_ENV).unwrap());
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(transcript)
            .unwrap();
        let cwd = std::env::current_dir().unwrap().display().to_string();
        let mut turns: Vec<String> = Vec::new();
        let mut items: Vec<Value> = Vec::new();
        let mut queued: Vec<Value> = Vec::new();
        let mut queued_seq: usize = 0;
        let in_progress = std::env::var_os("AGENTDOCKER_TEST_CODEX_IN_PROGRESS").is_some();
        let stdin = std::io::stdin();
        let mut out = std::io::stdout().lock();

        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            writeln!(log, "{line}").unwrap();
            log.flush().unwrap();
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(method) = msg.get("method").and_then(Value::as_str) else {
                continue;
            };
            let Some(id) = msg.get("id") else {
                continue;
            };
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            let mut frames = Vec::new();
            match method {
                "initialize" => frames.push(json!({
                    "id": id,
                    "result": {
                        "userAgent": "codex_cli_rs/0.160.0 (Conformance; test) mock-app-server",
                        "codexHome": std::env::var("CODEX_HOME").unwrap_or_default(),
                        "platformFamily": "unix",
                        "platformOs": std::env::consts::OS,
                    }
                })),
                "config/read" => {
                    frames.push(json!({"id": id, "result": {"config": {"mcp_servers": {}}}}))
                }
                "hooks/list" => frames.push(json!({
                    "id": id,
                    "result": {"data": [{"cwd": params["cwds"][0], "errors": []}]}
                })),
                "thread/start" => frames.push(json!({
                    "id": id,
                    "result": {"thread": {"id": "thread-conf-1", "cwd": params["cwd"]}}
                })),
                "thread/resume" | "thread/read" => {
                    let codex_home = PathBuf::from(
                        std::env::var("CODEX_HOME").unwrap_or_else(|_| cwd.clone()),
                    );
                    let sessions = codex_home.join("sessions");
                    let _ = std::fs::create_dir_all(&sessions);
                    let rollout = sessions.join(format!(
                        "rollout-{}.jsonl",
                        params["threadId"].as_str().unwrap_or("thread-conf-1")
                    ));
                    if !rollout.exists() {
                        let meta = json!({
                            "type": "session_meta",
                            "payload": {
                                "id": params["threadId"].as_str().unwrap_or("thread-conf-1"),
                                "cwd": cwd,
                            }
                        });
                        let _ = std::fs::write(&rollout, format!("{meta}\n"));
                    }
                    frames.push(json!({
                        "id": id,
                        "result": {"thread": {
                            "id": params["threadId"],
                            "cwd": cwd,
                            "path": rollout,
                        }}
                    }));
                }
                "thread/items/list" => {
                    let wanted = params["turnId"].as_str();
                    let data: Vec<Value> = items
                        .iter()
                        .rev()
                        .filter(|entry| wanted.is_none_or(|t| entry["turnId"] == t))
                        .cloned()
                        .collect();
                    frames.push(json!({"id": id, "result": {"data": data}}));
                }
                "thread/turns/list" => {
                    let mut data: Vec<Value> = turns
                        .iter()
                        .rev()
                        .map(|t| json!({"id": t, "status": "completed"}))
                        .collect();
                    if in_progress {
                        data.insert(0, json!({"id": "turn-active", "status": "inProgress"}));
                    }
                    frames.push(json!({"id": id, "result": {"data": data}}));
                }
                "thread/queue/list" => frames.push(json!({
                    "id": id,
                    "result": {"data": if in_progress { queued.clone() } else { Vec::new() }}
                })),
                "thread/queue/delete" => {
                    let deleted = if in_progress {
                        let target = params["queuedSubmissionId"].as_str();
                        let before = queued.len();
                        queued.retain(|q| q["id"].as_str() != target);
                        queued.len() < before
                    } else {
                        true
                    };
                    frames.push(json!({"id": id, "result": {"deleted": deleted}}));
                }
                "thread/queue/add" => {
                    if in_progress {
                        queued_seq += 1;
                        let submission = json!({
                            "id": format!("queued-{queued_seq}"),
                            "clientUserMessageId": params["clientUserMessageId"],
                            "input": params["input"],
                        });
                        queued.push(submission.clone());
                        frames.push(json!({
                            "id": id,
                            "result": {"queuedSubmission": submission}
                        }));
                    } else {
                        let text = params["input"][0]["text"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        let turn = format!("turn-{}", turns.len() + 1);
                        let item = format!("item-{}", turns.len() + 1);
                        turns.push(turn.clone());
                        items.push(json!({
                            "turnId": turn,
                            "item": {
                                "type": "userMessage",
                                "id": item,
                                "content": [{"type": "text", "text": text, "text_elements": []}],
                            }
                        }));
                        frames.push(json!({
                            "id": id,
                            "result": {"queuedSubmission": {
                                "id": format!("queued-{}", turns.len()),
                                "clientUserMessageId": params["clientUserMessageId"],
                                "input": params["input"],
                            }}
                        }));
                    }
                }
                "turn/start" => {
                    let text = params["input"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    let turn = format!("turn-{}", turns.len() + 1);
                    let item = format!("item-{}", turns.len() + 1);
                    turns.push(turn.clone());
                    items.push(json!({
                        "turnId": turn,
                        "item": {
                            "type": "userMessage",
                            "id": item,
                            "content": [{"type": "text", "text": text, "text_elements": []}],
                        }
                    }));
                    frames.push(json!({"id": id, "result": {"turn": {"id": turn}}}));
                    frames.push(json!({
                        "method": "item/started",
                        "params": {
                            "threadId": "thread-conf-1",
                            "turnId": turn,
                            "item": {
                                "type": "userMessage",
                                "id": item,
                                "content": [{"type": "text", "text": text, "text_elements": []}],
                            }
                        }
                    }));
                    frames.push(json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "thread-conf-1",
                            "turn": {"id": turn, "status": "completed"}
                        }
                    }));
                }
                "turn/steer" => frames.push(json!({
                    "id": id,
                    "error": {"code": -32600, "message": "no active turn to steer", "data": null}
                })),
                other => frames.push(json!({
                    "id": id,
                    "error": {"code": -32601, "message": format!("unsupported {other}"), "data": null}
                })),
            }
            for frame in frames {
                if writeln!(out, "{frame}").is_err() || out.flush().is_err() {
                    return 0;
                }
            }
        }
        0
    }

    fn handle_claude_mcp(args: &[String]) -> i32 {
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
        let path = home.join(".claude.json");
        let raw = std::fs::read_to_string(&path).unwrap_or_else(|_| "{}\n".into());
        let mut doc: Value = serde_json::from_str(&raw).unwrap();
        match args.first().map(String::as_str) {
            Some("add") => {
                let mut env_map = serde_json::Map::new();
                let mut i = 1;
                let mut name = String::new();
                while i < args.len() && args[i] != "--" {
                    match args[i].as_str() {
                        "--scope" => i += 2,
                        "--env" => {
                            if let Some((k, v)) = args[i + 1].split_once('=') {
                                env_map.insert(k.to_owned(), Value::String(v.to_owned()));
                            }
                            i += 2;
                        }
                        other => {
                            name = other.to_owned();
                            i += 1;
                        }
                    }
                }
                let cmd_slice = &args[i + 1..];
                let command = cmd_slice[0].clone();
                let cmd_args: Vec<Value> =
                    cmd_slice[1..].iter().cloned().map(Value::String).collect();
                doc.as_object_mut()
                    .unwrap()
                    .entry("mcpServers")
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .unwrap()
                    .insert(
                        name,
                        json!({
                            "type": "stdio",
                            "command": command,
                            "args": cmd_args,
                            "env": env_map,
                        }),
                    );
                std::fs::write(
                    &path,
                    format!("{}\n", serde_json::to_string_pretty(&doc).unwrap()),
                )
                .unwrap();
                0
            }
            Some("remove") => {
                let name = args.last().unwrap();
                if let Some(servers) = doc.get_mut("mcpServers").and_then(Value::as_object_mut) {
                    servers.remove(name);
                }
                std::fs::write(
                    &path,
                    format!("{}\n", serde_json::to_string_pretty(&doc).unwrap()),
                )
                .unwrap();
                0
            }
            _ => 1,
        }
    }

    struct AgyTuiState {
        received: Vec<u8>,
        wake_cursor: usize,
        auto_wake: Option<(String, PathBuf)>,
        wake_turns: Vec<Value>,
    }

    fn agy_fixture_bytes(name: &str) -> &'static [u8] {
        match name {
            "idle_default" => include_bytes!("../../core/tests/fixtures/agy_1_5_21/idle_80x24.bin"),
            "idle" => include_bytes!("../../core/tests/fixtures/agy_1_5_21/idle_100x28.bin"),
            "active_turn" => {
                include_bytes!("../../core/tests/fixtures/agy_1_5_21/active_turn_100x28.bin")
            }
            "permission" => {
                include_bytes!("../../core/tests/fixtures/agy_1_5_21/permission_100x28.bin")
            }
            "untrusted" => {
                include_bytes!("../../core/tests/fixtures/agy_1_5_21/untrusted_100x28.bin")
            }
            "draft" => include_bytes!("../../core/tests/fixtures/agy_1_5_21/draft_100x28.bin"),
            "modal_model" => {
                include_bytes!("../../core/tests/fixtures/agy_1_5_21/modal_model_100x28.bin")
            }
            other => panic!("unknown agy fixture screen: {other}"),
        }
    }

    fn run_agy_hook(exe: &PathBuf, cwd: &std::path::Path, event: &Value) -> Value {
        let payload = serde_json::to_vec(event).unwrap();
        let mut child = Command::new(exe)
            .args(["hook", "antigravity"])
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&payload).unwrap();
        let out = child.wait_with_output().unwrap();
        json!({
            "status": out.status.code().unwrap_or(-1),
            "stdout": String::from_utf8_lossy(&out.stdout),
            "stderr": String::from_utf8_lossy(&out.stderr),
        })
    }

    fn run_agy_tui() -> i32 {
        use agentdocker_core::pty_channel::{PTY_WAKE_BYTES, PTY_WAKE_LINE};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};

        let sock_path = PathBuf::from(std::env::var_os(AGY_TUI_SOCK_ENV).unwrap());
        let exe =
            PathBuf::from(std::env::var_os(AGENTDOCKER_EXE_ENV).expect("AGENTDOCKER_TEST_EXE"));
        let _raw = agentdocker_host::pty::RawMode::enter(0);
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind AGY_TUI_SOCK");

        let state = Arc::new(Mutex::new(AgyTuiState {
            received: Vec::new(),
            wake_cursor: 0,
            auto_wake: None,
            wake_turns: Vec::new(),
        }));
        let out_lock = Arc::new(Mutex::new(()));

        let reader_state = Arc::clone(&state);
        let reader_out = Arc::clone(&out_lock);
        let reader_exe = exe.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            loop {
                // SAFETY: reading from stdin fd 0 into valid stack buffer.
                let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
                let wake_target = {
                    let mut guard = reader_state.lock().unwrap();
                    guard.received.extend_from_slice(&buf[..n as usize]);
                    let hay = &guard.received[guard.wake_cursor..];
                    if let Some(pos) = hay
                        .windows(PTY_WAKE_BYTES.len())
                        .position(|w| w == PTY_WAKE_BYTES)
                    {
                        guard.wake_cursor += pos + PTY_WAKE_BYTES.len();
                        guard.auto_wake.clone()
                    } else {
                        None
                    }
                };
                if let Some((cid, cwd)) = wake_target {
                    let pre = run_agy_hook(
                        &reader_exe,
                        &cwd,
                        &json!({
                            "hookEventName": "PreInvocation",
                            "conversationId": cid,
                            "cwd": cwd,
                            "invocationNum": 0,
                            "userPrompt": PTY_WAKE_LINE,
                        }),
                    );
                    let _ = run_agy_hook(
                        &reader_exe,
                        &cwd,
                        &json!({
                            "hookEventName": "Stop",
                            "conversationId": cid,
                            "cwd": cwd,
                            "terminationReason": "NO_TOOL_CALL",
                            "fullyIdle": true,
                        }),
                    );
                    {
                        let _g = reader_out.lock().unwrap();
                        let mut out = std::io::stdout().lock();
                        let _ = out.write_all(b"\x1b[?1049l\x1b[?25h\x1b[0m\x1b[2J\x1b[H");
                        let _ = out.write_all(agy_fixture_bytes("idle"));
                        let _ = out.flush();
                    }
                    let parsed =
                        serde_json::from_str::<Value>(pre["stdout"].as_str().unwrap_or("{}"))
                            .unwrap_or_else(|_| json!({"raw": pre["stdout"]}));
                    reader_state.lock().unwrap().wake_turns.push(parsed);
                }
            }
        });

        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else { break };
            let mut line = String::new();
            if BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap_or(0)
                == 0
            {
                continue;
            }
            let cmd: Value = serde_json::from_str(&line).expect("agy tui ctl json");
            match cmd["kind"].as_str().unwrap_or_default() {
                "hello" => {
                    let _ = writeln!(stream, "{}", json!({"pid": std::process::id()}));
                }
                "hook" => {
                    let cwd = PathBuf::from(cmd["cwd"].as_str().unwrap());
                    let resp = run_agy_hook(&exe, &cwd, &cmd["event"]);
                    let _ = writeln!(stream, "{resp}");
                }
                "screen" => {
                    let name = cmd["name"].as_str().unwrap();
                    let reset = cmd["reset"].as_bool().unwrap_or(true);
                    {
                        let _g = out_lock.lock().unwrap();
                        let mut out = std::io::stdout().lock();
                        if reset {
                            out.write_all(b"\x1b[?1049l\x1b[?25h\x1b[0m\x1b[2J\x1b[H")
                                .unwrap();
                        }
                        out.write_all(agy_fixture_bytes(name)).unwrap();
                        out.flush().unwrap();
                    }
                    let _ = writeln!(stream, "{}", json!({"ok": true}));
                }
                "size" => {
                    let size = agentdocker_host::pty::window_size(1);
                    let _ = writeln!(stream, "{}", json!({"size": size}));
                }
                "enable_auto_wake" => {
                    let cid = cmd["cid"].as_str().unwrap().to_owned();
                    let cwd = PathBuf::from(cmd["cwd"].as_str().unwrap());
                    state.lock().unwrap().auto_wake = Some((cid, cwd));
                    let _ = writeln!(stream, "{}", json!({"ok": true}));
                }
                "clear_received" => {
                    let mut guard = state.lock().unwrap();
                    guard.received.clear();
                    guard.wake_cursor = 0;
                    let _ = writeln!(stream, "{}", json!({"ok": true}));
                }
                "state" => {
                    let guard = state.lock().unwrap();
                    let _ = writeln!(
                        stream,
                        "{}",
                        json!({
                            "received_len": guard.received.len(),
                            "received_utf8": String::from_utf8_lossy(&guard.received),
                            "wake_turns": guard.wake_turns,
                        })
                    );
                }
                "exit" => {
                    let _ = writeln!(stream, "{}", json!({"ok": true}));
                    let _ = stream.flush();
                    let _ = std::fs::remove_file(&sock_path);
                    return 0;
                }
                other => panic!("unknown agy tui ctl command: {other}"),
            }
        }
        0
    }
}

#[cfg(unix)]
mod unix_suite {
    use super::standin::{
        AGENTDOCKER_EXE_ENV, AGY_TUI_SOCK_ENV, CODEX_MOCK_ENV, DRIVER_ENV, HOOK_SOCKET,
        LAUNCH_DIR_ENV, STANDIN_ENV,
    };
    use agentdocker_core::agent::{Standby, StandbyEnd, StandbyEnded, StandingBy};
    use agentdocker_core::readiness::{self, Fix, State};
    use agentdocker_core::runtime::{
        Capability, RUNTIMES, RuntimeInfo, RuntimeSpec, SupportTier, Wiring, spec,
    };
    use agentdocker_core::{AdapterContact, AdapterKind, AgentRecord, AgentSpec, AgentStatus};
    use agentdocker_host::procinfo;
    use agentdocker_host::runtimes::{self, Roots};
    use chrono::{Duration as ChronoDuration, Utc};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
    use std::time::{Duration, Instant};

    pub fn run_harness() {
        let tests: &[(&str, fn())] = &[
            (
                "meta_every_declared_capability_has_a_case_and_none_is_untested",
                meta_every_declared_capability_has_a_case_and_none_is_untested,
            ),
            ("row_01_discovery", row_01_discovery),
            ("row_02_setup_and_removal", row_02_setup_and_removal),
            ("row_03_self_registration", row_03_self_registration),
            ("row_04_model_report", row_04_model_report),
            ("row_05_roles", row_05_roles),
            ("row_06_edit_leases", row_06_edit_leases),
            ("row_07_mid_turn_messages", row_07_mid_turn_messages),
            ("row_08_idle_wake", row_08_idle_wake),
            ("row_08_supervised_restart", row_08_supervised_restart),
            ("row_09_managed_launch", row_09_managed_launch),
            ("row_10_truthful_status", row_10_truthful_status),
            ("row_11_resume_own_record", row_11_resume_own_record),
            (
                "antigravity_chained_standby_falls_short_of_idle_wake_and_reads_partial",
                antigravity_chained_standby_falls_short_of_idle_wake_and_reads_partial,
            ),
            (
                "runtimes_cli_and_json_report_support_tier_and_missing_capabilities",
                runtimes_cli_and_json_report_support_tier_and_missing_capabilities,
            ),
        ];

        let mut arguments = std::env::args().skip(1);
        let (mut list, mut exact, mut ignored_only) = (false, false, false);
        let mut filters = Vec::new();
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--list" => list = true,
                "--exact" => exact = true,
                "--ignored" => ignored_only = true,
                "--format" | "--test-threads" | "--skip" | "--logfile" | "-Z" | "--color" => {
                    arguments.next();
                }
                other if other.starts_with('-') => {}
                other => filters.push(other.to_owned()),
            }
        }
        let selected: Vec<&(&str, fn())> = tests
            .iter()
            .filter(|(name, _)| {
                filters.is_empty()
                    || filters.iter().any(|wanted| {
                        if exact {
                            name == wanted
                        } else {
                            name.contains(wanted.as_str())
                        }
                    })
            })
            .collect();
        if list {
            if !ignored_only {
                for (name, _) in &selected {
                    println!("{name}: test");
                }
            }
            return;
        }
        if ignored_only {
            println!("\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed");
            return;
        }
        println!("\nrunning {} tests", selected.len());
        let (mut passed, mut failed) = (0, 0);
        for (name, test) in selected {
            print!("test {name} ... ");
            let _ = std::io::stdout().flush();
            match std::panic::catch_unwind(test) {
                Ok(()) => {
                    println!("ok");
                    passed += 1;
                }
                Err(_) => {
                    println!("FAILED");
                    failed += 1;
                }
            }
        }
        println!(
            "\ntest result: {}. {passed} passed; {failed} failed",
            if failed == 0 { "ok" } else { "FAILED" }
        );
        if failed > 0 {
            std::process::exit(1);
        }
    }

    type CaseFn = fn(&Env);

    #[derive(Clone, Copy)]
    struct ConformanceCase {
        runtime: &'static str,
        capability: Capability,
        run: CaseFn,
    }

    /// Explicit per-`(runtime, Capability)` conformance matrix on this OS.
    fn cases_for_current_os() -> Vec<ConformanceCase> {
        let mut cases = vec![
            // Row 1: Discovery
            ConformanceCase {
                runtime: "claude-code",
                capability: Capability::Discovery,
                run: discovery_cli_and_proc::<ClaudeCode>,
            },
            ConformanceCase {
                runtime: "codex",
                capability: Capability::Discovery,
                run: discovery_cli_and_proc::<Codex>,
            },
            ConformanceCase {
                runtime: "antigravity",
                capability: Capability::Discovery,
                run: discovery_cli_and_proc::<Antigravity>,
            },
            ConformanceCase {
                runtime: "opencode",
                capability: Capability::Discovery,
                run: discovery_cli_and_proc::<OpenCode>,
            },
            ConformanceCase {
                runtime: "gemini-cli",
                capability: Capability::Discovery,
                run: discovery_cli_and_proc::<GeminiCli>,
            },
            ConformanceCase {
                runtime: "cursor",
                capability: Capability::Discovery,
                run: discovery_cli_and_proc::<Cursor>,
            },
            ConformanceCase {
                runtime: "docker-agent",
                capability: Capability::Discovery,
                run: discovery_cli_and_proc::<DockerAgent>,
            },
            ConformanceCase {
                runtime: "copilot",
                capability: Capability::Discovery,
                run: discovery_cli_and_proc::<Copilot>,
            },
            ConformanceCase {
                runtime: "aider",
                capability: Capability::Discovery,
                run: discovery_cli_and_proc::<Aider>,
            },
            ConformanceCase {
                runtime: "goose",
                capability: Capability::Discovery,
                run: discovery_cli_and_proc::<Goose>,
            },
            ConformanceCase {
                runtime: "amp",
                capability: Capability::Discovery,
                run: discovery_cli_and_proc::<Amp>,
            },
            ConformanceCase {
                runtime: "windsurf",
                capability: Capability::Discovery,
                run: discovery_desktop_windsurf,
            },
            ConformanceCase {
                runtime: "vscode",
                capability: Capability::Discovery,
                run: discovery_desktop_vscode,
            },
            ConformanceCase {
                runtime: "claude-browser",
                capability: Capability::Discovery,
                run: discovery_browser_claude,
            },
            ConformanceCase {
                runtime: "chatgpt-browser",
                capability: Capability::Discovery,
                run: discovery_browser_chatgpt,
            },
            // Row 2: SetupAndRemoval
            ConformanceCase {
                runtime: "claude-code",
                capability: Capability::SetupAndRemoval,
                run: setup_and_removal_claude_code,
            },
            ConformanceCase {
                runtime: "codex",
                capability: Capability::SetupAndRemoval,
                run: setup_and_removal_codex,
            },
            ConformanceCase {
                runtime: "antigravity",
                capability: Capability::SetupAndRemoval,
                run: setup_and_removal_antigravity,
            },
            ConformanceCase {
                runtime: "opencode",
                capability: Capability::SetupAndRemoval,
                run: setup_and_removal_opencode,
            },
            ConformanceCase {
                runtime: "gemini-cli",
                capability: Capability::SetupAndRemoval,
                run: setup_and_removal_mcp_json::<GeminiCli>,
            },
            ConformanceCase {
                runtime: "cursor",
                capability: Capability::SetupAndRemoval,
                run: setup_and_removal_mcp_json::<Cursor>,
            },
            ConformanceCase {
                runtime: "windsurf",
                capability: Capability::SetupAndRemoval,
                run: setup_and_removal_mcp_json::<Windsurf>,
            },
            ConformanceCase {
                runtime: "docker-agent",
                capability: Capability::SetupAndRemoval,
                run: setup_and_removal_docker_agent,
            },
            // Row 3: SelfRegistration
            ConformanceCase {
                runtime: "claude-code",
                capability: Capability::SelfRegistration,
                run: self_registration_claude_code,
            },
            ConformanceCase {
                runtime: "codex",
                capability: Capability::SelfRegistration,
                run: self_registration_codex,
            },
            ConformanceCase {
                runtime: "antigravity",
                capability: Capability::SelfRegistration,
                run: self_registration_antigravity,
            },
            ConformanceCase {
                runtime: "opencode",
                capability: Capability::SelfRegistration,
                run: self_registration_opencode,
            },
            ConformanceCase {
                runtime: "gemini-cli",
                capability: Capability::SelfRegistration,
                run: self_registration_mcp_stdio::<GeminiCli>,
            },
            ConformanceCase {
                runtime: "cursor",
                capability: Capability::SelfRegistration,
                run: self_registration_mcp_stdio::<Cursor>,
            },
            ConformanceCase {
                runtime: "windsurf",
                capability: Capability::SelfRegistration,
                run: self_registration_mcp_stdio::<Windsurf>,
            },
            ConformanceCase {
                runtime: "docker-agent",
                capability: Capability::SelfRegistration,
                run: self_registration_mcp_stdio::<DockerAgent>,
            },
            // Row 4: ModelReport
            ConformanceCase {
                runtime: "claude-code",
                capability: Capability::ModelReport,
                run: model_report_claude_code,
            },
            ConformanceCase {
                runtime: "codex",
                capability: Capability::ModelReport,
                run: model_report_codex,
            },
            ConformanceCase {
                runtime: "antigravity",
                capability: Capability::ModelReport,
                run: model_report_antigravity,
            },
            // Row 5: Roles
            ConformanceCase {
                runtime: "claude-code",
                capability: Capability::Roles,
                run: roles_case::<ClaudeCode>,
            },
            ConformanceCase {
                runtime: "codex",
                capability: Capability::Roles,
                run: roles_case::<Codex>,
            },
            ConformanceCase {
                runtime: "antigravity",
                capability: Capability::Roles,
                run: roles_case::<Antigravity>,
            },
            ConformanceCase {
                runtime: "opencode",
                capability: Capability::Roles,
                run: roles_case::<OpenCode>,
            },
            ConformanceCase {
                runtime: "gemini-cli",
                capability: Capability::Roles,
                run: roles_case::<GeminiCli>,
            },
            ConformanceCase {
                runtime: "cursor",
                capability: Capability::Roles,
                run: roles_case::<Cursor>,
            },
            ConformanceCase {
                runtime: "windsurf",
                capability: Capability::Roles,
                run: roles_case::<Windsurf>,
            },
            ConformanceCase {
                runtime: "docker-agent",
                capability: Capability::Roles,
                run: roles_case::<DockerAgent>,
            },
            // Row 6: EditLeases
            ConformanceCase {
                runtime: "claude-code",
                capability: Capability::EditLeases,
                run: edit_leases_claude_code,
            },
            ConformanceCase {
                runtime: "codex",
                capability: Capability::EditLeases,
                run: edit_leases_codex,
            },
            ConformanceCase {
                runtime: "antigravity",
                capability: Capability::EditLeases,
                run: edit_leases_antigravity,
            },
            ConformanceCase {
                runtime: "opencode",
                capability: Capability::EditLeases,
                run: edit_leases_opencode,
            },
            // Row 7: MidTurnMessages
            ConformanceCase {
                runtime: "claude-code",
                capability: Capability::MidTurnMessages,
                run: mid_turn_claude_code,
            },
            ConformanceCase {
                runtime: "codex",
                capability: Capability::MidTurnMessages,
                run: mid_turn_codex,
            },
            ConformanceCase {
                runtime: "antigravity",
                capability: Capability::MidTurnMessages,
                run: mid_turn_antigravity,
            },
            ConformanceCase {
                runtime: "opencode",
                capability: Capability::MidTurnMessages,
                run: mid_turn_opencode,
            },
            // Row 8: IdleWake
            ConformanceCase {
                runtime: "claude-code",
                capability: Capability::IdleWake,
                run: idle_wake_claude_code,
            },
            ConformanceCase {
                runtime: "codex",
                capability: Capability::IdleWake,
                run: idle_wake_codex,
            },
            ConformanceCase {
                runtime: "antigravity",
                capability: Capability::IdleWake,
                run: idle_wake_antigravity,
            },
            ConformanceCase {
                runtime: "opencode",
                capability: Capability::IdleWake,
                run: idle_wake_opencode,
            },
            // Row 9: ManagedLaunch
            ConformanceCase {
                runtime: "claude-code",
                capability: Capability::ManagedLaunch,
                run: managed_launch_claude_code,
            },
            ConformanceCase {
                runtime: "codex",
                capability: Capability::ManagedLaunch,
                run: managed_launch_codex,
            },
            ConformanceCase {
                runtime: "antigravity",
                capability: Capability::ManagedLaunch,
                run: managed_launch_antigravity,
            },
            // Row 10: TruthfulStatus
            ConformanceCase {
                runtime: "claude-code",
                capability: Capability::TruthfulStatus,
                run: truthful_status_claude_code,
            },
            ConformanceCase {
                runtime: "codex",
                capability: Capability::TruthfulStatus,
                run: truthful_status_codex,
            },
            ConformanceCase {
                runtime: "antigravity",
                capability: Capability::TruthfulStatus,
                run: truthful_status_antigravity,
            },
            ConformanceCase {
                runtime: "opencode",
                capability: Capability::TruthfulStatus,
                run: truthful_status_opencode,
            },
            ConformanceCase {
                runtime: "gemini-cli",
                capability: Capability::TruthfulStatus,
                run: truthful_status_mcp_only::<GeminiCli>,
            },
            ConformanceCase {
                runtime: "cursor",
                capability: Capability::TruthfulStatus,
                run: truthful_status_mcp_only::<Cursor>,
            },
            ConformanceCase {
                runtime: "windsurf",
                capability: Capability::TruthfulStatus,
                run: truthful_status_mcp_only::<Windsurf>,
            },
            ConformanceCase {
                runtime: "docker-agent",
                capability: Capability::TruthfulStatus,
                run: truthful_status_mcp_only::<DockerAgent>,
            },
            // Row 11: ResumeOwnRecord
            ConformanceCase {
                runtime: "claude-code",
                capability: Capability::ResumeOwnRecord,
                run: resume_own_record_claude_code,
            },
            ConformanceCase {
                runtime: "codex",
                capability: Capability::ResumeOwnRecord,
                run: resume_own_record_codex,
            },
            ConformanceCase {
                runtime: "antigravity",
                capability: Capability::ResumeOwnRecord,
                run: resume_own_record_antigravity,
            },
            ConformanceCase {
                runtime: "opencode",
                capability: Capability::ResumeOwnRecord,
                run: resume_own_record_opencode,
            },
        ];

        if cfg!(target_os = "macos") {
            cases.extend([
                ConformanceCase {
                    runtime: "claude-desktop",
                    capability: Capability::Discovery,
                    run: discovery_macos_bundle::<ClaudeDesktop>,
                },
                ConformanceCase {
                    runtime: "codex-desktop",
                    capability: Capability::Discovery,
                    run: discovery_macos_bundle::<CodexDesktop>,
                },
                ConformanceCase {
                    runtime: "chatgpt",
                    capability: Capability::Discovery,
                    run: discovery_macos_bundle::<ChatGptDesktop>,
                },
                ConformanceCase {
                    runtime: "claude-desktop",
                    capability: Capability::SetupAndRemoval,
                    run: setup_and_removal_mcp_json::<ClaudeDesktop>,
                },
                ConformanceCase {
                    runtime: "claude-desktop",
                    capability: Capability::SelfRegistration,
                    run: self_registration_mcp_stdio::<ClaudeDesktop>,
                },
                ConformanceCase {
                    runtime: "claude-desktop",
                    capability: Capability::Roles,
                    run: roles_case::<ClaudeDesktop>,
                },
                ConformanceCase {
                    runtime: "claude-desktop",
                    capability: Capability::TruthfulStatus,
                    run: truthful_status_mcp_only::<ClaudeDesktop>,
                },
            ]);
        }
        cases
    }

    fn verify_catalog_coverage(
        specs: &[RuntimeSpec],
        cases: &[ConformanceCase],
        os: &str,
    ) -> Result<(), String> {
        let mut seen = std::collections::BTreeSet::new();
        for case in cases {
            if !seen.insert((case.runtime, case.capability)) {
                return Err(format!(
                    "duplicate conformance case for ({}, {})",
                    case.runtime, case.capability
                ));
            }
            let Some(spec) = specs.iter().find(|s| s.name == case.runtime) else {
                return Err(format!(
                    "conformance case names unknown runtime {}",
                    case.runtime
                ));
            };
            if !spec.capabilities_on(os).contains(&case.capability) {
                return Err(format!(
                    "conformance case ({}, {}) exists, but {} does not declare it on {os}",
                    case.runtime, case.capability, case.runtime
                ));
            }
        }
        for spec in specs {
            for &cap in spec.capabilities_on(os) {
                if !seen.contains(&(spec.name, cap)) {
                    return Err(format!(
                        "runtime {} declares capability `{cap}` on {os} without a conformance test case",
                        spec.name
                    ));
                }
            }
        }
        Ok(())
    }

    fn meta_every_declared_capability_has_a_case_and_none_is_untested() {
        let cases = cases_for_current_os();
        if let Err(error) = verify_catalog_coverage(RUNTIMES, &cases, std::env::consts::OS) {
            panic!("{error}");
        }

        // Every Capability variant must have at least two passing Supported runtimes.
        for &cap in Capability::ALL {
            let count = cases.iter().filter(|c| c.capability == cap).count();
            assert!(
                count >= 2,
                "capability `{cap}` has only {count} registered conformance case(s)"
            );
        }

        // Mutation check on the meta-gate itself: claiming Capability::ALL on opencode
        // (turning it Supported without ModelReport / ManagedLaunch cases) MUST fail the gate.
        let mut mutated: Vec<RuntimeSpec> = RUNTIMES.to_vec();
        let oc = mutated.iter_mut().find(|r| r.name == "opencode").unwrap();
        oc.capabilities = Capability::ALL;
        oc.linux_capabilities = None;
        let err = verify_catalog_coverage(&mutated, &cases, std::env::consts::OS)
            .expect_err("declaring ModelReport on opencode without a test case must fail");
        assert!(
            err.contains("opencode") && err.contains("model report"),
            "{err}"
        );

        // Likewise, dropping IdleWake for a Supported runtime (antigravity) or Partial
        // runtime (opencode) MUST fail the gate.
        let fewer_agy: Vec<ConformanceCase> = cases
            .iter()
            .copied()
            .filter(|c| !(c.runtime == "antigravity" && c.capability == Capability::IdleWake))
            .collect();
        let err = verify_catalog_coverage(RUNTIMES, &fewer_agy, std::env::consts::OS)
            .expect_err("dropping antigravity IdleWake case must fail");
        assert!(
            err.contains("antigravity") && err.contains("idle wake"),
            "{err}"
        );

        let fewer: Vec<ConformanceCase> = cases
            .iter()
            .copied()
            .filter(|c| !(c.runtime == "opencode" && c.capability == Capability::IdleWake))
            .collect();
        let err = verify_catalog_coverage(RUNTIMES, &fewer, std::env::consts::OS)
            .expect_err("dropping a Partial runtime's case must fail");
        assert!(
            err.contains("opencode") && err.contains("idle wake"),
            "{err}"
        );
    }

    fn run_row(capability: Capability) {
        let env = Env::start();
        let cases: Vec<ConformanceCase> = cases_for_current_os()
            .into_iter()
            .filter(|c| c.capability == capability)
            .collect();
        assert!(!cases.is_empty(), "no cases for {capability}");
        for case in cases {
            (case.run)(&env);
        }
    }

    fn row_01_discovery() {
        run_row(Capability::Discovery);
    }
    fn row_02_setup_and_removal() {
        run_row(Capability::SetupAndRemoval);
    }
    fn row_03_self_registration() {
        run_row(Capability::SelfRegistration);
    }
    fn row_04_model_report() {
        run_row(Capability::ModelReport);
    }
    fn row_05_roles() {
        run_row(Capability::Roles);
    }
    fn row_06_edit_leases() {
        run_row(Capability::EditLeases);
    }
    fn row_07_mid_turn_messages() {
        run_row(Capability::MidTurnMessages);
    }
    fn row_08_idle_wake() {
        run_row(Capability::IdleWake);
    }
    fn row_09_managed_launch() {
        run_row(Capability::ManagedLaunch);
    }
    fn row_10_truthful_status() {
        run_row(Capability::TruthfulStatus);
    }
    fn row_11_resume_own_record() {
        run_row(Capability::ResumeOwnRecord);
    }

    // --- Runtime traits for typed per-runtime cases ---

    trait RuntimeTarget {
        const NAME: &'static str;
        const STANDIN_BIN: &'static str;
        fn session_argv(bin: &Path) -> Vec<String> {
            vec![bin.display().to_string()]
        }
        fn helper_argv(_bin: &Path) -> Option<Vec<String>> {
            None
        }
    }

    struct ClaudeCode;
    impl RuntimeTarget for ClaudeCode {
        const NAME: &'static str = "claude-code";
        const STANDIN_BIN: &'static str = "claude";
        fn helper_argv(bin: &Path) -> Option<Vec<String>> {
            Some(vec![bin.display().to_string(), "daemon".into()])
        }
    }

    struct Codex;
    impl RuntimeTarget for Codex {
        const NAME: &'static str = "codex";
        const STANDIN_BIN: &'static str = "codex";
        fn helper_argv(bin: &Path) -> Option<Vec<String>> {
            Some(vec![bin.display().to_string(), "app-server".into()])
        }
    }

    struct Antigravity;
    impl RuntimeTarget for Antigravity {
        const NAME: &'static str = "antigravity";
        const STANDIN_BIN: &'static str = "agy";
        fn helper_argv(bin: &Path) -> Option<Vec<String>> {
            Some(vec![bin.display().to_string(), "acp".into()])
        }
    }

    struct OpenCode;
    impl RuntimeTarget for OpenCode {
        const NAME: &'static str = "opencode";
        const STANDIN_BIN: &'static str = "opencode";
    }

    struct GeminiCli;
    impl RuntimeTarget for GeminiCli {
        const NAME: &'static str = "gemini-cli";
        const STANDIN_BIN: &'static str = "gemini";
    }

    struct Cursor;
    impl RuntimeTarget for Cursor {
        const NAME: &'static str = "cursor";
        const STANDIN_BIN: &'static str = "cursor-agent";
    }

    struct Windsurf;
    impl RuntimeTarget for Windsurf {
        const NAME: &'static str = "windsurf";
        const STANDIN_BIN: &'static str = "windsurf-standin";
    }

    struct DockerAgent;
    impl RuntimeTarget for DockerAgent {
        const NAME: &'static str = "docker-agent";
        const STANDIN_BIN: &'static str = "docker-agent";
        fn session_argv(bin: &Path) -> Vec<String> {
            vec![bin.display().to_string(), "run".into(), "agent.yaml".into()]
        }
        fn helper_argv(bin: &Path) -> Option<Vec<String>> {
            Some(vec![bin.display().to_string(), "serve".into()])
        }
    }

    struct Copilot;
    impl RuntimeTarget for Copilot {
        const NAME: &'static str = "copilot";
        const STANDIN_BIN: &'static str = "copilot";
    }

    struct Aider;
    impl RuntimeTarget for Aider {
        const NAME: &'static str = "aider";
        const STANDIN_BIN: &'static str = "aider";
    }

    struct Goose;
    impl RuntimeTarget for Goose {
        const NAME: &'static str = "goose";
        const STANDIN_BIN: &'static str = "goose";
    }

    struct Amp;
    impl RuntimeTarget for Amp {
        const NAME: &'static str = "amp";
        const STANDIN_BIN: &'static str = "amp";
    }

    struct ClaudeDesktop;
    impl RuntimeTarget for ClaudeDesktop {
        const NAME: &'static str = "claude-desktop";
        const STANDIN_BIN: &'static str = "claude-desktop-standin";
    }

    struct CodexDesktop;
    impl RuntimeTarget for CodexDesktop {
        const NAME: &'static str = "codex-desktop";
        const STANDIN_BIN: &'static str = "codex-desktop-standin";
    }

    struct ChatGptDesktop;
    impl RuntimeTarget for ChatGptDesktop {
        const NAME: &'static str = "chatgpt";
        const STANDIN_BIN: &'static str = "chatgpt-standin";
    }

    // --- Shared isolated test daemon & helpers ---

    struct Env {
        tmp: tempfile::TempDir,
        state_home: PathBuf,
        machine_home: PathBuf,
        socket: PathBuf,
        bin_dir: PathBuf,
        daemon_bin_dir: PathBuf,
        agentdocker_exe: PathBuf,
        daemon: Child,
        counter: std::sync::atomic::AtomicUsize,
    }

    impl Env {
        fn start() -> Self {
            let tmp = tempfile::Builder::new()
                .prefix("ad-conf-")
                .tempdir_in("/tmp")
                .unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let state_home = root.join("state");
            let machine_home = root.join("machine");
            let socket = root.join("d.sock");
            let bin_dir = root.join("bin");
            let daemon_bin_dir = root.join("daemon-bin");
            let launch_dir = root.join("launches");
            let codex_transcript = root.join("codex-app.jsonl");
            std::fs::create_dir_all(&machine_home).unwrap();
            std::fs::create_dir_all(&bin_dir).unwrap();
            std::fs::create_dir_all(&daemon_bin_dir).unwrap();
            std::fs::create_dir_all(&launch_dir).unwrap();

            // Place separate `agentd` and `agentdocker` links beside each other
            // so `prepare_card_input` finds the companion CLI (`canonicalize() !=`).
            let built = PathBuf::from(env!("CARGO_BIN_EXE_agentdocker"));
            let agentd_exe = daemon_bin_dir.join("agentd");
            let agentdocker_exe = daemon_bin_dir.join("agentdocker");
            link_or_copy(&built, &agentd_exe);
            link_or_copy(&built, &agentdocker_exe);

            // Populate stand-in provider binaries from this test executable.
            let self_exe = std::env::current_exe().unwrap();
            for name in [
                "claude",
                "codex",
                "agy",
                "opencode",
                "gemini",
                "cursor-agent",
                "docker-agent",
                "copilot",
                "aider",
                "goose",
                "amp",
                "windsurf-standin",
                "claude-desktop-standin",
            ] {
                link_or_copy(&self_exe, &bin_dir.join(name));
            }

            let log_path = root.join("daemon.log");
            let log = agentdocker_host::dirs::private_file(&log_path, true, true).unwrap();
            let path_env = format!(
                "{}:{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
                bin_dir.display(),
                daemon_bin_dir.display()
            );
            let mut daemon = Command::new(&agentd_exe)
                .arg("--home")
                .arg(&state_home)
                .arg("--socket")
                .arg(&socket)
                .env_clear()
                .env("HOME", &machine_home)
                .env("PATH", &path_env)
                .env("AGENTDOCKER_HOME", &state_home)
                .env("AGENTDOCKER_SOCKET", &socket)
                .env("AGENTDOCKER_NO_AUTOSTART", "1")
                .env("AGENTDOCKER_NO_NOTIFICATIONS", "1")
                .env("AGENTDOCKER_PERSON_CHECK", "off")
                .env("AGENTDOCKER_AGENT_CHECK", "off")
                .env("AGENTDOCKER_STARTUP_TRACE", "1")
                .env(STANDIN_ENV, "1")
                .env(CODEX_MOCK_ENV, &codex_transcript)
                .env(LAUNCH_DIR_ENV, &launch_dir)
                .env(AGENTDOCKER_EXE_ENV, &agentdocker_exe)
                .env("RUST_LOG", "warn")
                .stdin(Stdio::null())
                .stdout(Stdio::from(log.try_clone().unwrap()))
                .stderr(Stdio::from(log))
                .spawn()
                .unwrap();

            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let last_ping = rpc(&socket, json!({"op": "ping"}));
                if last_ping.as_ref().is_ok_and(|r| r["type"] == "pong") {
                    break;
                }
                if let Err(err) = &last_ping
                    && err.kind() == std::io::ErrorKind::PermissionDenied
                {
                    let _ = daemon.kill();
                    let _ = daemon.wait();
                    panic!("test daemon socket connect denied: {err}");
                }
                if let Some(status) = daemon.try_wait().unwrap() {
                    let log_text = std::fs::read_to_string(&log_path).unwrap_or_default();
                    panic!("test daemon exited prematurely ({status}): {log_text}");
                }
                if Instant::now() >= deadline {
                    let _ = daemon.kill();
                    let _ = daemon.wait();
                    let log_text = std::fs::read_to_string(&log_path).unwrap_or_default();
                    panic!("test daemon did not start (last_ping={last_ping:?}):\n{log_text}");
                }
                std::thread::sleep(Duration::from_millis(20));
            }

            Self {
                tmp,
                state_home,
                machine_home,
                socket,
                bin_dir,
                daemon_bin_dir,
                agentdocker_exe,
                daemon,
                counter: std::sync::atomic::AtomicUsize::new(1),
            }
        }

        fn next_id(&self, prefix: &str) -> String {
            let n = self
                .counter
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            format!("{prefix}-{n}")
        }

        /// Restart through the real CLI in the isolated home. There is no
        /// provider input between snapshots. The existing channel must do
        /// the next delivery by itself, including for a returned record.
        fn restart_with(&self, id: &str) {
            let ping = || self.rpc(json!({"op":"ping"}))["pid"].clone();
            let record = || self.rpc(json!({"op":"inspect", "agent":id}))["agent"].clone();
            let old = ping();
            let before = record();
            let result = Command::new(&self.agentdocker_exe)
                .args(["daemon", "restart"])
                .env_clear()
                .env("HOME", &self.machine_home)
                .env(
                    "PATH",
                    format!(
                        "{}:{}:/usr/bin:/bin",
                        self.bin_dir.display(),
                        self.daemon_bin_dir.display()
                    ),
                )
                .env("AGENTDOCKER_HOME", &self.state_home)
                .env("AGENTDOCKER_SOCKET", &self.socket)
                .env("AGENTDOCKER_NO_AUTOSTART", "1")
                .env("AGENTDOCKER_NO_NOTIFICATIONS", "1")
                .env("AGENTDOCKER_PERSON_CHECK", "off")
                .env("AGENTDOCKER_AGENT_CHECK", "off")
                .env(STANDIN_ENV, "1")
                .env(CODEX_MOCK_ENV, self.tmp.path().join("codex-app.jsonl"))
                .env(LAUNCH_DIR_ENV, self.tmp.path().join("launches"))
                .env(AGENTDOCKER_EXE_ENV, &self.agentdocker_exe)
                .output()
                .unwrap();
            assert!(result.status.success(), "restart {result:?}");
            assert_ne!(ping(), old);
            let after = record();
            assert_eq!(after["id"], id);
            assert!(after["pid"].is_number(), "{after}");
            if before["managed"] == true {
                assert!(before["owner"].is_object(), "{before}");
            }
            for field in [
                "pid",
                "process_started_at",
                "owner",
                "managed",
                "roles",
                "status",
                "session",
                "started_at",
            ] {
                assert_eq!(
                    before[field], after[field],
                    "{field} changed across restart for {id}"
                );
            }
            let ps = self.cli_in(
                &self.machine_home,
                self.tmp.path(),
                &["ps", "--no-discover", "--input-details"],
            );
            assert!(
                ps.status.success() && String::from_utf8_lossy(&ps.stdout).contains(&id[..8]),
                "{ps:?}"
            );
        }

        fn fresh_git_project(&self, prefix: &str) -> PathBuf {
            let dir = self.tmp.path().join(self.next_id(prefix));
            std::fs::create_dir_all(&dir).unwrap();
            let git = |args: &[&str]| {
                let null_cfg = if cfg!(windows) { "NUL" } else { "/dev/null" };
                let out = Command::new("git")
                    .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
                    .args(args)
                    .current_dir(&dir)
                    .env("GIT_CONFIG_GLOBAL", null_cfg)
                    .env("GIT_CONFIG_SYSTEM", null_cfg)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_AUTHOR_NAME", "Test")
                    .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                    .env("GIT_COMMITTER_NAME", "Test")
                    .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                    .stdin(std::process::Stdio::null())
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "git {args:?} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            };
            git(&["init", "-b", "main"]);
            std::fs::write(dir.join("README.md"), "fixture\n").unwrap();
            git(&["add", "README.md"]);
            git(&["commit", "-m", "initial"]);
            dir
        }

        fn rpc(&self, req: Value) -> Value {
            rpc(&self.socket, req).unwrap()
        }

        fn event_cursor(&self) -> Value {
            let first = self.rpc(json!({"op": "resume_events"}));
            assert_eq!(first["type"], "events_ready_at", "{first}");
            first["cursor"].clone()
        }

        fn replay_events_after(&self, cursor: &Value) -> Vec<Value> {
            let mut stream = UnixStream::connect(&self.socket).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            writeln!(
                stream,
                "{}",
                json!({"op": "resume_events", "after": cursor})
            )
            .unwrap();
            let mut reader = BufReader::new(stream);
            let mut events = Vec::new();
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).unwrap();
                assert!(n > 0, "event stream closed before events_caught_up");
                let frame: Value = serde_json::from_str(&line).unwrap();
                match frame["type"].as_str() {
                    Some("events_ready_at") => continue,
                    Some("event_at") => events.push(frame["event"].clone()),
                    Some("events_caught_up") => break,
                    other => panic!("unexpected resume_events frame {other:?}: {frame}"),
                }
            }
            events
        }

        fn cli_in(&self, home: &Path, cwd: &Path, args: &[&str]) -> Output {
            let path_env = format!(
                "{}:{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
                self.bin_dir.display(),
                self.daemon_bin_dir.display()
            );
            Command::new(&self.agentdocker_exe)
                .args(args)
                .current_dir(cwd)
                .env_clear()
                .env("HOME", home)
                .env("PATH", path_env)
                .env("SHELL", "/bin/zsh")
                .env("AGENTDOCKER_HOME", &self.state_home)
                .env("AGENTDOCKER_SOCKET", &self.socket)
                .env("AGENTDOCKER_NO_AUTOSTART", "1")
                .env("AGENTDOCKER_NO_NOTIFICATIONS", "1")
                .output()
                .unwrap()
        }

        fn spawn_driver(&self, bin_name: &str, extra_args: &[&str], cwd: &Path) -> Driver {
            self.spawn_driver_with_env(bin_name, extra_args, &[], cwd)
        }

        fn spawn_driver_with_env(
            &self,
            bin_name: &str,
            extra_args: &[&str],
            extra_env: &[(&str, &str)],
            cwd: &Path,
        ) -> Driver {
            let bin = self.bin_dir.join(bin_name);
            let path_env = format!(
                "{}:{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
                self.bin_dir.display(),
                self.daemon_bin_dir.display()
            );
            let mut cmd = Command::new(&bin);
            cmd.args(extra_args)
                .current_dir(cwd)
                .env_clear()
                .env("HOME", &self.machine_home)
                .env("PATH", path_env)
                .env("AGENTDOCKER_HOME", &self.state_home)
                .env("AGENTDOCKER_SOCKET", &self.socket)
                .env("AGENTDOCKER_NO_AUTOSTART", "1")
                .env("AGENTDOCKER_NO_NOTIFICATIONS", "1")
                .env(STANDIN_ENV, "1")
                .env(DRIVER_ENV, "1")
                .env(AGENTDOCKER_EXE_ENV, &self.agentdocker_exe)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
            let mut child = cmd.spawn().unwrap();
            let stdin = child.stdin.take().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let mut hello = String::new();
            stdout.read_line(&mut hello).unwrap();
            let parsed: Value = serde_json::from_str(&hello).expect("driver hello");
            let pid = parsed["pid"].as_u64().unwrap() as u32;
            Driver {
                child,
                stdin,
                stdout,
                pid,
            }
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            // A normal daemon exit now leaves supervised sessions alive.
            let _ = rpc(
                &self.socket,
                json!({"op":"prepare_daemon_stop","stop_agents":true}),
            );
            let _ = rpc(&self.socket, json!({"op": "shutdown"}));
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.daemon.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    struct Driver {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
        pid: u32,
    }

    impl Driver {
        fn ask(&mut self, cmd: &Value) -> Value {
            writeln!(self.stdin, "{cmd}").unwrap();
            self.stdin.flush().unwrap();
            let mut line = String::new();
            let n = self.stdout.read_line(&mut line).unwrap();
            assert!(n > 0, "driver exited unexpectedly on {cmd}");
            serde_json::from_str(&line).unwrap()
        }
    }

    impl Drop for Driver {
        fn drop(&mut self) {
            let _ = writeln!(self.stdin, r#"{{"kind":"exit"}}"#);
            let _ = self.stdin.flush();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn link_or_copy(src: &Path, dst: &Path) {
        if std::fs::hard_link(src, dst).is_err() {
            std::fs::copy(src, dst).unwrap();
        }
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn rpc(socket: &Path, request: Value) -> std::io::Result<Value> {
        let mut stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(Duration::from_secs(15)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        writeln!(stream, "{request}")?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line)?;
        serde_json::from_str(&line).map_err(std::io::Error::other)
    }

    // --- Row 1: Discovery ---

    fn discovery_cli_and_proc<T: RuntimeTarget>(env: &Env) {
        let spec = spec(T::NAME).unwrap();
        let home = env.tmp.path().join(env.next_id("disc-home"));
        std::fs::create_dir_all(&home).unwrap();
        let mut roots = Roots::bare(&home);
        roots.path = vec![env.bin_dir.clone()];
        let info = runtimes::inspect(spec, &roots, "agentdocker").unwrap();
        assert!(info.installed(), "{} CLI must be discovered", T::NAME);
        assert!(info.cli.is_some(), "{} CLI path populated", T::NAME);
        assert_eq!(info.support_tier, spec.support_tier());
        assert_eq!(info.missing_capabilities, spec.missing_capabilities());

        let bin = env.bin_dir.join(T::STANDIN_BIN);
        let argv = T::session_argv(&bin);
        assert_eq!(
            procinfo::runtime_of(&argv),
            Some(T::NAME),
            "{} session argv {argv:?} must map to {}",
            T::NAME,
            T::NAME
        );
        if let Some(helper) = T::helper_argv(&bin) {
            assert_eq!(
                procinfo::runtime_of(&helper),
                None,
                "{} helper {helper:?} must not be discovered as a session",
                T::NAME
            );
            assert_eq!(
                procinfo::helper_of(&helper).map(|h| h.runtime),
                Some(T::NAME),
                "{} helper {helper:?} must be identified by helper_of",
                T::NAME
            );
        }
    }

    fn discovery_desktop_app(env: &Env, name: &str) {
        let spec = spec(name).unwrap();
        let home = env.tmp.path().join(env.next_id("disc-desk"));
        std::fs::create_dir_all(&home).unwrap();
        let mut roots = Roots::bare(&home);
        if cfg!(target_os = "macos") {
            let apps = home.join("Applications");
            let (bundle, _) = spec.apps[0];
            std::fs::create_dir_all(apps.join(bundle)).unwrap();
            roots.app_dirs = vec![apps];
        } else {
            let xdg = home.join(".local/share/applications");
            std::fs::create_dir_all(&xdg).unwrap();
            let (id, label) = spec.linux_apps[0];
            std::fs::write(
                xdg.join(id),
                format!("[Desktop Entry]\nType=Application\nName={label}\nExec=/usr/bin/true\n"),
            )
            .unwrap();
            roots.desktop_dirs = vec![xdg];
        }
        let info = runtimes::inspect(spec, &roots, "agentdocker").unwrap();
        assert!(info.installed(), "{name} desktop app must be discovered");
        assert_eq!(info.apps.len(), 1, "{info:?}");
    }

    fn discovery_desktop_windsurf(env: &Env) {
        discovery_desktop_app(env, "windsurf");
    }

    fn discovery_desktop_vscode(env: &Env) {
        discovery_desktop_app(env, "vscode");
    }

    fn discovery_macos_bundle<T: RuntimeTarget>(env: &Env) {
        discovery_desktop_app(env, T::NAME);
    }

    fn discovery_browser(env: &Env, name: &str) {
        let spec = spec(name).unwrap();
        let home = env.tmp.path().join(env.next_id("disc-browser"));
        let chrome = if cfg!(target_os = "macos") {
            home.join("Library/Application Support/Google/Chrome")
        } else {
            home.join(".config/google-chrome")
        };
        let ext_dir = chrome
            .join("Default/Extensions")
            .join(spec.extensions[0].id)
            .join("1.2.3_0");
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(
            ext_dir.join("manifest.json"),
            r#"{"manifest_version": 3, "name": "Ext", "version": "1.2.3"}"#,
        )
        .unwrap();
        let roots = Roots::bare(&home);
        let info = runtimes::inspect(spec, &roots, "agentdocker").unwrap();
        assert!(info.installed() && info.in_browser(), "{info:?}");
        assert_eq!(info.extensions.len(), 1, "{info:?}");
    }

    fn discovery_browser_claude(env: &Env) {
        discovery_browser(env, "claude-browser");
    }

    fn discovery_browser_chatgpt(env: &Env) {
        discovery_browser(env, "chatgpt-browser");
    }

    // --- Row 2: SetupAndRemoval ---

    fn isolated_setup_cli(env: &Env, home: &Path, state_home: &Path, args: &[&str]) -> Output {
        Command::new(&env.agentdocker_exe)
            .args(args)
            .current_dir(home)
            .env_clear()
            .env("HOME", home)
            .env("AGENTDOCKER_HOME", state_home)
            .env("AGENTDOCKER_NO_AUTOSTART", "1")
            .env("AGENTDOCKER_NO_NOTIFICATIONS", "1")
            .env(STANDIN_ENV, "1")
            .env("SHELL", "/bin/zsh")
            .env("PATH", format!("{}:/usr/bin:/bin", env.bin_dir.display()))
            .output()
            .unwrap()
    }

    fn assert_no_leftovers(env: &Env, home: &Path, state_home: &Path) {
        let out = isolated_setup_cli(env, home, state_home, &["setup", "--leftovers", "--json"]);
        assert!(
            out.status.success(),
            "setup --leftovers failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let leftovers = report["leftovers"]
            .as_array()
            .or_else(|| report.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(
            leftovers.is_empty(),
            "expected zero leftovers, got {report}"
        );
    }

    fn setup_and_removal_claude_code(env: &Env) {
        let sub = env.tmp.path().join(env.next_id("setup-claude"));
        let home = sub.join("home");
        let state = sub.join("state");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let mcp_path = home.join(".claude.json");
        let hooks_path = home.join(".claude/settings.json");
        let mcp_before = "{\n  \"mcpServers\": {\n    \"keep\": {\n      \"args\": [],\n      \"command\": \"/bin/echo\"\n    }\n  }\n}\n";
        let hooks_before = "{\n  \"theme\": \"dark\"\n}\n";
        std::fs::write(&mcp_path, mcp_before).unwrap();
        std::fs::write(&hooks_path, hooks_before).unwrap();

        let out = isolated_setup_cli(env, &home, &state, &["setup", "claude-code"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let info = runtimes::inspect(
            spec("claude-code").unwrap(),
            &Roots::bare(&home),
            "agentdocker",
        )
        .unwrap();
        assert_eq!((info.mcp, info.hooks), (Wiring::Wired, Wiring::Wired));

        let rem = isolated_setup_cli(env, &home, &state, &["setup", "--remove", "claude-code"]);
        assert!(
            rem.status.success(),
            "{}",
            String::from_utf8_lossy(&rem.stderr)
        );
        assert_eq!(std::fs::read_to_string(&mcp_path).unwrap(), mcp_before);
        assert_eq!(std::fs::read_to_string(&hooks_path).unwrap(), hooks_before);
        assert!(!home.join(".claude/skills/agentdocker/SKILL.md").exists());
        assert_no_leftovers(env, &home, &state);
    }

    fn setup_and_removal_codex(env: &Env) {
        let sub = env.tmp.path().join(env.next_id("setup-codex"));
        let home = sub.join("home");
        let state = sub.join("state");
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let config_path = home.join(".codex/config.toml");
        let before = "# Keep comment\nmodel = \"gpt-5.4\"\n";
        std::fs::write(&config_path, before).unwrap();

        let out = isolated_setup_cli(env, &home, &state, &["setup", "codex"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let info =
            runtimes::inspect(spec("codex").unwrap(), &Roots::bare(&home), "agentdocker").unwrap();
        assert_eq!(info.mcp, Wiring::Wired);
        assert!(home.join(".codex/hooks.json").is_file());

        let rem = isolated_setup_cli(env, &home, &state, &["setup", "--remove", "codex"]);
        assert!(
            rem.status.success(),
            "{}",
            String::from_utf8_lossy(&rem.stderr)
        );
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), before);
        assert!(!home.join(".codex/hooks.json").exists());
        assert!(!home.join(".codex/skills/agentdocker/SKILL.md").exists());
        assert_no_leftovers(env, &home, &state);
    }

    fn setup_and_removal_antigravity(env: &Env) {
        let sub = env.tmp.path().join(env.next_id("setup-agy"));
        let home = sub.join("home");
        let state = sub.join("state");
        std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
        let mcp_path = home.join(".gemini/config/mcp_config.json");
        let hooks_path = home.join(".gemini/config/hooks.json");
        let mcp_before = "{\n  \"mcpServers\": {\n    \"other\": {\n      \"command\": \"/bin/true\",\n      \"args\": []\n    }\n  }\n}\n";
        let hooks_before = "{\n  \"mine\": {\n    \"Stop\": []\n  }\n}\n";
        std::fs::write(&mcp_path, mcp_before).unwrap();
        std::fs::write(&hooks_path, hooks_before).unwrap();

        let out = isolated_setup_cli(env, &home, &state, &["setup", "antigravity"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let info = runtimes::inspect(
            spec("antigravity").unwrap(),
            &Roots::bare(&home),
            "agentdocker",
        )
        .unwrap();
        assert_eq!((info.mcp, info.hooks), (Wiring::Wired, Wiring::Wired));

        let rem = isolated_setup_cli(env, &home, &state, &["setup", "--remove", "antigravity"]);
        assert!(
            rem.status.success(),
            "{}",
            String::from_utf8_lossy(&rem.stderr)
        );
        assert_eq!(std::fs::read_to_string(&mcp_path).unwrap(), mcp_before);
        assert_eq!(std::fs::read_to_string(&hooks_path).unwrap(), hooks_before);
        assert_no_leftovers(env, &home, &state);
    }

    fn setup_and_removal_opencode(env: &Env) {
        let sub = env.tmp.path().join(env.next_id("setup-opencode"));
        let home = sub.join("home");
        let state = sub.join("state");
        std::fs::create_dir_all(home.join(".config/opencode")).unwrap();
        let mcp_path = home.join(".config/opencode/opencode.json");
        let plugin_path = home.join(".config/opencode/plugins/agentdocker.js");
        let before = "{\n  \"$schema\": \"https://opencode.ai/config.json\",\n  \"mcp\": {\n    \"keep\": {\n      \"type\": \"local\",\n      \"command\": [\n        \"/bin/true\"\n      ],\n      \"enabled\": true\n    }\n  }\n}\n";
        std::fs::write(&mcp_path, before).unwrap();

        let out = isolated_setup_cli(env, &home, &state, &["setup", "opencode"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let info = runtimes::inspect(
            spec("opencode").unwrap(),
            &Roots::bare(&home),
            "agentdocker",
        )
        .unwrap();
        assert_eq!(info.mcp, Wiring::Wired);
        assert!(plugin_path.is_file(), "OpenCode JS plugin installed");

        let rem = isolated_setup_cli(env, &home, &state, &["setup", "--remove", "opencode"]);
        assert!(
            rem.status.success(),
            "{}",
            String::from_utf8_lossy(&rem.stderr)
        );
        assert_eq!(std::fs::read_to_string(&mcp_path).unwrap(), before);
        assert!(!plugin_path.exists());
        assert_no_leftovers(env, &home, &state);
    }

    fn setup_and_removal_mcp_json<T: RuntimeTarget>(env: &Env) {
        let rt_spec = spec(T::NAME).unwrap();
        let sub = env
            .tmp
            .path()
            .join(env.next_id(&format!("setup-{}", T::NAME)));
        let home = sub.join("home");
        let state = sub.join("state");
        std::fs::create_dir_all(&home).unwrap();
        let roots = Roots::bare(&home);
        let mcp_path = runtimes::mcp_config_path(rt_spec, &roots).expect("MCP path");
        std::fs::create_dir_all(mcp_path.parent().unwrap()).unwrap();
        let before = "{\n  \"mcpServers\": {\n    \"keep\": {\n      \"command\": \"/bin/true\",\n      \"args\": []\n    }\n  }\n}\n";
        std::fs::write(&mcp_path, before).unwrap();

        let out = isolated_setup_cli(env, &home, &state, &["setup", T::NAME]);
        assert!(
            out.status.success(),
            "{}: {}",
            T::NAME,
            String::from_utf8_lossy(&out.stderr)
        );
        let info = runtimes::inspect(rt_spec, &roots, "agentdocker").unwrap();
        assert_eq!(info.mcp, Wiring::Wired, "{}", T::NAME);

        let rem = isolated_setup_cli(env, &home, &state, &["setup", "--remove", T::NAME]);
        assert!(
            rem.status.success(),
            "{}: {}",
            T::NAME,
            String::from_utf8_lossy(&rem.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(&mcp_path).unwrap(),
            before,
            "{}",
            T::NAME
        );
        assert_no_leftovers(env, &home, &state);
    }

    fn setup_and_removal_docker_agent(env: &Env) {
        let sub = env.tmp.path().join(env.next_id("setup-docker-agent"));
        let home = sub.join("home");
        let state = sub.join("state");
        std::fs::create_dir_all(&home).unwrap();
        let agent_yaml = home.join("agent.yaml");
        let before = "agents:\n  root:\n    model: anthropic/claude-sonnet-4-0\n    instruction: Keep exact bytes\n";
        std::fs::write(&agent_yaml, before).unwrap();
        let yaml_arg = agent_yaml.display().to_string();

        let out = isolated_setup_cli(
            env,
            &home,
            &state,
            &["setup", "docker-agent", "--agent", &yaml_arg],
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let wired = std::fs::read_to_string(&agent_yaml).unwrap();
        assert!(
            wired.contains("--runtime") && wired.contains("docker-agent"),
            "{wired}"
        );

        let rem = isolated_setup_cli(
            env,
            &home,
            &state,
            &["setup", "--remove", "docker-agent", "--agent", &yaml_arg],
        );
        assert!(
            rem.status.success(),
            "{}",
            String::from_utf8_lossy(&rem.stderr)
        );
        assert_eq!(std::fs::read_to_string(&agent_yaml).unwrap(), before);
        assert_no_leftovers(env, &home, &state);
    }

    // --- Row 3: SelfRegistration ---

    fn find_live_agent(env: &Env, runtime: &str, pid_or_session: &str) -> Value {
        let list = env.rpc(json!({"op": "list", "all": false}));
        list["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| {
                a["spec"]["runtime"] == runtime
                    && (a["spec"]["labels"]["session_id"] == pid_or_session
                        || a["id"] == pid_or_session
                        || a["pid"]
                            .as_u64()
                            .is_some_and(|p| p.to_string() == pid_or_session))
            })
            .unwrap_or_else(|| {
                panic!("no live {runtime} agent matching {pid_or_session} in {list}")
            })
            .clone()
    }

    fn self_registration_claude_code(env: &Env) {
        let proj = env.fresh_git_project("reg-claude");
        let mut drv = env.spawn_driver("claude", &[], &proj);
        let sid = env.next_id("claude-sess");
        let res = drv.ask(&json!({
            "kind": "hook",
            "runtime": "claude-code",
            "cwd": proj,
            "event": {
                "hook_event_name": "SessionStart",
                "session_id": sid,
                "cwd": proj,
            }
        }));
        assert_eq!(res["status"], 0, "{res}");
        let agent = find_live_agent(env, "claude-code", &sid);
        assert_eq!(agent["status"]["state"], "running", "{agent}");
    }

    fn self_registration_codex(env: &Env) {
        let proj = env.fresh_git_project("reg-codex");
        let mut drv = env.spawn_driver("codex", &[], &proj);
        let sid = env.next_id("codex-sess");
        let res = drv.ask(&json!({
            "kind": "hook",
            "runtime": "codex",
            "cwd": proj,
            "event": {
                "hook_event_name": "SessionStart",
                "session_id": sid,
                "cwd": proj,
            }
        }));
        assert_eq!(res["status"], 0, "{res}");
        let agent = find_live_agent(env, "codex", &sid);
        assert_eq!(agent["status"]["state"], "running", "{agent}");
    }

    fn self_registration_antigravity(env: &Env) {
        let proj = env.fresh_git_project("reg-agy");
        let mut drv = env.spawn_driver("agy", &[], &proj);
        let cid = env.next_id("agy-conv");
        let res = drv.ask(&json!({
            "kind": "hook",
            "runtime": "antigravity",
            "cwd": proj,
            "event": {
                "hookEventName": "SessionStart",
                "conversationId": cid,
                "cwd": proj,
            }
        }));
        assert_eq!(res["status"], 0, "{res}");
        let agent = find_live_agent(env, "antigravity", &cid);
        assert_eq!(agent["status"]["state"], "running", "{agent}");
    }

    fn run_opencode_js(env: &Env, proj: &Path, script_body: &str) -> Value {
        let plugin_dir = env.tmp.path().join(env.next_id("oc-plugin"));
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let raw_js = include_str!("../opencode/agentdocker.js");
        let exe_quoted = serde_json::to_string(&env.agentdocker_exe.to_string_lossy()).unwrap();
        let plugin_js = raw_js.replace("\"__AGENTDOCKER__\"", &exe_quoted);
        let plugin_path = plugin_dir.join("agentdocker.js");
        std::fs::write(&plugin_path, plugin_js).unwrap();
        let runner = format!(
            r#"
            import net from "node:net";
            import {{ AgentDocker }} from {};
            const rpc = (req) => new Promise((resolve, reject) => {{
              const sock = net.createConnection(process.env.AGENTDOCKER_SOCKET, () => {{
                sock.write(JSON.stringify(req) + "\n");
              }});
              let buf = "";
              sock.setEncoding("utf8");
              sock.on("data", (chunk) => {{
                buf += chunk;
                const nl = buf.indexOf("\n");
                if (nl >= 0) {{
                  sock.destroy();
                  resolve(JSON.parse(buf.slice(0, nl)));
                }}
              }});
              sock.on("error", reject);
            }});
            {}
            "#,
            serde_json::to_string(&plugin_path.to_string_lossy()).unwrap(),
            script_body
        );
        let path_env = format!(
            "{}:{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
            env.bin_dir.display(),
            env.daemon_bin_dir.display()
        );
        let out = Command::new("node")
            .args(["--input-type=module", "-e", &runner])
            .current_dir(proj)
            .env_clear()
            .env("HOME", &env.machine_home)
            .env("PATH", path_env)
            .env("AGENTDOCKER_HOME", &env.state_home)
            .env("AGENTDOCKER_SOCKET", &env.socket)
            .env("AGENTDOCKER_NO_AUTOSTART", "1")
            .env("AGENTDOCKER_NO_NOTIFICATIONS", "1")
            .output()
            .unwrap_or_else(|err| {
                panic!(
                    "Node.js (`node`) is required on PATH to run OpenCode plugin conformance tests \
                     (see CLAUDE.md and docs/TESTING-AND-BENCHMARKS.md): {err}"
                )
            });
        assert!(
            out.status.success(),
            "opencode plugin runner failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let last = String::from_utf8_lossy(&out.stdout)
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("{}")
            .to_owned();
        serde_json::from_str(&last).unwrap()
    }

    fn self_registration_opencode(env: &Env) {
        let proj = env.fresh_git_project("reg-opencode");
        let sid = env.next_id("oc-sess");
        let script = format!(
            r#"
            const hooks = await AgentDocker({{
              directory: {dir},
              client: {{ session: {{ promptAsync: async () => ({{}}) }} }}
            }});
            const out = {{ system: [] }};
            await hooks["experimental.chat.system.transform"]({{ sessionID: {sid} }}, out);
            const listed = await rpc({{ op: "list", all: false }});
            const me = listed.agents.find((a) => a.spec?.labels?.session_id === {sid});
            await hooks.event({{ event: {{ type: "session.deleted", properties: {{ sessionID: {sid} }} }} }});
            console.log(JSON.stringify({{ systemLen: out.system.length, me }}));
            "#,
            dir = serde_json::to_string(&proj.to_string_lossy()).unwrap(),
            sid = serde_json::to_string(&sid).unwrap(),
        );
        let res = run_opencode_js(env, &proj, &script);
        assert!(res["systemLen"].as_u64().unwrap() >= 1);
        assert_eq!(res["me"]["spec"]["runtime"], "opencode", "{res}");
        assert_eq!(res["me"]["status"]["state"], "running", "{res}");
    }

    fn self_registration_mcp_stdio<T: RuntimeTarget>(env: &Env) {
        let proj = env.fresh_git_project(&format!("reg-{}", T::NAME));
        let mut drv = env.spawn_driver(T::STANDIN_BIN, &[], &proj);
        let res = drv.ask(&json!({
            "kind": "mcp_whoami",
            "runtime": T::NAME,
            "cwd": proj,
        }));
        let text = res["whoami"]["result"]["content"][0]["text"]
            .as_str()
            .expect("whoami text");
        let who: Value = serde_json::from_str(text).unwrap();
        assert_eq!(who["runtime"], T::NAME, "{who}");
        let agent = find_live_agent(env, T::NAME, who["id"].as_str().unwrap());
        assert_eq!(agent["pid"].as_u64().unwrap() as u32, drv.pid);
    }

    // --- Row 4: ModelReport ---

    fn model_report_claude_code(env: &Env) {
        let proj = env.fresh_git_project("model-claude");
        let mut drv = env.spawn_driver("claude", &[], &proj);
        let sid = env.next_id("claude-model");
        drv.ask(&json!({
            "kind": "hook",
            "runtime": "claude-code",
            "cwd": proj,
            "event": {
                "hook_event_name": "SessionStart",
                "session_id": sid,
                "cwd": proj,
                "model": "claude-sonnet-4-6",
            }
        }));
        let agent = find_live_agent(env, "claude-code", &sid);
        assert_eq!(
            agent["reported_model"]["model"], "claude-sonnet-4-6",
            "{agent}"
        );
        assert_eq!(agent["reported_model"]["source"], "claude_hook", "{agent}");

        // Also verify mid-session model switch reported from transcript_path on Stop.
        let transcript = proj.join("session.jsonl");
        std::fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({
                    "type": "assistant",
                    "sessionId": sid,
                    "message": {"id": "msg_2", "model": "claude-opus-4-6"},
                })
            ),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        drv.ask(&json!({
            "kind": "hook",
            "runtime": "claude-code",
            "cwd": proj,
            "event": {
                "hook_event_name": "Stop",
                "session_id": sid,
                "cwd": proj,
                "transcript_path": transcript,
            }
        }));
        let after = find_live_agent(env, "claude-code", &sid);
        assert_eq!(
            after["reported_model"]["model"], "claude-opus-4-6",
            "{after}"
        );
    }

    fn model_report_codex(env: &Env) {
        let proj = env.fresh_git_project("model-codex");
        let mut drv = env.spawn_driver("codex", &[], &proj);
        let sid = env.next_id("codex-model");
        drv.ask(&json!({
            "kind": "hook",
            "runtime": "codex",
            "cwd": proj,
            "event": {
                "hook_event_name": "SessionStart",
                "session_id": sid,
                "cwd": proj,
            }
        }));
        drv.ask(&json!({
            "kind": "hook",
            "runtime": "codex",
            "cwd": proj,
            "event": {
                "hook_event_name": "UserPromptSubmit",
                "session_id": sid,
                "cwd": proj,
                "model": "gpt-5.4",
                "turn_id": "turn-1",
                "prompt": "hello",
            }
        }));
        let agent = find_live_agent(env, "codex", &sid);
        assert_eq!(agent["reported_model"]["model"], "gpt-5.4", "{agent}");
        assert_eq!(agent["reported_model"]["source"], "codex_hook", "{agent}");
    }

    fn model_report_antigravity(env: &Env) {
        let proj = env.fresh_git_project("model-agy");
        let mut drv = env.spawn_driver("agy", &[], &proj);
        let cid = env.next_id("agy-model");
        drv.ask(&json!({
            "kind": "hook",
            "runtime": "antigravity",
            "cwd": proj,
            "event": {
                "hookEventName": "PreInvocation",
                "conversationId": cid,
                "cwd": proj,
                "invocationNum": 0,
                "initialNumSteps": 1,
                "modelName": "gemini-3.1-pro",
                "lastUserInput": "hello",
            }
        }));
        let agent = find_live_agent(env, "antigravity", &cid);
        assert_eq!(
            agent["reported_model"]["model"], "gemini-3.1-pro",
            "{agent}"
        );
        assert_eq!(
            agent["reported_model"]["source"], "antigravity_hook",
            "{agent}"
        );
    }

    // --- Row 5: Roles ---

    fn roles_case<T: RuntimeTarget>(env: &Env) {
        let proj = env.fresh_git_project(&format!("roles-{}", T::NAME));
        let mut drv = env.spawn_driver(T::STANDIN_BIN, &[], &proj);
        let first = drv.ask(&json!({
            "kind": "mcp_whoami",
            "runtime": T::NAME,
            "cwd": proj,
        }));
        let who: Value = serde_json::from_str(
            first["whoami"]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let id = who["id"].as_str().unwrap().to_owned();

        // Configure `reviewer` role's tool allow-list (excluding `create_worktree`) and assign it.
        let saved = env.rpc(json!({
            "op": "role_save",
            "from": "user",
            "project": proj,
            "role": "reviewer",
            "name": "Reviewer",
            "tools": ["review", "review_verdict"],
        }));
        assert_eq!(saved["type"], "role_def", "{saved}");

        let assigned = env.rpc(json!({
            "op": "role_assign",
            "from": "user",
            "agent": id,
            "add": ["reviewer"],
            "remove": [],
        }));
        assert_eq!(assigned["type"], "agent", "{assigned}");
        assert_eq!(assigned["agent"]["spec"]["labels"]["role"], "reviewer");

        // Send a message to `role:reviewer` in the same project and confirm delivery to this agent.
        let peer = env.rpc(json!({
            "op": "register",
            "spec": {
                "name": env.next_id("sender"),
                "runtime": "custom",
                "workdir": proj,
            }
        }));
        let peer_id = peer["agent"]["id"].as_str().unwrap();
        let sent = env.rpc(json!({
            "op": "send",
            "from": peer_id,
            "to": "role:reviewer",
            "kind": "question",
            "payload": {"text": "Please review head abc"},
        }));
        assert_eq!(sent["type"], "sent", "{sent}");

        let inbox = env.rpc(json!({"op": "inbox", "agent": id, "drain": false}));
        let found = inbox["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["payload"]["text"] == "Please review head abc");
        assert!(
            found,
            "{} holder must receive role:reviewer message: {inbox}",
            T::NAME
        );

        // Verify MCP role tool-limit enforcement on that runtime's session.
        let probe = drv.ask(&json!({
            "kind": "mcp_role_probe",
            "runtime": T::NAME,
            "cwd": proj,
        }));
        assert!(
            probe["denied"]["error"]["code"] == json!(-32602)
                || probe["denied"]["result"]["isError"] == json!(true),
            "{} reviewer session must be refused create_worktree: {probe}",
            T::NAME
        );
    }

    // --- Row 6: EditLeases ---

    fn register_peer_holding(env: &Env, proj: &Path, target: &Path) -> (String, String) {
        let peer = env.rpc(json!({
            "op": "register",
            "spec": {
                "name": env.next_id("holder"),
                "runtime": "custom",
                "workdir": proj,
            }
        }));
        let peer_id = peer["agent"]["id"].as_str().unwrap().to_owned();
        let claim = env.rpc(json!({
            "op": "claim",
            "agent": peer_id,
            "resource": format!("path:{}", target.display()),
            "mode": "exclusive",
            "ttl_secs": 300,
            "note": "peer editing target",
        }));
        assert_eq!(claim["type"], "lease", "{claim}");
        let lease_id = claim["lease"]["id"].as_str().unwrap().to_owned();
        (peer_id, lease_id)
    }

    /// Exercise the launch wrapper and its inherited identity as well as
    /// the plain driver. In particular, Codex hooks must run under the
    /// supervised app-server for the bridge's ownership check to pass.
    fn managed_edit_leases(env: &Env, runtime: &str) {
        // A task in a Git repository starts in a new worktree. Use a plain
        // directory so the peer and the launch edit the very same file.
        let proj = env.tmp.path().join(env.next_id("managed-edit"));
        std::fs::create_dir(&proj).unwrap();
        let proj = proj.canonicalize().unwrap();
        if runtime == "antigravity" {
            trust_antigravity(env, &proj);
        } else if runtime == "codex" {
            std::fs::create_dir_all(env.machine_home.join(".codex")).unwrap();
        }
        let target = proj.join("README.md");
        std::fs::write(&target, "fixture\n").unwrap();
        let (peer, lease) = register_peer_holding(env, &proj, &target);
        let holder = env.rpc(json!({"op":"inspect", "agent":peer}));
        let listener = UnixListener::bind(proj.join(HOOK_SOCKET)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let card = create_ready_card(env, &proj, "Check a managed edit");
        let started = env.rpc(json!({
            "op":"task_start", "from":"user", "task":card, "runtime":runtime, "workdir":proj,
        }));
        assert_eq!(started["type"], "agent", "{started}");
        let owner = &started["agent"]["id"];
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(25))
                }
                Err(e) => {
                    let log = env.rpc(json!({"op":"logs","agent":owner,"tail":8}));
                    panic!("{runtime} managed provider did not connect: {e}: {log}")
                }
            }
        };
        // On macOS accept inherits the listener's nonblocking flag.
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut driver = BufReader::new(stream);
        let mut hello = String::new();
        driver.read_line(&mut hello).unwrap();
        let sid = env.next_id("managed-edit");
        let event = match runtime {
            "codex" => json!({
                "hook_event_name":"PreToolUse", "session_id":sid, "cwd":proj,
                "tool_name":"apply_patch",
                "tool_input":{"command":"*** Begin Patch\n*** Update File: README.md\n@@\n-fixture\n+updated\n*** End Patch"}
            }),
            "claude-code" => json!({
                "hook_event_name":"PreToolUse", "session_id":sid, "cwd":proj,
                "tool_name":"Edit", "tool_input":{"file_path":target}
            }),
            "antigravity" => json!({
                "hookEventName":"PreToolUse", "conversationId":sid, "cwd":proj,
                "toolCall":{"name":"edit_file", "args":{"Path":target}}
            }),
            _ => unreachable!(),
        };
        let cmd = json!({"kind":"hook","runtime":runtime,"cwd":proj,"event":event});
        let mut edit = || {
            writeln!(driver.get_mut(), "{cmd}").unwrap();
            let mut line = String::new();
            driver.read_line(&mut line).unwrap();
            let reply: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(reply["status"], 0, "{runtime}: {reply}");
            let text = reply["stdout"].as_str().unwrap();
            if text.is_empty() {
                json!({})
            } else {
                serde_json::from_str(text).unwrap_or_else(|e| panic!("{runtime}: {e}: {reply}"))
            }
        };
        let denied = edit();
        if runtime == "antigravity" {
            assert_eq!(denied["decision"], "deny", "{denied}");
        } else {
            let out = &denied["hookSpecificOutput"];
            assert_eq!(out["permissionDecision"], "deny", "{runtime}: {denied}");
            let reason = out["permissionDecisionReason"].as_str().unwrap();
            assert!(
                reason.contains(holder["agent"]["spec"]["name"].as_str().unwrap()),
                "{reason}"
            );
            assert!(reason.contains("peer editing target"), "{reason}");
        }
        let released = env.rpc(json!({"op":"release","agent":peer,"lease":lease}));
        assert_eq!(released["type"], "lease", "{released}");
        let allowed = edit();
        assert_ne!(allowed["decision"], "deny", "{allowed}");
        assert_ne!(
            allowed["hookSpecificOutput"]["permissionDecision"], "deny",
            "{allowed}"
        );
        let leases = env.rpc(json!({"op":"leases","agent":owner}));
        let resource = format!("path:{}", target.display());
        let lease = leases["leases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["resource"] == resource)
            .unwrap_or_else(|| panic!("{runtime} did not claim {resource}: {leases}"));
        assert_eq!(lease["holder"], *owner);
        assert_eq!(lease["automatic"], true);
        assert_eq!(lease["mode"], "exclusive");
        if runtime == "codex" {
            let name = started["agent"]["spec"]["name"].as_str().unwrap();
            assert_eq!(lease["note"], format!("editing in Codex session {name}"));
            let lease: agentdocker_core::Lease = serde_json::from_value(lease.clone()).unwrap();
            assert_eq!((lease.expires_at - lease.acquired_at).num_seconds(), 600);
        }
        drop(driver);
        env.rpc(json!({"op":"stop","agent":owner,"force":true}));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let all = env.rpc(json!({"op":"leases"}));
            if !all["leases"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l["holder"] == *owner)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "lease survived {runtime} exit: {all}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn edit_leases_claude_code(env: &Env) {
        managed_edit_leases(env, "claude-code");
        let proj = env.fresh_git_project("lease-claude");
        let target = proj.join("README.md").canonicalize().unwrap();
        let (peer, lease_id) = register_peer_holding(env, &proj, &target);

        let mut drv = env.spawn_driver("claude", &[], &proj);
        let sid = env.next_id("claude-lease");
        let denied = drv.ask(&json!({
            "kind": "hook",
            "runtime": "claude-code",
            "cwd": proj,
            "event": {
                "hook_event_name": "PreToolUse",
                "session_id": sid,
                "cwd": proj,
                "tool_name": "Edit",
                "tool_input": {"file_path": target},
            }
        }));
        let out: Value = serde_json::from_str(denied["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(
            out["hookSpecificOutput"]["permissionDecision"], "deny",
            "{out}"
        );

        let rel = env.rpc(json!({"op": "release", "agent": peer, "lease": lease_id}));
        assert_eq!(rel["type"], "lease", "{rel}");
        let allowed = drv.ask(&json!({
            "kind": "hook",
            "runtime": "claude-code",
            "cwd": proj,
            "event": {
                "hook_event_name": "PreToolUse",
                "session_id": sid,
                "cwd": proj,
                "tool_name": "Edit",
                "tool_input": {"file_path": target},
            }
        }));
        assert_eq!(allowed["status"], 0, "{allowed}");
        let agent = find_live_agent(env, "claude-code", &sid);
        let leases = env.rpc(json!({"op": "leases", "agent": agent["id"]}));
        assert!(
            !leases["leases"].as_array().unwrap().is_empty(),
            "claude-code PreToolUse must acquire path lease: {leases}"
        );
    }

    fn edit_leases_codex(env: &Env) {
        managed_edit_leases(env, "codex");
        let proj = env.fresh_git_project("lease-codex");
        let target = proj.join("README.md").canonicalize().unwrap();
        let (peer, lease_id) = register_peer_holding(env, &proj, &target);

        let mut drv = env.spawn_driver("codex", &[], &proj);
        let sid = env.next_id("codex-lease");
        let patch = format!(
            "*** Begin Patch\n*** Update File: {}\n@@\n-fixture\n+updated\n*** End Patch",
            target.display()
        );
        let denied = drv.ask(&json!({
            "kind": "hook",
            "runtime": "codex",
            "cwd": proj,
            "event": {
                "hook_event_name": "PreToolUse",
                "session_id": sid,
                "cwd": proj,
                "tool_name": "apply_patch",
                "tool_input": {"command": patch},
            }
        }));
        let out: Value = serde_json::from_str(denied["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(
            out["hookSpecificOutput"]["permissionDecision"], "deny",
            "{out}"
        );

        let rel = env.rpc(json!({"op": "release", "agent": peer, "lease": lease_id}));
        assert_eq!(rel["type"], "lease", "{rel}");
        let allowed = drv.ask(&json!({
            "kind": "hook",
            "runtime": "codex",
            "cwd": proj,
            "event": {
                "hook_event_name": "PreToolUse",
                "session_id": sid,
                "cwd": proj,
                "tool_name": "apply_patch",
                "tool_input": {"command": patch},
            }
        }));
        assert_eq!(allowed["status"], 0, "{allowed}");
        let agent = find_live_agent(env, "codex", &sid);
        let leases = env.rpc(json!({"op": "leases", "agent": agent["id"]}));
        assert!(
            !leases["leases"].as_array().unwrap().is_empty(),
            "codex PreToolUse must acquire path lease: {leases}"
        );
    }

    fn edit_leases_antigravity(env: &Env) {
        managed_edit_leases(env, "antigravity");
        let proj = env.fresh_git_project("lease-agy");
        let target = proj.join("README.md").canonicalize().unwrap();
        let (peer, lease_id) = register_peer_holding(env, &proj, &target);

        let mut drv = env.spawn_driver("agy", &[], &proj);
        let cid = env.next_id("agy-lease");
        let denied = drv.ask(&json!({
            "kind": "hook",
            "runtime": "antigravity",
            "cwd": proj,
            "event": {
                "hookEventName": "PreToolUse",
                "conversationId": cid,
                "cwd": proj,
                "toolCall": {
                    "name": "edit_file",
                    "args": {"Path": target},
                }
            }
        }));
        let out: Value = serde_json::from_str(denied["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(out["decision"], "deny", "{out}");

        let rel = env.rpc(json!({"op": "release", "agent": peer, "lease": lease_id}));
        assert_eq!(rel["type"], "lease", "{rel}");
        let allowed = drv.ask(&json!({
            "kind": "hook",
            "runtime": "antigravity",
            "cwd": proj,
            "event": {
                "hookEventName": "PreToolUse",
                "conversationId": cid,
                "cwd": proj,
                "toolCall": {
                    "name": "edit_file",
                    "args": {"Path": target},
                }
            }
        }));
        assert_eq!(
            allowed["stdout"].as_str().unwrap(),
            "",
            "Antigravity passes a tool by printing zero bytes: {allowed}"
        );
        let agent = find_live_agent(env, "antigravity", &cid);
        let leases = env.rpc(json!({"op": "leases", "agent": agent["id"]}));
        assert!(
            !leases["leases"].as_array().unwrap().is_empty(),
            "antigravity PreToolUse must acquire path lease: {leases}"
        );
    }

    fn edit_leases_opencode(env: &Env) {
        let proj = env.fresh_git_project("lease-opencode");
        let target = proj.join("README.md").canonicalize().unwrap();
        let (peer, lease_id) = register_peer_holding(env, &proj, &target);
        let sid = env.next_id("oc-lease");

        // Exercise both legs inside one OpenCode plugin session (matching the
        // other runtimes' single-driver sessions), then let `node` exit
        // without `session.deleted` and immediately verify a restarted `node`
        // process for the same session also acquires the path lease without
        // waiting on the daemon's 1s liveness sweep.
        let session_script = format!(
            r#"
            const hooks = await AgentDocker({{
              directory: {dir},
              client: {{ session: {{ promptAsync: async () => ({{}}) }} }}
            }});
            let refused = null;
            try {{
              await hooks["tool.execute.before"](
                {{ sessionID: {sid}, tool: "edit" }},
                {{ args: {{ filePath: {target} }} }}
              );
            }} catch (err) {{
              refused = String(err.message || err);
            }}
            const rel = await rpc({{ op: "release", agent: {peer}, lease: {lease_id} }});
            await hooks["tool.execute.before"](
              {{ sessionID: {sid}, tool: "edit" }},
              {{ args: {{ filePath: {target} }} }}
            );
            const listed = await rpc({{ op: "list", all: false }});
            const me = listed.agents.find((a) => a.spec?.labels?.session_id === {sid});
            const leases = await rpc({{ op: "leases", agent: me.id }});
            console.log(JSON.stringify({{
              ok: true,
              refused,
              released: rel.type,
              pidMatches: me?.pid === process.pid,
              leases: leases.leases
            }}));
            "#,
            dir = serde_json::to_string(&proj.to_string_lossy()).unwrap(),
            sid = serde_json::to_string(&sid).unwrap(),
            target = serde_json::to_string(&target.to_string_lossy()).unwrap(),
            peer = serde_json::to_string(&peer).unwrap(),
            lease_id = serde_json::to_string(&lease_id).unwrap(),
        );
        let first = run_opencode_js(env, &proj, &session_script);
        assert!(
            first["refused"]
                .as_str()
                .is_some_and(|msg| msg.contains("peer editing target")),
            "opencode JS plugin must throw on held lease: {first}"
        );
        assert_eq!(first["released"], "lease", "{first}");
        assert_eq!(first["pidMatches"], true, "{first}");
        assert!(
            !first["leases"].as_array().unwrap().is_empty(),
            "opencode JS plugin must acquire path lease: {first}"
        );

        let restart_script = format!(
            r#"
            const hooks = await AgentDocker({{
              directory: {dir},
              client: {{ session: {{ promptAsync: async () => ({{}}) }} }}
            }});
            await hooks["tool.execute.before"](
              {{ sessionID: {sid}, tool: "edit" }},
              {{ args: {{ filePath: {target} }} }}
            );
            const listed = await rpc({{ op: "list", all: false }});
            const me = listed.agents.find((a) => a.spec?.labels?.session_id === {sid});
            const leases = await rpc({{ op: "leases", agent: me.id }});
            await hooks.event({{ event: {{ type: "session.deleted", properties: {{ sessionID: {sid} }} }} }});
            console.log(JSON.stringify({{
              ok: true,
              pidMatches: me?.pid === process.pid,
              leases: leases.leases
            }}));
            "#,
            dir = serde_json::to_string(&proj.to_string_lossy()).unwrap(),
            sid = serde_json::to_string(&sid).unwrap(),
            target = serde_json::to_string(&target.to_string_lossy()).unwrap(),
        );
        let restarted = run_opencode_js(env, &proj, &restart_script);
        assert_eq!(restarted["ok"], true, "{restarted}");
        assert_eq!(
            restarted["pidMatches"], true,
            "restarted opencode session must register its new pid rather than failing open on NameTaken: {restarted}"
        );
        assert!(
            !restarted["leases"].as_array().unwrap().is_empty(),
            "restarted opencode JS plugin must acquire path lease: {restarted}"
        );
    }

    // --- Row 7: MidTurnMessages ---

    fn send_peer_message(env: &Env, proj: &Path, to: &str, text: &str) {
        let sender = env.rpc(json!({
            "op": "register",
            "spec": {"name": env.next_id("peer"), "runtime": "custom", "workdir": proj}
        }));
        let sender_id = sender["agent"]["id"].as_str().unwrap();
        let sent = env.rpc(json!({
            "op": "send",
            "from": sender_id,
            "to": to,
            "kind": "chat",
            "payload": {"text": text},
        }));
        assert_eq!(sent["type"], "sent", "{sent}");
    }

    /// Exercise all three shared mid-turn contract checks beyond plain single-message
    /// delivery on `runtime`:
    /// - Check 2: `pause` is delivered ahead of an older queued ordinary message on
    ///   `deliver_once`'s own runtime hook path, and a `pause` or `resume` that misses
    ///   one mid-turn boundary surfaces immediately as `PauseUnreached` /
    ///   `ResumeUnreached` with `Fix::InterruptTurn` (`Esc`), recovering on delivery.
    /// - Check 3: three consecutive missed mid-turn `working` boundaries keep the
    ///   session out of `WaitingTurnEnd` while the oldest waiting message is under
    ///   30 seconds old, transition to `WaitingTurnEnd` (`"Messages waiting until its
    ///   turn ends"`) with `Fix::InterruptTurn` (`Esc`) once at least 30 seconds old
    ///   (emitting `input_boundary_missed`), and clear (`input_boundary_cleared`) as
    ///   soon as `deliver_once` delivers on the runtime's own mid-turn path.
    fn assert_mid_turn_priority_and_missed_boundaries(
        env: &Env,
        proj: &Path,
        agent_id: &str,
        mut deliver_once: impl FnMut() -> String,
    ) {
        let _ = env.rpc(json!({"op": "me", "workdir": proj}));

        // Check 2a: `pause` jumps ahead of an older queued ordinary message on the
        // runtime's own mid-turn hook path.
        send_peer_message(env, proj, agent_id, "older-before-pause");
        let paused = env.rpc(json!({
            "op": "pause",
            "from": "user",
            "project": proj,
            "reason": "hold for priority check",
        }));
        assert_eq!(paused["type"], "pause", "{paused}");
        let out = deliver_once();
        let pause_pos = out
            .find("Pause: hold for priority check")
            .unwrap_or_else(|| panic!("pause missing from mid-turn delivery: {out}"));
        if let Some(older_pos) = out.find("older-before-pause") {
            assert!(
                pause_pos < older_pos,
                "pause must precede older ordinary message: {out}"
            );
        } else {
            // Single-message-per-boundary runtimes deliver the remaining older
            // message on the next boundary.
            let second = deliver_once();
            assert!(
                second.contains("older-before-pause"),
                "older message must remain queued behind pause: {second}"
            );
        }
        let resumed = env.rpc(json!({
            "op": "resume_project",
            "from": "user",
            "project": proj,
        }));
        assert_eq!(resumed["type"], "ok", "{resumed}");
        let resume_out = deliver_once();
        assert!(
            resume_out.contains("Resume: carry on."),
            "resume must deliver mid-turn: {resume_out}"
        );

        // Check 2b: A `pause` (and `resume`) missing 1 boundary immediately reads
        // `"Pause did not reach this session"` / `"Resume did not reach this session"`
        // with `Fix::InterruptTurn` naming `Esc`, and clears on delivery.
        let paused_again = env.rpc(json!({
            "op": "pause",
            "from": "user",
            "project": proj,
            "reason": "missed boundary pause",
        }));
        assert_eq!(paused_again["type"], "pause", "{paused_again}");
        std::thread::sleep(Duration::from_millis(5));
        let t_pause = Utc::now();
        let rep = env.rpc(json!({
            "op": "report_activity",
            "agent": agent_id,
            "observation": {
                "activity": "working",
                "observed_at": t_pause.to_rfc3339(),
            }
        }));
        assert_eq!(rep["type"], "ok", "{rep}");
        let rec: AgentRecord = serde_json::from_value(
            env.rpc(json!({"op": "inspect", "agent": agent_id}))["agent"].clone(),
        )
        .unwrap();
        let pause_dec = readiness::decide(&rec, t_pause, None);
        assert_eq!(pause_dec.state, State::PauseUnreached);
        assert_eq!(pause_dec.state.label(), "Pause did not reach this session");
        assert_eq!(
            pause_dec
                .person_action(&rec.spec.runtime, &rec.spec.name)
                .as_deref(),
            Some(
                format!(
                    "Press Esc in {}'s terminal: its turn ends and the message arrives",
                    rec.spec.name
                )
                .as_str()
            )
        );
        let cleared_pause = deliver_once();
        assert!(cleared_pause.contains("Pause: missed boundary pause"));

        let lifted_again = env.rpc(json!({
            "op": "resume_project",
            "from": "user",
            "project": proj,
        }));
        assert_eq!(lifted_again["type"], "ok", "{lifted_again}");
        std::thread::sleep(Duration::from_millis(5));
        let t_resume = Utc::now();
        let rep = env.rpc(json!({
            "op": "report_activity",
            "agent": agent_id,
            "observation": {
                "activity": "working",
                "observed_at": t_resume.to_rfc3339(),
            }
        }));
        assert_eq!(rep["type"], "ok", "{rep}");
        let rec: AgentRecord = serde_json::from_value(
            env.rpc(json!({"op": "inspect", "agent": agent_id}))["agent"].clone(),
        )
        .unwrap();
        let resume_dec = readiness::decide(&rec, t_resume, None);
        assert_eq!(resume_dec.state, State::ResumeUnreached);
        assert_eq!(
            resume_dec.state.label(),
            "Resume did not reach this session"
        );
        let cleared_resume = deliver_once();
        assert!(cleared_resume.contains("Resume: carry on."));

        // Check 3: N = 3 missed boundaries + >= 30 s oldest-waiting-message floor
        // transitions to `State::WaitingTurnEnd` (`"Messages waiting until its turn ends"`)
        // with `Fix::InterruptTurn`, emitting `input_boundary_missed`, and clears
        // (`input_boundary_cleared`) when delivered.
        let before_check3 = env.event_cursor();
        send_peer_message(env, proj, agent_id, "delayed-across-three-boundaries");
        let sent_base = Utc::now();
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(5));
            let at = Utc::now();
            let rep = env.rpc(json!({
                "op": "report_activity",
                "agent": agent_id,
                "observation": {
                    "activity": "working",
                    "observed_at": at.to_rfc3339(),
                }
            }));
            assert_eq!(rep["type"], "ok", "{rep}");
        }
        let rec: AgentRecord = serde_json::from_value(
            env.rpc(json!({"op": "inspect", "agent": agent_id}))["agent"].clone(),
        )
        .unwrap();
        assert_eq!(
            rec.missed_delivery.as_ref().map(|m| m.consecutive),
            Some(3),
            "{rec:?}"
        );
        // Under 30 seconds old: does NOT flag WaitingTurnEnd yet.
        let under_floor = readiness::decide(&rec, sent_base + ChronoDuration::seconds(10), None);
        assert_ne!(under_floor.state, State::WaitingTurnEnd);
        // At >= 30 seconds old: transitions to `"Messages waiting until its turn ends"`.
        let past_floor = readiness::decide(&rec, sent_base + ChronoDuration::seconds(31), None);
        assert_eq!(past_floor.state, State::WaitingTurnEnd);
        assert_eq!(
            past_floor.state.label(),
            "Messages waiting until its turn ends"
        );
        assert!(matches!(
            past_floor.fix,
            readiness::Fix::InterruptTurn { ref key, .. } if key == "Esc"
        ));
        let delivered = deliver_once();
        assert!(
            delivered.contains("delayed-across-three-boundaries"),
            "{delivered}"
        );
        let after_rec: AgentRecord = serde_json::from_value(
            env.rpc(json!({"op": "inspect", "agent": agent_id}))["agent"].clone(),
        )
        .unwrap();
        assert!(
            after_rec.missed_delivery.is_none(),
            "delivery must clear missed_delivery: {after_rec:?}"
        );
        let events = env.replay_events_after(&before_check3);
        let kinds: Vec<&str> = events
            .iter()
            .filter(|e| e["kind"]["agent"] == agent_id)
            .filter_map(|e| e["kind"]["event"].as_str())
            .collect();
        assert!(
            kinds.contains(&"input_boundary_missed") && kinds.contains(&"input_boundary_cleared"),
            "expected input_boundary_missed and input_boundary_cleared events for {agent_id}: {kinds:?}"
        );
    }

    fn mid_turn_claude_code(env: &Env) {
        let proj = env.fresh_git_project("mid-claude");
        let mut drv = env.spawn_driver("claude", &[], &proj);
        let sid = env.next_id("claude-mid");
        drv.ask(&json!({
            "kind": "hook",
            "runtime": "claude-code",
            "cwd": proj,
            "event": {"hook_event_name": "SessionStart", "session_id": sid, "cwd": proj}
        }));
        let agent = find_live_agent(env, "claude-code", &sid);
        let id = agent["id"].as_str().unwrap().to_owned();
        send_peer_message(env, &proj, &id, "mid-turn-for-claude");

        let mut boundary = || {
            let mid = drv.ask(&json!({
                "kind": "hook",
                "runtime": "claude-code",
                "cwd": proj,
                "event": {
                    "hook_event_name": "PostToolUse",
                    "session_id": sid,
                    "cwd": proj,
                    "tool_name": "Read",
                    "tool_input": {"file_path": proj.join("README.md")},
                }
            }));
            mid["stdout"].as_str().unwrap().to_owned()
        };
        let first = boundary();
        assert!(first.contains("mid-turn-for-claude"), "{first}");
        assert_mid_turn_priority_and_missed_boundaries(env, &proj, &id, boundary);
    }

    fn mid_turn_codex(env: &Env) {
        // 1. Plain Codex hook path (`PostToolUse` Read under 1 s Observe ceiling)
        //    plus shared priority and missed-boundary checks.
        let proj = env.fresh_git_project("mid-codex");
        let mut drv = env.spawn_driver("codex", &[], &proj);
        let sid = env.next_id("codex-mid");
        drv.ask(&json!({
            "kind": "hook",
            "runtime": "codex",
            "cwd": proj,
            "event": {"hook_event_name": "SessionStart", "session_id": sid, "cwd": proj}
        }));
        let agent = find_live_agent(env, "codex", &sid);
        let id = agent["id"].as_str().unwrap().to_owned();
        send_peer_message(env, &proj, &id, "mid-turn-for-codex");

        let mut boundary = || {
            let mid = drv.ask(&json!({
                "kind": "hook",
                "runtime": "codex",
                "cwd": proj,
                "event": {
                    "hook_event_name": "PostToolUse",
                    "session_id": sid,
                    "cwd": proj,
                    "tool_name": "Read",
                    "tool_input": {"file_path": proj.join("README.md")},
                }
            }));
            mid["stdout"].as_str().unwrap().to_owned()
        };
        let first = boundary();
        assert!(first.contains("mid-turn-for-codex"), "{first}");
        // Plain unbound Codex delivering a pause on its own PostToolUse hook
        // must acknowledge before reporting Working so it never flashes
        // PauseUnreached or emits input_boundary_missed on the delivering step.
        let _ = env.rpc(json!({"op": "me", "workdir": proj}));
        let before_plain_pause = env.event_cursor();
        let plain_pause = env.rpc(json!({
            "op": "pause",
            "from": "user",
            "project": proj,
            "reason": "plain codex pause no false miss",
        }));
        assert_eq!(plain_pause["type"], "pause", "{plain_pause}");
        let plain_pause_out = boundary();
        assert!(
            plain_pause_out.contains("Pause: plain codex pause no false miss"),
            "{plain_pause_out}"
        );
        let plain_rec: AgentRecord =
            serde_json::from_value(env.rpc(json!({"op": "inspect", "agent": id}))["agent"].clone())
                .unwrap();
        assert!(
            plain_rec.missed_delivery.is_none(),
            "delivering plain Codex boundary must not record missed_delivery: {plain_rec:?}"
        );
        let plain_missed: Vec<_> = env
            .replay_events_after(&before_plain_pause)
            .into_iter()
            .filter(|e| e["kind"]["agent"] == id && e["kind"]["event"] == "input_boundary_missed")
            .collect();
        assert!(
            plain_missed.is_empty(),
            "delivering plain Codex boundary must not emit input_boundary_missed: {plain_missed:?}"
        );
        let plain_resume = env.rpc(json!({
            "op": "resume_project",
            "from": "user",
            "project": proj,
        }));
        assert_eq!(plain_resume["type"], "ok", "{plain_resume}");
        let plain_resume_out = boundary();
        assert!(
            plain_resume_out.contains("Resume: carry on."),
            "{plain_resume_out}"
        );
        assert_mid_turn_priority_and_missed_boundaries(env, &proj, &id, boundary);

        // 2. Bound external native receiver (`codex-queue`) path on a non-write
        //    `PostToolUse` Read hook: verifies two-stage peek -> delivery budget
        //    extension clears `handoff::offer`'s 1,000 ms post-probe reserve!
        let native_proj = env.fresh_git_project("mid-codex-native");
        let codex_home = env.tmp.path().join(env.next_id("codex-native-home"));
        std::fs::create_dir_all(&codex_home).unwrap();
        let mock_log = env.tmp.path().join(env.next_id("codex-native-log"));
        std::fs::write(&mock_log, "").unwrap();
        let native_sid = "019b0000-1111-7000-8000-000000000099";
        let sessions = codex_home.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join(format!("rollout-{native_sid}.jsonl"));
        std::fs::write(
            &rollout,
            format!(
                "{}\n",
                json!({
                    "type": "session_meta",
                    "payload": {"id": native_sid, "cwd": native_proj.canonicalize().unwrap()}
                })
            ),
        )
        .unwrap();

        let mut native_drv = env.spawn_driver_with_env(
            "codex",
            &[],
            &[
                ("CODEX_HOME", codex_home.to_str().unwrap()),
                (CODEX_MOCK_ENV, mock_log.to_str().unwrap()),
                ("AGENTDOCKER_TEST_CODEX_IN_PROGRESS", "1"),
            ],
            &native_proj,
        );
        native_drv.ask(&json!({
            "kind": "hook",
            "runtime": "codex",
            "cwd": native_proj,
            "event": {"hook_event_name": "SessionStart", "session_id": native_sid, "cwd": native_proj}
        }));
        let native_agent = find_live_agent(env, "codex", native_sid);
        let native_id = native_agent["id"].as_str().unwrap().to_owned();
        let native_pid = native_agent["pid"].as_u64().unwrap();
        let native_born = native_agent["process_started_at"]
            .as_str()
            .unwrap()
            .to_owned();

        let hook_sock = env
            .state_home
            .join(agentdocker_core::paths::CODEX_QUEUE_DIR)
            .join(&native_id)
            .join("hook.sock");
        let receiver_ready = || {
            let inspected = env.rpc(json!({"op": "inspect", "agent": native_id}));
            let agent = &inspected["agent"];
            agent["input_binding"].is_object()
                && agent["input_delivery"]["paused"] == false
                && hook_sock.exists()
        };

        let auto_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < auto_deadline && !receiver_ready() {
            std::thread::sleep(Duration::from_millis(25));
        }

        let mut receiver = if receiver_ready() {
            None
        } else {
            Some(
                Command::new(&env.agentdocker_exe)
                    .args([
                        "--socket",
                        env.socket.to_str().unwrap(),
                        "codex-queue",
                        "--agent",
                        &native_id,
                        "--pid",
                        &native_pid.to_string(),
                        "--started-at",
                        &native_born,
                        "--thread",
                        native_sid,
                        "--profile",
                        codex_home.to_str().unwrap(),
                        "--cwd",
                        native_proj.canonicalize().unwrap().to_str().unwrap(),
                        "--program",
                        env.bin_dir.join("codex").to_str().unwrap(),
                    ])
                    .env("HOME", &env.machine_home)
                    .env("AGENTDOCKER_HOME", &env.state_home)
                    .env("AGENTDOCKER_SOCKET", &env.socket)
                    .env("CODEX_HOME", &codex_home)
                    .env(STANDIN_ENV, "1")
                    .env(CODEX_MOCK_ENV, &mock_log)
                    .env("AGENTDOCKER_TEST_CODEX_IN_PROGRESS", "1")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap(),
            )
        };

        let bind_deadline = Instant::now() + Duration::from_secs(10);
        while !receiver_ready() {
            assert!(
                Instant::now() < bind_deadline,
                "codex-queue did not bind healthy native receiver: {}",
                env.rpc(json!({"op": "inspect", "agent": native_id}))
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        let before_native_deliver = env.event_cursor();
        send_peer_message(
            env,
            &native_proj,
            &native_id,
            "native-read-boundary-delivery",
        );
        let native_mid = native_drv.ask(&json!({
            "kind": "hook",
            "runtime": "codex",
            "cwd": native_proj,
            "event": {
                "hook_event_name": "PostToolUse",
                "session_id": native_sid,
                "cwd": native_proj,
                "tool_name": "Read",
                "tool_input": {"file_path": native_proj.join("README.md")},
            }
        }));
        assert!(
            native_mid["stdout"]
                .as_str()
                .unwrap()
                .contains("native-read-boundary-delivery"),
            "non-write PostToolUse Read must extend past 1 s peek ceiling and deliver via native receiver: {native_mid}"
        );
        let native_rec: AgentRecord = serde_json::from_value(
            env.rpc(json!({"op": "inspect", "agent": native_id}))["agent"].clone(),
        )
        .unwrap();
        assert!(
            native_rec.offered_input.is_some(),
            "native hook offer must record offered_input in agentd: {native_rec:?}"
        );
        assert!(
            native_rec.missed_delivery.is_none(),
            "delivering native Codex boundary must not record missed_delivery: {native_rec:?}"
        );
        // A second tool boundary before the receiver's transcript receipt lands
        // must still not miscount the already-offered head as missed.
        let _ = native_drv.ask(&json!({
            "kind": "hook",
            "runtime": "codex",
            "cwd": native_proj,
            "event": {
                "hook_event_name": "PostToolUse",
                "session_id": native_sid,
                "cwd": native_proj,
                "tool_name": "Read",
                "tool_input": {"file_path": native_proj.join("README.md")},
            }
        }));
        let pre_receipt_rec: AgentRecord = serde_json::from_value(
            env.rpc(json!({"op": "inspect", "agent": native_id}))["agent"].clone(),
        )
        .unwrap();
        assert!(
            pre_receipt_rec.missed_delivery.is_none(),
            "pre-receipt PostToolUse must not miscount offered head as missed: {pre_receipt_rec:?}"
        );
        let native_false_misses: Vec<_> = env
            .replay_events_after(&before_native_deliver)
            .into_iter()
            .filter(|e| {
                e["kind"]["agent"] == native_id && e["kind"]["event"] == "input_boundary_missed"
            })
            .collect();
        assert!(
            native_false_misses.is_empty(),
            "delivering and pre-receipt native Codex boundaries must not emit input_boundary_missed: {native_false_misses:?}"
        );

        // Now send a pause while the earlier hook offer is still awaiting receipt
        // (so `codex-queue` returns Empty on the next hook): the real Codex hook
        // reports Working after `context()` gets nothing and MUST flag PauseUnreached.
        let _ = env.rpc(json!({"op": "me", "workdir": native_proj}));
        let native_pause = env.rpc(json!({
            "op": "pause",
            "from": "user",
            "project": native_proj,
            "reason": "missed while prior offer unsettled",
        }));
        assert_eq!(native_pause["type"], "pause", "{native_pause}");
        let missed_hook = native_drv.ask(&json!({
            "kind": "hook",
            "runtime": "codex",
            "cwd": native_proj,
            "event": {
                "hook_event_name": "PreToolUse",
                "session_id": native_sid,
                "cwd": native_proj,
                "tool_name": "Read",
                "tool_input": {"file_path": native_proj.join("README.md")},
            }
        }));
        assert!(
            !missed_hook["stdout"]
                .as_str()
                .unwrap()
                .contains("Pause: missed while prior offer unsettled"),
            "{missed_hook}"
        );
        let missed_rec: AgentRecord = serde_json::from_value(
            env.rpc(json!({"op": "inspect", "agent": native_id}))["agent"].clone(),
        )
        .unwrap();
        assert_eq!(
            readiness::decide(&missed_rec, Utc::now(), None).state,
            State::PauseUnreached,
            "unoffered pause after real Codex hook boundary must surface PauseUnreached: {missed_rec:?}"
        );
        if let Some(mut child) = receiver.take() {
            let _ = child.kill();
            let _ = child.wait();
        }

        // 3. Bound external native receiver (`codex-queue`) delivering a `pause`
        //    directly on `PreToolUse` `Read` followed by an immediate pre-receipt
        //    `PostToolUse` `Read`: neither boundary may flash `PauseUnreached` or
        //    emit `input_boundary_missed`.
        let pause_proj = env.fresh_git_project("mid-codex-native-pause");
        let pause_codex_home = env.tmp.path().join(env.next_id("codex-pause-home"));
        std::fs::create_dir_all(&pause_codex_home).unwrap();
        let pause_mock_log = env.tmp.path().join(env.next_id("codex-pause-log"));
        std::fs::write(&pause_mock_log, "").unwrap();
        let pause_sid = "019b0000-2222-7000-8000-000000000099";
        let pause_sessions = pause_codex_home.join("sessions");
        std::fs::create_dir_all(&pause_sessions).unwrap();
        std::fs::write(
            pause_sessions.join(format!("rollout-{pause_sid}.jsonl")),
            format!(
                "{}\n",
                json!({
                    "type": "session_meta",
                    "payload": {"id": pause_sid, "cwd": pause_proj.canonicalize().unwrap()}
                })
            ),
        )
        .unwrap();
        let mut pause_drv = env.spawn_driver_with_env(
            "codex",
            &[],
            &[
                ("CODEX_HOME", pause_codex_home.to_str().unwrap()),
                (CODEX_MOCK_ENV, pause_mock_log.to_str().unwrap()),
                ("AGENTDOCKER_TEST_CODEX_IN_PROGRESS", "1"),
            ],
            &pause_proj,
        );
        pause_drv.ask(&json!({
            "kind": "hook",
            "runtime": "codex",
            "cwd": pause_proj,
            "event": {"hook_event_name": "SessionStart", "session_id": pause_sid, "cwd": pause_proj}
        }));
        let pause_agent = find_live_agent(env, "codex", pause_sid);
        let pause_id = pause_agent["id"].as_str().unwrap().to_owned();
        let pause_hook_sock = env
            .state_home
            .join(agentdocker_core::paths::CODEX_QUEUE_DIR)
            .join(&pause_id)
            .join("hook.sock");
        let pause_bind_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let insp = env.rpc(json!({"op": "inspect", "agent": pause_id}));
            let agent = &insp["agent"];
            if agent["input_binding"].is_object()
                && agent["input_delivery"]["paused"] == false
                && pause_hook_sock.exists()
            {
                break;
            }
            assert!(
                Instant::now() < pause_bind_deadline,
                "codex-queue did not bind healthy receiver for pause test: {insp}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = env.rpc(json!({"op": "me", "workdir": pause_proj}));
        let before_pause_hook = env.event_cursor();
        let sent_pause = env.rpc(json!({
            "op": "pause",
            "from": "user",
            "project": pause_proj,
            "reason": "deliver cleanly on PreToolUse",
        }));
        assert_eq!(sent_pause["type"], "pause", "{sent_pause}");
        let pre_out = pause_drv.ask(&json!({
            "kind": "hook",
            "runtime": "codex",
            "cwd": pause_proj,
            "event": {
                "hook_event_name": "PreToolUse",
                "session_id": pause_sid,
                "cwd": pause_proj,
                "tool_name": "Read",
                "tool_input": {"file_path": pause_proj.join("README.md")},
            }
        }));
        assert!(
            pre_out["stdout"]
                .as_str()
                .unwrap()
                .contains("Pause: deliver cleanly on PreToolUse"),
            "{pre_out}"
        );
        let after_pre: AgentRecord = serde_json::from_value(
            env.rpc(json!({"op": "inspect", "agent": pause_id}))["agent"].clone(),
        )
        .unwrap();
        assert!(after_pre.offered_input.is_some(), "{after_pre:?}");
        assert!(after_pre.missed_delivery.is_none(), "{after_pre:?}");
        assert_ne!(
            readiness::decide(&after_pre, Utc::now(), None).state,
            State::PauseUnreached
        );
        let _ = pause_drv.ask(&json!({
            "kind": "hook",
            "runtime": "codex",
            "cwd": pause_proj,
            "event": {
                "hook_event_name": "PostToolUse",
                "session_id": pause_sid,
                "cwd": pause_proj,
                "tool_name": "Read",
                "tool_input": {"file_path": pause_proj.join("README.md")},
            }
        }));
        let after_post: AgentRecord = serde_json::from_value(
            env.rpc(json!({"op": "inspect", "agent": pause_id}))["agent"].clone(),
        )
        .unwrap();
        assert!(after_post.missed_delivery.is_none(), "{after_post:?}");
        assert_ne!(
            readiness::decide(&after_post, Utc::now(), None).state,
            State::PauseUnreached
        );
        let pause_false_misses: Vec<_> = env
            .replay_events_after(&before_pause_hook)
            .into_iter()
            .filter(|e| {
                e["kind"]["agent"] == pause_id && e["kind"]["event"] == "input_boundary_missed"
            })
            .collect();
        assert!(
            pause_false_misses.is_empty(),
            "delivered Codex pause must not emit input_boundary_missed on PreToolUse or pre-receipt PostToolUse: {pause_false_misses:?}"
        );
    }

    fn mid_turn_antigravity(env: &Env) {
        let proj = env.fresh_git_project("mid-agy");
        let mut drv = env.spawn_driver("agy", &[], &proj);
        let cid = env.next_id("agy-mid");
        drv.ask(&json!({
            "kind": "hook",
            "runtime": "antigravity",
            "cwd": proj,
            "event": {"hookEventName": "SessionStart", "conversationId": cid, "cwd": proj}
        }));
        let agent = find_live_agent(env, "antigravity", &cid);
        let id = agent["id"].as_str().unwrap().to_owned();
        send_peer_message(env, &proj, &id, "mid-turn-for-agy");

        let mut step = 1_u64;
        let mut boundary = || {
            let mid = drv.ask(&json!({
                "kind": "hook",
                "runtime": "antigravity",
                "cwd": proj,
                "event": {
                    "hookEventName": "PreInvocation",
                    "conversationId": cid,
                    "cwd": proj,
                    "invocationNum": step,
                }
            }));
            step += 1;
            let out: Value = serde_json::from_str(mid["stdout"].as_str().unwrap()).unwrap();
            out["injectSteps"].to_string()
        };
        let first = boundary();
        assert!(first.contains("mid-turn-for-agy"), "{first}");
        assert_mid_turn_priority_and_missed_boundaries(env, &proj, &id, boundary);
    }

    fn mid_turn_opencode(env: &Env) {
        let proj = env.fresh_git_project("mid-opencode");
        let sid = env.next_id("oc-mid");
        let sender = env.rpc(json!({
            "op": "register",
            "spec": {"name": env.next_id("peer"), "runtime": "custom", "workdir": proj}
        }));
        let sender_id = sender["agent"]["id"].as_str().unwrap().to_owned();

        // Check 1: Inside a live OpenCode plugin session, verify `tool.execute.after` +
        // `experimental.chat.system.transform` injects a mid-turn message into `next.system`,
        // AND `pause` precedes an older queued ordinary message on OpenCode's own plugin path.
        let script = format!(
            r#"
            const hooks = await AgentDocker({{
              directory: {dir},
              client: {{ session: {{ promptAsync: async () => ({{}}) }} }}
            }});
            await hooks["experimental.chat.system.transform"]({{ sessionID: {sid} }}, {{ system: [] }});
            const listed = await rpc({{ op: "list", all: false }});
            const me = listed.agents.find((a) => a.spec?.labels?.session_id === {sid});
            await rpc({{
              op: "send",
              from: {sender},
              to: me.id,
              kind: "chat",
              payload: {{ text: "mid-turn-for-opencode" }}
            }});
            await hooks["tool.execute.after"]({{
              sessionID: {sid},
              tool: "read",
              args: {{ filePath: {readme} }}
            }});
            const next = {{ system: [] }};
            await hooks["experimental.chat.system.transform"]({{ sessionID: {sid} }}, next);
            console.log(JSON.stringify({{ id: me.id, system: next.system }}));
            "#,
            dir = serde_json::to_string(&proj.to_string_lossy()).unwrap(),
            sid = serde_json::to_string(&sid).unwrap(),
            sender = serde_json::to_string(&sender_id).unwrap(),
            readme = serde_json::to_string(&proj.join("README.md").to_string_lossy()).unwrap(),
        );
        let res = run_opencode_js(env, &proj, &script);
        assert!(
            res["system"].to_string().contains("mid-turn-for-opencode"),
            "{res}"
        );

        // Checks 2 & 3 on an OpenCode session through its own `hook opencode` `PostToolUse`
        // + `Delivered` turn-completion cycle (verifying `legacy_offers` clears
        // `missed_delivery` at `PostToolUse` before `session.idle` acknowledges!).
        let mut drv = env.spawn_driver("opencode", &[], &proj);
        let sid2 = env.next_id("oc-mid-2");
        drv.ask(&json!({
            "kind": "hook",
            "runtime": "opencode",
            "cwd": proj,
            "event": {"hook_event_name": "SessionStart", "session_id": sid2, "cwd": proj}
        }));
        let oc_agent = find_live_agent(env, "opencode", &sid2);
        let oc_id = oc_agent["id"].as_str().unwrap().to_owned();
        let boundary = || {
            let mid = drv.ask(&json!({
                "kind": "hook",
                "runtime": "opencode",
                "cwd": proj,
                "event": {
                    "hook_event_name": "PostToolUse",
                    "session_id": sid2,
                    "cwd": proj,
                    "tool_name": "Read",
                    "tool_input": {"file_path": proj.join("README.md")},
                }
            }));
            let out = mid["stdout"].as_str().unwrap().to_owned();
            if let Ok(parsed) = serde_json::from_str::<Value>(&out)
                && let Some(delivered) = parsed["agentdocker"]["delivered"].as_array()
                && !delivered.is_empty()
            {
                // Complete the OpenCode plugin's `Delivered` callback for clean next checks,
                // AFTER inspecting right at PostToolUse that legacy_offers already cleared
                // missed_delivery mid-turn!
                let mid_rec: AgentRecord = serde_json::from_value(
                    env.rpc(json!({"op": "inspect", "agent": oc_id}))["agent"].clone(),
                )
                .unwrap();
                assert!(
                    mid_rec.missed_delivery.is_none(),
                    "OpenCode PostToolUse legacy_offers must clear missed_delivery before session.idle: {mid_rec:?}"
                );
                drv.ask(&json!({
                    "kind": "hook",
                    "runtime": "opencode",
                    "cwd": proj,
                    "event": {
                        "hook_event_name": "Delivered",
                        "session_id": sid2,
                        "cwd": proj,
                        "delivered": delivered,
                    }
                }));
            }
            out
        };
        assert_mid_turn_priority_and_missed_boundaries(env, &proj, &oc_id, boundary);
    }

    // --- Row 8: IdleWake ---

    fn idle_wake_claude_code(env: &Env) {
        // Must run under AgentDocker's channel launch (`--dangerously-load-development-channels server:agentdocker`),
        // push-wake with zero typed line after an `Esc`-cancelled turn (`UserPromptSubmit` with
        // no `Stop`, leaving the record `working`), keep the channel live across a `StopFailure`
        // provider interruption (holding while blocked per Schema 18, then pushing with zero typed
        // line once lifted), and have no 24h/20-wake cliff on the test clock.
        let proj = env.fresh_git_project("wake-claude");
        let mut drv = env.spawn_driver(
            "claude",
            &[
                "--dangerously-load-development-channels",
                "server:agentdocker",
            ],
            &proj,
        );
        let ready = drv.ask(&json!({
            "kind": "claude_channel_start",
            "cwd": proj,
        }));
        assert_eq!(ready["ready"], true, "{ready}");
        let who: Value = serde_json::from_str(
            ready["whoami"]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let id = who["id"].as_str().unwrap().to_owned();
        let sid = env.next_id("claude-cancel");

        // Leg 1: User `Esc` cancel — Claude Code runs `SessionStart` + `UserPromptSubmit` and NO
        // `Stop` hook on `Esc`, so `reported_activity` remains `Working`. The channel must still
        // push incoming messages with no typed line.
        let started = drv.ask(&json!({
            "kind": "hook",
            "runtime": "claude-code",
            "cwd": proj,
            "event": {"hook_event_name": "SessionStart", "session_id": sid, "cwd": proj}
        }));
        assert_eq!(started["status"], 0, "{started}");
        let prompt = drv.ask(&json!({
            "kind": "hook",
            "runtime": "claude-code",
            "cwd": proj,
            "event": {
                "hook_event_name": "UserPromptSubmit",
                "session_id": sid,
                "cwd": proj,
                "prompt": "cancelled turn with no Stop hook",
            }
        }));
        assert_eq!(prompt["status"], 0, "{prompt}");
        let after_esc = env.rpc(json!({"op": "inspect", "agent": id}));
        assert_eq!(
            after_esc["agent"]["reported_activity"]["activity"], "working",
            "UserPromptSubmit with no Stop leaves reported_activity working: {after_esc}"
        );
        env.restart_with(&id);
        send_peer_message(env, &proj, &id, "wake-claude-after-esc");
        let pushed_after_esc = drv.ask(&json!({"kind": "claude_channel_next", "ack": true}));
        assert!(
            pushed_after_esc["notification"]
                .to_string()
                .contains("wake-claude-after-esc"),
            "Claude channel must push-wake after Esc (no Stop hook, record working) with no typed line: {pushed_after_esc}"
        );

        // Leg 2: `StopFailure` — Claude Code's typed API-failure hook records a Schema-18
        // `ProviderReport::Blocked` (`DeliveryQueue` returns `InputWaiting` while the provider is
        // down, just like Codex's `provider_status::codex`), without ending or deafening the
        // channel; as soon as the block lifts, the channel pushes queued input with no typed line.
        let failed = drv.ask(&json!({
            "kind": "hook",
            "runtime": "claude-code",
            "cwd": proj,
            "event": {
                "hook_event_name": "StopFailure",
                "session_id": sid,
                "cwd": proj,
                "error": "overloaded",
            }
        }));
        assert_eq!(failed["status"], 0, "{failed}");
        send_peer_message(env, &proj, &id, "wake-claude-after-stop-failure");
        let held = env.rpc(json!({"op": "delivery_queue", "agent": id}));
        assert_eq!(
            held["type"], "input_waiting",
            "StopFailure pauses DeliveryQueue while provider block stands: {held}"
        );
        let blocked_inspect = env.rpc(json!({"op": "inspect", "agent": id}));
        let blocked_at = blocked_inspect["agent"]["provider_availability"]["observed_at"]
            .as_str()
            .expect("provider_availability.observed_at")
            .to_owned();
        std::thread::sleep(Duration::from_millis(5));
        let lifted = env.rpc(json!({
            "op": "resume_provider",
            "agent": id,
            "blocked_at": blocked_at,
        }));
        assert_eq!(lifted["type"], "ok", "{lifted}");
        let pushed_after_failure = drv.ask(&json!({"kind": "claude_channel_next", "ack": true}));
        assert!(
            pushed_after_failure["notification"]
                .to_string()
                .contains("wake-claude-after-stop-failure"),
            "Claude channel must survive StopFailure and push-wake with no typed line once lifted: {pushed_after_failure}"
        );

        // Leg 3: Verify readiness holds past 48h when the channel keeps heartbeating (no standby bound).
        let inspected = env.rpc(json!({"op": "inspect", "agent": id}));
        let mut record: AgentRecord = serde_json::from_value(inspected["agent"].clone()).unwrap();
        assert!(
            record.standby.is_none(),
            "Claude channel uses push, not bounded standby"
        );
        let future = Utc::now() + ChronoDuration::hours(48);
        if let Some(delivery) = &mut record.input_delivery {
            delivery.reported_at = future;
        }
        assert_eq!(
            readiness::decide(&record, future, None).state,
            State::Ready { receiving: true },
            "Claude channel stays Ready (verified receiving) at +48h with zero wake ceiling"
        );
    }

    fn idle_wake_codex(env: &Env) {
        let proj = env.fresh_git_project("wake-codex");
        let codex_home = env.tmp.path().join(env.next_id("codex-home"));
        std::fs::create_dir_all(&codex_home).unwrap();
        let transcript = env.tmp.path().join(env.next_id("codex-wake-log"));
        std::fs::write(&transcript, "").unwrap();

        let codex_bin = env.bin_dir.join("codex");
        let mut spec = AgentSpec {
            name: env.next_id("codex-idle"),
            runtime: "codex".into(),
            command: vec![codex_bin.display().to_string()],
            workdir: Some(proj.canonicalize().unwrap()),
            ..Default::default()
        };
        spec.env
            .insert("CODEX_HOME".into(), codex_home.display().to_string());
        spec.env.insert(STANDIN_ENV.into(), "1".into());
        spec.env
            .insert(CODEX_MOCK_ENV.into(), transcript.display().to_string());
        agentdocker_host::provider_input::enable_codex_input(&mut spec, &env.agentdocker_exe)
            .unwrap();
        let started = env.rpc(json!({"op": "run", "spec": spec}));
        assert_eq!(started["type"], "agent", "{started}");
        let id = started["agent"]["id"].as_str().unwrap().to_owned();

        // Wait for `codex-input` to bind `input_delivery` with `paused == false`.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let inspected = env.rpc(json!({"op": "inspect", "agent": id}));
            if inspected["agent"]["input_delivery"]["paused"] == json!(false) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "codex-input did not bind ready: {inspected}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        // Simulate user cancel (`Interrupt` hook) and verify +48h clock has no standby cliff.
        let mut hook_child = Command::new(&env.agentdocker_exe)
            .args(["hook", "codex"])
            .current_dir(&proj)
            .env("HOME", &env.machine_home)
            .env("AGENTDOCKER_HOME", &env.state_home)
            .env("AGENTDOCKER_SOCKET", &env.socket)
            .env("AGENTDOCKER_AGENT_ID", &id)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        hook_child
            .stdin
            .take()
            .unwrap()
            .write_all(
                serde_json::to_vec(&json!({
                    "hook_event_name": "Interrupt",
                    "session_id": "thread-conf-1",
                    "cwd": proj,
                }))
                .unwrap()
                .as_slice(),
            )
            .unwrap();
        let _ = hook_child.wait();

        let inspected = env.rpc(json!({"op": "inspect", "agent": id}));
        let mut record: AgentRecord = serde_json::from_value(inspected["agent"].clone()).unwrap();
        let future = Utc::now() + ChronoDuration::hours(48);
        if let Some(delivery) = &mut record.input_delivery {
            delivery.reported_at = future;
        }
        assert!(matches!(
            readiness::decide(&record, future, None).state,
            State::Ready { .. }
        ));

        // Send message while idle with zero typed line -> bridge starts a turn and proves receipt.
        env.restart_with(&id);
        send_peer_message(env, &proj, &id, "wake-codex-while-idle");
        let wake_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let log = std::fs::read_to_string(&transcript).unwrap_or_default();
            if log.contains("wake-codex-while-idle") {
                break;
            }
            assert!(
                Instant::now() < wake_deadline,
                "codex-input did not wake idle session: {log}"
            );
            std::thread::sleep(Duration::from_millis(30));
        }

        let _ = env.rpc(json!({"op": "stop", "agent": id, "force": true}));
    }

    fn agy_tui_ctl(sock: &Path, req: Value) -> Value {
        let mut stream = UnixStream::connect(sock).expect("connect agy tui ctl");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        writeln!(stream, "{req}").unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("parse agy tui ctl reply")
    }

    fn row_08_supervised_restart() {
        let env = Env::start();
        managed_claude_after_restart(&env);
        managed_agy_after_restart(&env, false);
        managed_agy_after_restart(&env, true);
        // Managed Codex is exercised by idle_wake_codex in the same row.
    }

    fn managed_claude_after_restart(env: &Env) {
        let project = env.fresh_git_project("supervised-channel");
        let listener = UnixListener::bind(project.join(HOOK_SOCKET)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut spec = AgentSpec {
            runtime: "claude-code".into(),
            name: env.next_id("supervised-channel"),
            command: vec![env.bin_dir.join("claude").display().to_string()],
            workdir: Some(project.clone()),
            tty: true,
            ..Default::default()
        };
        agentdocker_host::provider_input::enable_claude_channel(&mut spec, &env.agentdocker_exe)
            .unwrap();
        let launched = env.rpc(json!({"op":"run","spec":spec}));
        let id = launched["agent"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{launched}"));
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            if let Ok((stream, _)) = listener.accept() {
                break stream;
            }
            assert!(
                Instant::now() < deadline,
                "no supervised Claude connection: {launched}"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(12)))
            .unwrap();
        let mut driver = BufReader::new(stream);
        let mut read = |request: Option<Value>| {
            if let Some(request) = request {
                writeln!(driver.get_mut(), "{request}").unwrap();
            }
            let mut line = String::new();
            driver.read_line(&mut line).unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        };
        assert_eq!(read(None)["pid"], launched["agent"]["pid"]);
        let ready = read(Some(json!({"kind":"claude_channel_start","cwd":project})));
        assert_eq!(ready["ready"], true, "{ready}");
        env.restart_with(id);
        send_peer_message(env, &project, id, "managed-channel-after-restart");
        let pushed = read(Some(json!({"kind":"claude_channel_next","ack":true})));
        assert!(
            pushed["notification"]
                .to_string()
                .contains("managed-channel-after-restart"),
            "{pushed}"
        );
        writeln!(driver.get_mut(), "{}", json!({"kind":"exit"})).unwrap();
    }

    fn managed_agy_after_restart(env: &Env, resized: bool) {
        let label = if resized {
            "resized-agy"
        } else {
            "supervised-agy"
        };
        let proj = env.fresh_git_project(label);
        trust_antigravity(env, &proj);
        let ctl = env.tmp.path().join(format!("{label}.sock"));
        let mut spec = AgentSpec {
            runtime: "antigravity".into(),
            name: env.next_id("supervised-agy"),
            command: vec![env.bin_dir.join("agy").display().to_string()],
            workdir: Some(proj.clone()),
            tty: true,
            ..Default::default()
        };
        spec.env
            .insert(AGY_TUI_SOCK_ENV.into(), ctl.display().to_string());
        let started = env.rpc(json!({"op":"run","spec":spec}));
        let id = started["agent"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{started}"));
        let deadline = Instant::now() + Duration::from_secs(8);
        while !ctl.exists() {
            assert!(Instant::now() < deadline, "{started}");
            std::thread::sleep(Duration::from_millis(20));
        }
        let cid = env.next_id("managed-conversation");
        let hook = agy_tui_ctl(
            &ctl,
            json!({"kind":"hook","cwd":proj,
            "event":{"hookEventName":"SessionStart","conversationId":cid,"cwd":proj}}),
        );
        assert_eq!(hook["status"], 0, "{hook}");
        agy_tui_ctl(
            &ctl,
            json!({"kind":"enable_auto_wake","cid":cid,"cwd":proj}),
        );
        // A person who attached and detached may have resized the PTY.
        // Wait for the child to see that size before drawing its idle prompt.
        let screen = if resized {
            let attach = env.rpc(json!({"op":"attach","agent":id,"cols":100,"rows":28}));
            assert_eq!(attach["type"], "events_ready", "{attach}");
            let deadline = Instant::now() + Duration::from_secs(3);
            while agy_tui_ctl(&ctl, json!({"kind":"size"}))["size"] != json!([100, 28]) {
                assert!(Instant::now() < deadline, "owner did not resize");
                std::thread::sleep(Duration::from_millis(20));
            }
            "idle"
        } else {
            "idle_default"
        };
        agy_tui_ctl(&ctl, json!({"kind":"screen","name":screen}));
        env.restart_with(id);
        send_peer_message(env, &proj, id, "managed-agy-after-restart");
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let state = agy_tui_ctl(&ctl, json!({"kind":"state"}));
            if state["wake_turns"]
                .to_string()
                .contains("managed-agy-after-restart")
            {
                break;
            }
            if Instant::now() >= deadline {
                let after = env.rpc(json!({"op":"inspect","agent":id}));
                panic!("no supervised wake: {state} record: {after}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        agy_tui_ctl(&ctl, json!({"kind":"exit"}));
    }

    fn idle_wake_antigravity(env: &Env) {
        agy_terminal(env, false);
    }

    fn agy_terminal(env: &Env, returning: bool) {
        let proj = env.fresh_git_project("wake-agy");
        let setup = env.cli_in(&env.machine_home, &proj, &["setup", "antigravity"]);
        assert!(
            setup.status.success(),
            "{}",
            String::from_utf8_lossy(&setup.stderr)
        );

        let ctl_sock = env.tmp.path().join(env.next_id("agy-tui-ctl.sock"));
        let mut outer = agentdocker_host::pty::Pty::open().unwrap();
        outer.resize(100, 28).unwrap();
        let outer_slave = outer.take_slave().unwrap();
        let outer_master_owned = outer.into_master();
        let outer_reader = std::fs::File::from(outer_master_owned.try_clone().unwrap());
        let mut outer_writer = std::fs::File::from(outer_master_owned);

        // Drain outer PTY output so the `agentdocker agy` relay never blocks on stdout.
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut r = outer_reader;
            let mut sink = [0u8; 4096];
            while let Ok(n) = r.read(&mut sink) {
                if n == 0 {
                    break;
                }
            }
        });

        let path_env = format!(
            "{}:{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
            env.bin_dir.display(),
            env.daemon_bin_dir.display()
        );
        let cid = env.next_id("agy-wake-conv");
        let mut command = Command::new(&env.agentdocker_exe);
        let target = if returning {
            let registered = env.rpc(json!({"op":"register",
                "spec":{"runtime":"antigravity","name":"returning-agy","workdir":proj,"labels":{"session_id":cid}}}));
            let id = registered["agent"]["id"].as_str().unwrap().to_owned();
            assert_eq!(
                env.rpc(json!({"op":"deregister","agent":id}))["type"],
                "agent"
            );
            command
                .args(["reconnect", &id, "--agy"])
                .arg(env.bin_dir.join("agy"));
            Some(id)
        } else {
            command.arg("agy");
            None
        };
        let mut wrapper = command
            .current_dir(&proj)
            .env_clear()
            .env("HOME", &env.machine_home)
            .env("PATH", path_env)
            .env("AGENTDOCKER_HOME", &env.state_home)
            .env("AGENTDOCKER_SOCKET", &env.socket)
            .env("AGENTDOCKER_NO_AUTOSTART", "1")
            .env("AGENTDOCKER_NO_NOTIFICATIONS", "1")
            .env(STANDIN_ENV, "1")
            .env(AGENTDOCKER_EXE_ENV, &env.agentdocker_exe)
            .env(AGY_TUI_SOCK_ENV, &ctl_sock)
            .stdin(Stdio::from(outer_slave.try_clone().unwrap()))
            .stdout(Stdio::from(outer_slave.try_clone().unwrap()))
            .stderr(Stdio::from(outer_slave))
            .spawn()
            .unwrap();

        let sock_deadline = Instant::now() + Duration::from_secs(8);
        while !ctl_sock.exists() {
            assert!(
                Instant::now() < sock_deadline,
                "stand-in agy TUI did not bind ctl socket"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        let hello = agy_tui_ctl(&ctl_sock, json!({"kind": "hello"}));
        assert!(hello["pid"].as_u64().unwrap() > 0, "{hello}");

        let started = agy_tui_ctl(
            &ctl_sock,
            json!({
                "kind": "hook",
                "cwd": proj,
                "event": {"hookEventName": "SessionStart", "conversationId": cid, "cwd": proj}
            }),
        );
        assert_eq!(started["status"], 0, "{started}");
        let agent = find_live_agent(env, "antigravity", &cid);
        let id = agent["id"].as_str().unwrap().to_owned();
        agy_tui_ctl(
            &ctl_sock,
            json!({"kind": "enable_auto_wake", "cid": cid, "cwd": proj}),
        );

        if let Some(expected) = target {
            assert_eq!(id, expected);
            assert_eq!(agent["pid"], hello["pid"]);
            assert_eq!(agent["managed"], false);
            assert_eq!(agent["terminal_reconnect"], true);
            agy_tui_ctl(&ctl_sock, json!({"kind":"screen","name":"idle"}));
            env.restart_with(&id);
            send_peer_message(env, &proj, &id, "agy-return");
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let state = agy_tui_ctl(&ctl_sock, json!({"kind":"state"}));
                if state["wake_turns"].to_string().contains("agy-return") {
                    break;
                }
                assert!(Instant::now() < deadline, "no wake after return: {state}");
                std::thread::sleep(Duration::from_millis(100));
            }
            agy_tui_ctl(&ctl_sock, json!({"kind":"exit"}));
            assert!(wrapper.wait().unwrap().success());
            return;
        }

        // Queue a deliverable message BEFORE cycling through non-idle screens:
        // zero wake bytes may be injected on trust dialog, permission prompt,
        // active turn, unsent draft, modal/unrecognised screen, or user typing.
        env.restart_with(&id);
        send_peer_message(env, &proj, &id, "wake-agy-idle-1");

        for screen in ["untrusted", "permission", "active_turn"] {
            agy_tui_ctl(&ctl_sock, json!({"kind": "screen", "name": screen}));
            std::thread::sleep(Duration::from_millis(450));
            let st = agy_tui_ctl(&ctl_sock, json!({"kind": "state"}));
            assert_eq!(
                st["received_len"], 0,
                "zero bytes may be injected onto `{screen}` screen: {st}"
            );
            assert!(
                st["wake_turns"].as_array().unwrap().is_empty(),
                "must not wake on `{screen}` screen: {st}"
            );
        }

        // Unsent user draft: must report `HeldForDraft` and inject 0 bytes.
        agy_tui_ctl(&ctl_sock, json!({"kind": "screen", "name": "draft"}));
        let draft_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let inspected = env.rpc(json!({"op": "inspect", "agent": id}));
            let rec: AgentRecord = serde_json::from_value(inspected["agent"].clone()).unwrap();
            if readiness::decide(&rec, Utc::now(), None).state == State::HeldForDraft {
                break;
            }
            assert!(
                Instant::now() < draft_deadline,
                "draft screen must report HeldForDraft, got {:?}",
                readiness::decide(&rec, Utc::now(), None)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let st_draft = agy_tui_ctl(&ctl_sock, json!({"kind": "state"}));
        assert_eq!(
            st_draft["received_len"], 0,
            "zero bytes may be injected onto draft composer: {st_draft}"
        );

        // Unrecognised screen settled >= 3s: reports Paused (composer unrecognised) and 0 bytes.
        agy_tui_ctl(&ctl_sock, json!({"kind": "screen", "name": "modal_model"}));
        // Three seconds to pause, and room for a loaded machine beyond them.
        let pause_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let inspected = env.rpc(json!({"op": "inspect", "agent": id}));
            let rec: AgentRecord = serde_json::from_value(inspected["agent"].clone()).unwrap();
            let state = readiness::decide(&rec, Utc::now(), None).state;
            if state == State::Paused {
                assert!(
                    state
                        .words(&rec, Utc::now())
                        .contains("composer screen not recognised")
                );
                break;
            }
            assert!(
                Instant::now() < pause_deadline,
                "unrecognised screen must pause channel after 3s, got {state:?}"
            );
            std::thread::sleep(Duration::from_millis(80));
        }
        assert_eq!(
            agy_tui_ctl(&ctl_sock, json!({"kind": "state"}))["received_len"],
            0
        );

        // Active user typing on idle screen: holds for 3s without injecting wake bytes.
        agy_tui_ctl(&ctl_sock, json!({"kind": "screen", "name": "idle"}));
        outer_writer.write_all(b"x").unwrap();
        outer_writer.flush().unwrap();
        let typed_deadline = Instant::now() + Duration::from_secs(3);
        while agy_tui_ctl(&ctl_sock, json!({"kind": "state"}))["received_utf8"] != "x" {
            assert!(
                Instant::now() < typed_deadline,
                "outer user keystroke did not reach child PTY"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(450));
        let during_typing = agy_tui_ctl(&ctl_sock, json!({"kind": "state"}));
        assert_eq!(
            during_typing["received_utf8"], "x",
            "must not inject wake while user typing hold is active: {during_typing}"
        );

        // Once typing quiet (`3s`) passes with zero further user keystrokes,
        // the owned-PTY channel wakes the idle composer and delivers `"wake-agy-idle-1"`.
        let wake1_deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let st = agy_tui_ctl(&ctl_sock, json!({"kind": "state"}));
            let turns = st["wake_turns"].as_array().unwrap();
            if !turns.is_empty() {
                assert!(
                    turns[0]["injectSteps"]
                        .to_string()
                        .contains("wake-agy-idle-1"),
                    "wake turn must deliver queued message: {turns:?}"
                );
                break;
            }
            assert!(
                Instant::now() < wake1_deadline,
                "antigravity owned-PTY channel did not wake idle composer: {st}"
            );
            std::thread::sleep(Duration::from_millis(60));
        }

        // Verify readiness is now `Ready { receiving: true }` and holds at +48h (no standby cliff).
        let verified_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let inspected = env.rpc(json!({"op": "inspect", "agent": id}));
            let mut rec: AgentRecord = serde_json::from_value(inspected["agent"].clone()).unwrap();
            if readiness::decide(&rec, Utc::now(), None).state == (State::Ready { receiving: true })
            {
                let future = Utc::now() + ChronoDuration::hours(48);
                if let Some(pty) = &mut rec.pty_channel {
                    pty.reported_at = future;
                }
                assert_eq!(
                    readiness::decide(&rec, future, None).state,
                    State::Ready { receiving: true },
                    "antigravity PTY channel stays Ready (verified) at +48h with zero wake ceiling"
                );
                break;
            }
            assert!(
                Instant::now() < verified_deadline,
                "record did not reach Ready(receiving: true)"
            );
            std::thread::sleep(Duration::from_millis(40));
        }

        // Leg 2: After `Esc` (`Stop` with `terminationReason: "USER_CANCELED", fullyIdle: true`),
        // `Stop`-hook standby yields to the active PTY channel (record does NOT end listening),
        // holds for `CANCEL_QUIET` (`10s`), and then wakes automatically with zero typed line.
        let _ = agy_tui_ctl(
            &ctl_sock,
            json!({
                "kind": "hook",
                "cwd": proj,
                "event": {
                    "hookEventName": "PreInvocation",
                    "conversationId": cid,
                    "cwd": proj,
                    "invocationNum": 0,
                    "userPrompt": "work before esc",
                }
            }),
        );
        let cancelled = agy_tui_ctl(
            &ctl_sock,
            json!({
                "kind": "hook",
                "cwd": proj,
                "event": {
                    "hookEventName": "Stop",
                    "conversationId": cid,
                    "cwd": proj,
                    "terminationReason": "USER_CANCELED",
                    "fullyIdle": true,
                }
            }),
        );
        assert_eq!(cancelled["status"], 0, "{cancelled}");
        agy_tui_ctl(&ctl_sock, json!({"kind": "screen", "name": "idle"}));
        let after_esc_rec: AgentRecord =
            serde_json::from_value(env.rpc(json!({"op": "inspect", "agent": id}))["agent"].clone())
                .unwrap();
        assert_ne!(
            readiness::decide(&after_esc_rec, Utc::now(), None).state,
            State::StandbyEnded,
            "active PTY channel must suppress StandbyEnded on Esc"
        );

        send_peer_message(env, &proj, &id, "wake-agy-after-esc");
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            agy_tui_ctl(&ctl_sock, json!({"kind": "state"}))["wake_turns"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "post-Esc CANCEL_QUIET window must hold wake briefly after user cancel"
        );

        let wake2_deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let st = agy_tui_ctl(&ctl_sock, json!({"kind": "state"}));
            let turns = st["wake_turns"].as_array().unwrap();
            if turns.len() >= 2 {
                assert!(
                    turns[1]["injectSteps"]
                        .to_string()
                        .contains("wake-agy-after-esc"),
                    "post-Esc wake must deliver queued message with zero typed line: {turns:?}"
                );
                break;
            }
            assert!(
                Instant::now() < wake2_deadline,
                "antigravity PTY channel did not wake after Esc + CANCEL_QUIET: {st}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }

        // Leg 3: what the real CLI does when a turn is cancelled with Esc: it
        // runs no hook at all, so the hooks' last word stays "in a turn". The
        // empty composer, drawn after that word and standing since, is what
        // tells; the wake waits out the cancel's quiet and then goes.
        let _ = agy_tui_ctl(
            &ctl_sock,
            json!({
                "kind": "hook",
                "cwd": proj,
                "event": {
                    "hookEventName": "PreInvocation",
                    "conversationId": cid,
                    "cwd": proj,
                    "invocationNum": 0,
                    "userPrompt": "work before an esc that no hook reports",
                }
            }),
        );
        agy_tui_ctl(&ctl_sock, json!({"kind": "screen", "name": "active_turn"}));
        std::thread::sleep(Duration::from_millis(450));
        agy_tui_ctl(&ctl_sock, json!({"kind": "screen", "name": "idle"}));
        send_peer_message(env, &proj, &id, "wake-agy-after-silent-esc");
        std::thread::sleep(Duration::from_millis(2000));
        assert_eq!(
            agy_tui_ctl(&ctl_sock, json!({"kind": "state"}))["wake_turns"]
                .as_array()
                .unwrap()
                .len(),
            2,
            "a cancel no hook reported still has a cancel's quiet"
        );
        let wake3_deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let st = agy_tui_ctl(&ctl_sock, json!({"kind": "state"}));
            let turns = st["wake_turns"].as_array().unwrap();
            if turns.len() >= 3 {
                assert!(
                    turns[2]["injectSteps"]
                        .to_string()
                        .contains("wake-agy-after-silent-esc"),
                    "the wake after a silent cancel must deliver the queued message: {turns:?}"
                );
                break;
            }
            assert!(
                Instant::now() < wake3_deadline,
                "the channel stayed deaf after a cancel that no hook reported: {st}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }

        let _ = agy_tui_ctl(&ctl_sock, json!({"kind": "exit"}));
        let status = wrapper.wait().unwrap();
        assert_eq!(status.code(), Some(0), "wrapper must propagate clean exit");
    }

    fn idle_wake_opencode(env: &Env) {
        let proj = env.fresh_git_project("wake-opencode");
        let sid = env.next_id("oc-wake");
        let sender = env.rpc(json!({
            "op": "register",
            "spec": {"name": env.next_id("peer"), "runtime": "custom", "workdir": proj}
        }));
        let sender_id = sender["agent"]["id"].as_str().unwrap().to_owned();

        // Inside one live Node process, register via SessionStart, simulate a
        // cancelled turn (`session.error`), go idle (`session.idle` starts
        // `agentdocker watch`), send a message over the daemon socket, and
        // assert `client.session.promptAsync` receives the wake with zero typed line.
        let wake_script = format!(
            r#"
            let wokenText = null;
            let resolveWake;
            const woke = new Promise((r) => {{ resolveWake = r; }});
            const hooks = await AgentDocker({{
              directory: {dir},
              client: {{
                session: {{
                  promptAsync: async (req) => {{
                    wokenText = req?.body?.parts?.[0]?.text ?? "";
                    resolveWake(wokenText);
                    return {{}};
                  }}
                }}
              }}
            }});
            await hooks["experimental.chat.system.transform"]({{ sessionID: {sid} }}, {{ system: [] }});
            const listed = await rpc({{ op: "list", all: false }});
            const me = listed.agents.find((a) => a.spec?.labels?.session_id === {sid});
            // Simulate a cancelled/aborted turn, then enter idle watch.
            await hooks.event({{ event: {{ type: "session.error", properties: {{ sessionID: {sid} }} }} }});
            await hooks.event({{ event: {{ type: "session.idle", properties: {{ sessionID: {sid} }} }} }});
            setTimeout(() => {{
              rpc({{
                op: "send",
                from: {sender},
                to: me.id,
                kind: "chat",
                payload: {{ text: "wake-opencode-while-idle" }}
              }});
            }}, 150);
            const result = await Promise.race([
              woke,
              new Promise((_, rej) => setTimeout(() => rej(new Error("opencode watch did not wake")), 8000))
            ]);
            await hooks.event({{ event: {{ type: "session.deleted", properties: {{ sessionID: {sid} }} }} }});
            console.log(JSON.stringify({{ woken: result, standby: me.standby ?? null }}));
            "#,
            dir = serde_json::to_string(&proj.to_string_lossy()).unwrap(),
            sid = serde_json::to_string(&sid).unwrap(),
            sender = serde_json::to_string(&sender_id).unwrap(),
        );
        let res = run_opencode_js(env, &proj, &wake_script);
        assert!(
            res["standby"].is_null(),
            "OpenCode uses watch + promptAsync, not standby: {res}"
        );
        assert!(
            res["woken"]
                .as_str()
                .is_some_and(|t| t.contains("wake-opencode-while-idle")),
            "{res}"
        );
    }

    // --- Row 9: ManagedLaunch ---

    fn create_ready_card(env: &Env, proj: &Path, title: &str) -> String {
        let created = env.rpc(json!({
            "op": "task_create",
            "from": "user",
            "project": proj,
            "title": title,
            "column": "ready",
        }));
        assert_eq!(created["type"], "task", "{created}");
        created["task"]["id"].as_str().unwrap().to_owned()
    }

    fn managed_launch_claude_code(env: &Env) {
        assert!(agentdocker_core::crew::supported("claude-code"));
        let proj = env.fresh_git_project("launch-claude");
        let card = create_ready_card(env, &proj, "Managed launch claude card");
        let started = env.rpc(json!({
            "op": "task_start",
            "from": "user",
            "task": card,
            "runtime": "claude-code",
            "workdir": proj,
        }));
        assert_eq!(started["type"], "agent", "{started}");
        let cmd = started["agent"]["spec"]["command"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        assert!(
            cmd.windows(2).any(|w| {
                w[0] == "--dangerously-load-development-channels" && w[1] == "server:agentdocker"
            }),
            "task_start claude-code must inject channel flag: {cmd:?}"
        );
        assert_eq!(
            started["agent"]["spec"]["env"]["AGENTDOCKER_CLAUDE_CHANNEL_INPUT"],
            "1"
        );
        let task_detail = env.rpc(json!({"op": "task_get", "task": card}));
        assert_eq!(
            task_detail["task"]["assignee"], started["agent"]["id"],
            "{task_detail}"
        );
    }

    fn managed_launch_codex(env: &Env) {
        assert!(agentdocker_core::crew::supported("codex"));
        let proj = env.fresh_git_project("launch-codex");
        let card = create_ready_card(env, &proj, "Managed launch codex card");
        let started = env.rpc(json!({
            "op": "task_start",
            "from": "user",
            "task": card,
            "runtime": "codex",
            "workdir": proj,
        }));
        assert_eq!(started["type"], "agent", "{started}");
        let cmd_str = started["agent"]["spec"]["command"].to_string();
        assert!(
            cmd_str.contains("codex-input") || cmd_str.contains("codex-native-launch"),
            "task_start codex must wrap with managed input controller: {cmd_str}"
        );
        let task_detail = env.rpc(json!({"op": "task_get", "task": card}));
        assert_eq!(task_detail["task"]["assignee"], started["agent"]["id"]);
    }

    fn trust_antigravity(env: &Env, proj: &Path) {
        let canon_proj = proj.canonicalize().unwrap();

        // Wire antigravity hooks + trust `canon_proj` in the daemon's `machine_home`.
        let setup = env.cli_in(&env.machine_home, proj, &["setup", "antigravity"]);
        assert!(
            setup.status.success(),
            "{}",
            String::from_utf8_lossy(&setup.stderr)
        );
        let agy_dir = env.machine_home.join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&agy_dir).unwrap();
        std::fs::write(
            agy_dir.join("settings.json"),
            serde_json::to_vec(&json!({"trustedWorkspaces": [canon_proj]})).unwrap(),
        )
        .unwrap();
    }

    fn managed_launch_antigravity(env: &Env) {
        assert!(agentdocker_core::crew::supported("antigravity"));
        let proj = env.fresh_git_project("launch-agy");
        trust_antigravity(env, &proj);
        let card = create_ready_card(env, &proj, "Managed launch antigravity card");
        let started = env.rpc(json!({
            "op": "task_start",
            "from": "user",
            "task": card,
            "runtime": "antigravity",
            "workdir": proj,
        }));
        assert_eq!(started["type"], "agent", "{started}");
        let cmd = started["agent"]["spec"]["command"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        assert!(
            cmd.windows(2)
                .any(|w| w[0] == "-i" && w[1].contains("Managed launch antigravity card")),
            "task_start antigravity must pass initial card prompt via -i: {cmd:?}"
        );
        assert!(
            started["agent"]["standby"]["bound_secs"].as_u64().unwrap() > 0,
            "task_start antigravity must arm standby: {started}"
        );
    }

    // --- Row 10: TruthfulStatus ---

    fn assert_common_unconfigured_and_waiting(runtime: &str) {
        let now = Utc::now();
        let birth = now - ChronoDuration::minutes(10);
        let mut unconfigured = AgentRecord::new(
            AgentSpec {
                name: format!("{runtime}-plain"),
                runtime: runtime.into(),
                ..Default::default()
            },
            false,
            birth,
        );
        unconfigured.status = AgentStatus::Running;
        unconfigured.started_at = Some(birth);
        unconfigured.process_started_at = Some(birth);
        assert_eq!(
            readiness::decide(&unconfigured, now, None).state,
            State::Unreachable,
            "{runtime} with zero adapter contact past grace must read Unreachable"
        );

        let mut contacted = unconfigured.clone();
        contacted.adapter_contacts.insert(
            AdapterKind::Mcp,
            AdapterContact {
                process_started_at: birth,
                observed_at: now,
            },
        );
        let expected_mcp_only = if runtime == "antigravity" {
            State::AwaitsFirstPrompt
        } else {
            State::WaitsForPrompt
        };
        assert_eq!(
            readiness::decide(&contacted, now, None).state,
            expected_mcp_only,
            "{runtime} with MCP contact alone must read {expected_mcp_only:?}"
        );
    }

    fn truthful_status_claude_code(env: &Env) {
        assert_common_unconfigured_and_waiting("claude-code");

        // A `claude` started plain without
        // `--dangerously-load-development-channels server:agentdocker` must read
        // as NOT listening (`Messages may wait for its next prompt`) in `ps`,
        // even when `--claude-channel` is on its MCP registration.
        let proj = env.fresh_git_project("status-claude-plain");
        let mut drv = env.spawn_driver("claude", &[], &proj);
        let res = drv.ask(&json!({
            "kind": "mcp_whoami",
            "runtime": "claude-code",
            "cwd": proj,
            "claude_channel": true,
            "channel_env": true,
        }));
        let who: Value = serde_json::from_str(
            res["whoami"]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let plain_id = who["id"].as_str().unwrap();
        let inspected = env.rpc(json!({"op": "inspect", "agent": plain_id}));
        assert!(
            inspected["agent"]["input_delivery"].is_null(),
            "plain claude without channel flag must NOT bind input_delivery: {inspected}"
        );
        let ps_out = env.cli_in(&env.machine_home, &proj, &["ps", "--input-details"]);
        let ps_text = String::from_utf8_lossy(&ps_out.stdout);
        assert!(
            ps_text.contains("Messages may wait for its next prompt"),
            "plain claude must read as waiting for prompt in ps: {ps_text}"
        );
    }

    fn truthful_status_codex(_env: &Env) {
        assert_common_unconfigured_and_waiting("codex");
        let now = Utc::now();
        let birth = now - ChronoDuration::minutes(5);
        let mut live = AgentRecord::new(
            AgentSpec {
                name: "codex-live".into(),
                runtime: "codex".into(),
                ..Default::default()
            },
            true,
            birth,
        );
        live.status = AgentStatus::Running;
        live.process_started_at = Some(birth);
        live.input_delivery = Some(agentdocker_core::InputDelivery {
            retained: None,
            process_started_at: birth,
            paused: false,
            pause_reason: None,
            reported_at: now,
            received: None,
            received_at: None,
            typing_until: None,
        });
        assert_eq!(
            readiness::decide(&live, now, None).state,
            State::Ready { receiving: false }
        );
    }

    fn truthful_status_antigravity(_env: &Env) {
        assert_common_unconfigured_and_waiting("antigravity");
        let now = Utc::now();
        let birth = now - ChronoDuration::minutes(5);
        let mut agy = AgentRecord::new(
            AgentSpec {
                name: "agy-live".into(),
                runtime: "antigravity".into(),
                ..Default::default()
            },
            false,
            birth,
        );
        agy.status = AgentStatus::Running;
        agy.process_started_at = Some(birth);
        agy.adapter_contacts.insert(
            AdapterKind::Mcp,
            AdapterContact {
                process_started_at: birth,
                observed_at: now,
            },
        );
        let before_first_turn = readiness::decide(&agy, now, None);
        assert_eq!(before_first_turn.state, State::AwaitsFirstPrompt);
        assert!(
            before_first_turn
                .state
                .words(&agy, now)
                .contains("Waiting for its first prompt")
                && before_first_turn
                    .state
                    .words(&agy, now)
                    .contains("type \"ready\"")
        );

        agy.adapter_contacts.insert(
            AdapterKind::Hooks,
            AdapterContact {
                process_started_at: birth,
                observed_at: now,
            },
        );
        assert_eq!(
            readiness::decide(&agy, now, None).state,
            State::WaitsForPrompt,
            "antigravity after a turn without standby must read WaitsForPrompt"
        );
        let until = now + ChronoDuration::minutes(25);
        agy.standby = Some(Standby {
            bound_secs: 1800,
            set_by: "user".into(),
            launched: false,
            standing_by: Some(StandingBy {
                since: now,
                until,
                pid: 4242,
                born: birth,
            }),
            listening_until: Some(until),
            ended: None,
        });
        let standing = readiness::decide(&agy, now, None);
        assert_eq!(standing.state, State::StandingBy);
        assert!(
            standing
                .state
                .words(&agy, now)
                .contains("Standing by for messages")
        );

        // Past the standby window -> StandbyEnded ("not listening").
        if let Some(sb) = &mut agy.standby {
            sb.standing_by = None;
            sb.ended = Some(StandbyEnded {
                at: until,
                reason: StandbyEnd::Bound,
            });
        }
        let expired = now + ChronoDuration::minutes(31);
        let ended = readiness::decide(&agy, expired, None);
        assert_eq!(ended.state, State::StandbyEnded);
        assert!(ended.state.words(&agy, expired).contains("not listening"));

        // Owned-PTY channel states: Ready, HeldForDraft, and Paused with cause.
        let mut pty_rec = agentdocker_core::PtyChannelRecord::new(
            birth,
            agentdocker_core::PtyChannelSurface::TerminalWrapper,
            now,
        );
        pty_rec.apply_report(
            agentdocker_core::PtyChannelReport::State {
                surface: agentdocker_core::PtyChannelSurface::TerminalWrapper,
                screen: agentdocker_core::PtyScreenObservation::EmptyIdle,
                typing_until: None,
                idle_since: None,
            },
            now,
            true,
            None,
        );
        agy.pty_channel = Some(pty_rec.clone());
        assert_eq!(
            readiness::decide(&agy, now, None).state,
            State::Ready { receiving: false }
        );

        pty_rec.apply_report(
            agentdocker_core::PtyChannelReport::State {
                surface: agentdocker_core::PtyChannelSurface::TerminalWrapper,
                screen: agentdocker_core::PtyScreenObservation::DraftPresent,
                typing_until: None,
                idle_since: None,
            },
            now,
            true,
            None,
        );
        agy.pty_channel = Some(pty_rec.clone());
        let draft_dec = readiness::decide(&agy, now, None);
        assert_eq!(draft_dec.state, State::HeldForDraft);
        assert_eq!(
            draft_dec.state.words(&agy, now),
            "Waiting for an unsent draft in its composer"
        );

        pty_rec.apply_report(
            agentdocker_core::PtyChannelReport::State {
                surface: agentdocker_core::PtyChannelSurface::TerminalWrapper,
                screen: agentdocker_core::PtyScreenObservation::Unrecognised,
                typing_until: None,
                idle_since: None,
            },
            now,
            true,
            None,
        );
        let paused_at = now + ChronoDuration::seconds(4);
        pty_rec.apply_report(
            agentdocker_core::PtyChannelReport::State {
                surface: agentdocker_core::PtyChannelSurface::TerminalWrapper,
                screen: agentdocker_core::PtyScreenObservation::Unrecognised,
                typing_until: None,
                idle_since: None,
            },
            paused_at,
            true,
            None,
        );
        agy.standby = None;
        agy.pty_channel = Some(pty_rec);
        let paused_dec = readiness::decide(&agy, paused_at, None);
        assert_eq!(paused_dec.state, State::Paused);
        assert_eq!(
            paused_dec.state.words(&agy, paused_at),
            "Not receiving messages · composer screen not recognised"
        );
    }

    fn truthful_status_opencode(_env: &Env) {
        let now = Utc::now();
        let birth = now - ChronoDuration::minutes(10);
        let mut oc = AgentRecord::new(
            AgentSpec {
                name: "opencode-1".into(),
                runtime: "opencode".into(),
                ..Default::default()
            },
            false,
            birth,
        );
        oc.status = AgentStatus::Running;
        oc.started_at = Some(birth);
        oc.process_started_at = Some(birth);
        assert_eq!(
            readiness::decide(&oc, now, None),
            readiness::Decision {
                state: State::Unreachable,
                fix: Fix::SetupThenReconnect,
            }
        );
        oc.adapter_contacts.insert(
            AdapterKind::Hooks,
            AdapterContact {
                process_started_at: birth,
                observed_at: now,
            },
        );
        assert_eq!(
            readiness::decide(&oc, now, None),
            readiness::Decision {
                state: State::WaitsForPrompt,
                fix: Fix::None,
            }
        );
    }

    fn truthful_status_mcp_only<T: RuntimeTarget>(_env: &Env) {
        assert_common_unconfigured_and_waiting(T::NAME);
        let now = Utc::now();
        let birth = now - ChronoDuration::minutes(5);
        let mut rec = AgentRecord::new(
            AgentSpec {
                name: format!("{}-1", T::NAME),
                runtime: T::NAME.into(),
                ..Default::default()
            },
            false,
            birth,
        );
        rec.status = AgentStatus::Running;
        rec.process_started_at = Some(birth);
        rec.adapter_contacts.insert(
            AdapterKind::Mcp,
            AdapterContact {
                process_started_at: birth,
                observed_at: now,
            },
        );
        assert_eq!(
            readiness::decide(&rec, now, None),
            readiness::Decision {
                state: State::WaitsForPrompt,
                fix: Fix::ReadInbox,
            },
            "{}",
            T::NAME
        );
    }

    // --- Regression proof for plain Antigravity standby fallback & Windows Partial tier ---

    fn antigravity_chained_standby_falls_short_of_idle_wake_and_reads_partial() {
        let agy_spec = spec("antigravity").unwrap();
        assert_eq!(agy_spec.support_tier(), SupportTier::Supported);
        assert!(agy_spec.missing_capabilities().is_empty());
        // On Windows (no hooks or owned Unix PTY), Antigravity remains MCP-only Partial.
        assert!(
            !agy_spec
                .capabilities_on("windows")
                .contains(&Capability::IdleWake)
        );

        // 1. Without an active PTY channel, past STANDBY_MAX_SECS (+48h) chained standby expires.
        let now = Utc::now();
        let birth = now - ChronoDuration::minutes(1);
        let mut agy = AgentRecord::new(
            AgentSpec {
                name: "agy-standby".into(),
                runtime: "antigravity".into(),
                labels: BTreeMap::from([("session_id".into(), "conv-1".into())]),
                ..Default::default()
            },
            false,
            birth,
        );
        agy.status = AgentStatus::Running;
        agy.process_started_at = Some(birth);
        agy.adapter_contacts.insert(
            AdapterKind::Hooks,
            AdapterContact {
                process_started_at: birth,
                observed_at: now,
            },
        );
        let max_until =
            now + ChronoDuration::seconds(agentdocker_core::agent::STANDBY_MAX_SECS as i64);
        agy.standby = Some(Standby {
            bound_secs: agentdocker_core::agent::STANDBY_MAX_SECS,
            set_by: "user".into(),
            launched: true,
            standing_by: None,
            listening_until: Some(max_until),
            ended: Some(StandbyEnded {
                at: max_until,
                reason: StandbyEnd::Bound,
            }),
        });
        let after_48h = now + ChronoDuration::hours(48);
        assert_eq!(
            readiness::decide(&agy, after_48h, None).state,
            State::StandbyEnded,
            "chained standby expires past its bound"
        );

        // 2. After a user cancel (`USER_CANCELED`), `Stop` calls `standby_stopped` and stops listening.
        let env = Env::start();
        let proj = env.fresh_git_project("agy-cancel");
        let setup = env.cli_in(&env.machine_home, &proj, &["setup", "antigravity"]);
        assert!(setup.status.success());
        let mut drv = env.spawn_driver("agy", &[], &proj);
        let cid = env.next_id("agy-cancel-conv");
        drv.ask(&json!({
            "kind": "hook",
            "runtime": "antigravity",
            "cwd": proj,
            "event": {"hookEventName": "SessionStart", "conversationId": cid, "cwd": proj}
        }));
        let agent = find_live_agent(&env, "antigravity", &cid);
        let id = agent["id"].as_str().unwrap();
        let armed = env.rpc(json!({
            "op": "standby_set",
            "agent": "user",
            "target": id,
            "bound_secs": 3600,
        }));
        assert_eq!(armed["type"], "agent", "{armed}");

        let cancelled = drv.ask(&json!({
            "kind": "hook",
            "runtime": "antigravity",
            "cwd": proj,
            "event": {
                "hookEventName": "Stop",
                "conversationId": cid,
                "cwd": proj,
                "terminationReason": "USER_CANCELED",
                "fullyIdle": true,
            }
        }));
        assert_eq!(cancelled["status"], 0);
        let after = env.rpc(json!({"op": "inspect", "agent": id}));
        let record: AgentRecord = serde_json::from_value(after["agent"].clone()).unwrap();
        assert_eq!(
            readiness::decide(&record, Utc::now(), None).state,
            State::StandbyEnded,
            "user cancel ends standby listening"
        );
    }

    // --- Row 11: ResumeOwnRecord ---

    fn resume_own_record_hook(
        env: &Env,
        bin: &str,
        runtime: &str,
        resume_args: &[&str],
        session_id: &str,
        make_event: impl Fn(&Path) -> Value,
    ) {
        let proj = env.fresh_git_project(&format!("resume-{runtime}"));
        let event = make_event(&proj);
        let mut drv1 = env.spawn_driver(bin, &[], &proj);
        let first = drv1.ask(&json!({
            "kind": "hook",
            "runtime": runtime,
            "cwd": proj,
            "event": event,
        }));
        assert_eq!(first["status"], 0, "{first}");
        let id = find_live_agent(env, runtime, session_id)["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let name = env.next_id(&format!("keep-{runtime}"));
        assert_eq!(
            env.rpc(json!({"op": "rename", "agent": id, "name": name}))["type"],
            "agent"
        );
        assert_eq!(
            env.rpc(json!({
                "op": "role_save",
                "from": "user",
                "project": proj,
                "role": "reviewer",
                "name": "Reviewer",
                "tools": [],
            }))["type"],
            "role_def"
        );
        assert_eq!(
            env.rpc(json!({
                "op": "role_assign",
                "from": "user",
                "agent": id,
                "add": ["reviewer"],
                "remove": [],
            }))["type"],
            "agent"
        );
        assert_eq!(
            env.rpc(json!({
                "op": "send",
                "from": "user",
                "to": id,
                "kind": "chat",
                "payload": "welcome back",
            }))["type"],
            "sent"
        );
        assert_eq!(
            env.rpc(json!({"op": "deregister", "agent": id}))["type"],
            "agent"
        );
        drop(drv1);

        let mut drv2 = env.spawn_driver(bin, resume_args, &proj);
        let second = drv2.ask(&json!({
            "kind": "hook",
            "runtime": runtime,
            "cwd": proj,
            "event": event,
        }));
        assert_eq!(second["status"], 0, "{second}");
        let resumed = find_live_agent(env, runtime, session_id);
        assert_eq!(
            resumed["id"], id,
            "{runtime} must resume its own record: {resumed}"
        );
        assert_eq!(resumed["spec"]["name"], name, "{resumed}");
        assert_eq!(resumed["spec"]["labels"]["role"], "reviewer", "{resumed}");
        assert_eq!(
            resumed["pid"].as_u64().unwrap() as u32,
            drv2.pid,
            "{resumed}"
        );
    }

    // Use the real terminal command and socket. The provider fixture speaks
    // through a private test socket, leaving the person's PTY untouched.
    fn claude_terminal_return(env: &Env) {
        let project = env.fresh_git_project("terminal-return");
        let sid = env.next_id("first");
        let prior = env.rpc(json!({
            "op":"register",
            "spec":{"runtime":"claude-code", "name":"editor", "workdir":project,
                "labels":{"session_id":sid}},
        }));
        assert_eq!(prior["type"], "agent", "{prior}");
        let id = prior["agent"]["id"].as_str().unwrap();
        assert_eq!(
            env.rpc(json!({"op":"deregister","agent":id}))["type"],
            "agent"
        );
        let listener = UnixListener::bind(project.join(HOOK_SOCKET)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut terminal = agentdocker_host::pty::Pty::open().unwrap();
        let slave = terminal.take_slave().unwrap();
        let mut launcher = Command::new(&env.agentdocker_exe)
            .args(["reconnect", id, "--claude"])
            .arg(env.bin_dir.join("claude"))
            .current_dir(&env.machine_home)
            .env_clear()
            .env("HOME", &env.machine_home)
            .env("PATH", "/usr/bin:/bin")
            .env("AGENTDOCKER_HOME", &env.state_home)
            .env("AGENTDOCKER_SOCKET", &env.socket)
            .env("AGENTDOCKER_NO_AUTOSTART", "1")
            .env(STANDIN_ENV, "1")
            .env(AGENTDOCKER_EXE_ENV, &env.agentdocker_exe)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            if let Ok((stream, _)) = listener.accept() {
                break stream;
            }
            if launcher.try_wait().unwrap().is_some() || Instant::now() > deadline {
                let _ = launcher.kill();
                let out = launcher.wait_with_output().unwrap();
                panic!(
                    "terminal return failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(12)))
            .unwrap();
        let mut driver = BufReader::new(stream);
        let mut read = |cmd: Option<Value>| {
            if let Some(request) = cmd {
                writeln!(driver.get_mut(), "{request}").unwrap();
            }
            let mut line = String::new();
            driver.read_line(&mut line).unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        };
        assert_eq!(read(None)["pid"], launcher.id(), "Claude replaces the CLI");
        let pending = env.rpc(json!({"op":"inspect","agent":id}));
        let record: AgentRecord = serde_json::from_value(pending["agent"].clone()).unwrap();
        assert!(!record.managed && !record.spec.tty && record.terminal_reconnect);
        assert_eq!(record.status, AgentStatus::Created);
        let consent = readiness::decide(&record, Utc::now(), None);
        assert_eq!(consent.state, State::AwaitsChannelConsent);
        assert_eq!(consent.fix, Fix::AcceptInTerminal);
        assert_eq!(consent.command("claude-code"), None);
        let sent = agentdocker_core::RecipientReadiness::from_decision(&record, &consent).unwrap();
        let decoded: agentdocker_core::RecipientReadiness =
            serde_json::from_value(json!(sent)).unwrap();
        assert_eq!(decoded.decision().as_ref(), Some(&consent));
        assert_eq!(
            consent.hint(),
            "Its prompt is in the terminal where you brought it back."
        );
        let next = env.next_id("resumed");
        let started = read(Some(json!({
            "kind":"hook","runtime":"claude-code","cwd":project,
            "event":{"hook_event_name":"SessionStart","session_id":next,"source":"resume","cwd":project}
        })));
        assert_eq!(started["status"], 0, "{started}");
        let back = find_live_agent(env, "claude-code", &next);
        assert_eq!(back["id"], id);
        assert_eq!(back["status"]["state"], "running");
        let ready = read(Some(json!({"kind":"claude_channel_start","cwd":project})));
        assert_eq!(ready["ready"], true, "{ready}");
        let who: Value = serde_json::from_str(
            ready["whoami"]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(who["id"], id);
        env.restart_with(id);
        send_peer_message(env, &project, id, "after-return");
        let pushed = read(Some(json!({"kind":"claude_channel_next","ack":true})));
        assert!(
            pushed["notification"].to_string().contains("after-return"),
            "{pushed}"
        );
        writeln!(driver.get_mut(), "{}", json!({"kind":"exit"})).unwrap();
        assert!(launcher.wait().unwrap().success());
    }

    fn resume_own_record_claude_code(env: &Env) {
        claude_terminal_return(env);
        let sid = env.next_id("claude-res");
        resume_own_record_hook(
            env,
            "claude",
            "claude-code",
            &["--resume", &sid],
            &sid,
            |proj| {
                json!({
                    "hook_event_name": "SessionStart",
                    "session_id": sid,
                    "cwd": proj,
                })
            },
        );
    }

    fn resume_own_record_codex(env: &Env) {
        let sid = env.next_id("codex-res");
        resume_own_record_hook(env, "codex", "codex", &["resume", &sid], &sid, |proj| {
            json!({
                "hook_event_name": "SessionStart",
                "session_id": sid,
                "cwd": proj,
            })
        });
    }

    fn resume_own_record_antigravity(env: &Env) {
        agy_terminal(env, true);
        let cid = env.next_id("agy-res");
        let eq_flag = format!("--conversation={cid}");
        resume_own_record_hook(env, "agy", "antigravity", &[&eq_flag], &cid, |proj| {
            json!({
                "hookEventName": "SessionStart",
                "conversationId": cid,
                "cwd": proj,
            })
        });
    }

    fn resume_own_record_opencode(env: &Env) {
        let proj = env.fresh_git_project("resume-opencode");
        let sid = env.next_id("oc-res");
        let name = env.next_id("keep-oc");
        let script1 = format!(
            r#"
            const hooks = await AgentDocker({{
              directory: {dir},
              client: {{ session: {{ promptAsync: async () => ({{}}) }} }}
            }});
            const out = {{ system: [] }};
            await hooks["experimental.chat.system.transform"]({{ sessionID: {sid} }}, out);
            const listed = await rpc({{ op: "list", all: false }});
            const me = listed.agents.find((a) => a.spec?.labels?.session_id === {sid});
            await rpc({{ op: "rename", agent: me.id, name: {name} }});
            await rpc({{ op: "role_save", from: "user", project: {dir}, role: "reviewer", name: "Reviewer", tools: [] }});
            await rpc({{ op: "role_assign", from: "user", agent: me.id, add: ["reviewer"], remove: [] }});
            await rpc({{ op: "deregister", agent: me.id }});
            console.log(JSON.stringify({{ id: me.id }}));
            "#,
            dir = serde_json::to_string(&proj.to_string_lossy()).unwrap(),
            sid = serde_json::to_string(&sid).unwrap(),
            name = serde_json::to_string(&name).unwrap(),
        );
        let first = run_opencode_js(env, &proj, &script1);
        let id = first["id"].as_str().unwrap().to_owned();

        let script2 = format!(
            r#"
            const hooks = await AgentDocker({{
              directory: {dir},
              client: {{ session: {{ promptAsync: async () => ({{}}) }} }}
            }});
            const out = {{ system: [] }};
            await hooks["experimental.chat.system.transform"]({{ sessionID: {sid} }}, out);
            const listed = await rpc({{ op: "list", all: false }});
            const me = listed.agents.find((a) => a.spec?.labels?.session_id === {sid});
            await hooks.event({{ event: {{ type: "session.deleted", properties: {{ sessionID: {sid} }} }} }});
            console.log(JSON.stringify({{ me }}));
            "#,
            dir = serde_json::to_string(&proj.to_string_lossy()).unwrap(),
            sid = serde_json::to_string(&sid).unwrap(),
        );
        let second = run_opencode_js(env, &proj, &script2);
        assert_eq!(second["me"]["id"], id, "{second}");
        assert_eq!(second["me"]["spec"]["name"], name, "{second}");
        assert_eq!(
            second["me"]["spec"]["labels"]["role"], "reviewer",
            "{second}"
        );
    }

    fn runtimes_cli_and_json_report_support_tier_and_missing_capabilities() {
        let env = Env::start();
        let proj = env.fresh_git_project("runtimes-cli");

        let table_out = env.cli_in(&env.machine_home, &proj, &["runtimes"]);
        assert!(table_out.status.success());
        let text = String::from_utf8_lossy(&table_out.stdout);
        assert!(text.contains("SUPPORT"), "{text}");
        assert!(text.contains("supported"), "{text}");
        assert!(
            !text.contains("partial: lacks idle wake\n"),
            "antigravity must graduate to supported on Unix: {text}"
        );
        assert!(
            text.contains("partial: lacks model report, managed launch"),
            "{text}"
        );

        let json_out = env.cli_in(&env.machine_home, &proj, &["runtimes", "--json"]);
        assert!(json_out.status.success());
        let rows: Vec<RuntimeInfo> = serde_json::from_slice(&json_out.stdout).unwrap();
        let by_name = |n: &str| rows.iter().find(|r| r.name == n).unwrap();
        assert_eq!(by_name("claude-code").support_tier, SupportTier::Supported);
        assert!(by_name("claude-code").missing_capabilities.is_empty());
        assert_eq!(by_name("codex").support_tier, SupportTier::Supported);
        assert_eq!(by_name("antigravity").support_tier, SupportTier::Supported);
        assert!(by_name("antigravity").missing_capabilities.is_empty());
        assert_eq!(by_name("opencode").support_tier, SupportTier::Partial);
        assert_eq!(
            by_name("opencode").missing_capabilities,
            vec![Capability::ModelReport, Capability::ManagedLaunch]
        );
        for mcp_only in ["gemini-cli", "cursor", "windsurf", "docker-agent"] {
            assert!(
                by_name(mcp_only)
                    .missing_capabilities
                    .contains(&Capability::ResumeOwnRecord),
                "{mcp_only} should list resume own record as missing"
            );
        }
        assert_eq!(by_name("aider").support_tier, SupportTier::InventoryOnly);
    }
}
