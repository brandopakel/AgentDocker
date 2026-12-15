//! A Claude Code session the person resumes from their own terminal, whose
//! MCP server starts before its SessionStart hook registers, comes back under
//! its ended record: the server waits for the hook, which resumes the record
//! from outside every agent's session, and joins it. Every process belongs to
//! the fixture — a staged `claude --resume` (a script under a path naming
//! Claude Code), the real `agentdocker mcp` and `agentdocker hook`, and a
//! private daemon with the agent check on; no installed daemon, provider
//! account or user config is used.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct RunningDaemon {
    child: Child,
    socket: PathBuf,
}

impl RunningDaemon {
    fn start(home: &Path, socket: &Path) -> Self {
        let log =
            agentdocker_host::dirs::private_file(&home.with_extension("daemon.log"), true, true)
                .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_agentdocker"))
            .args(["daemon", "run"])
            .arg("--home")
            .arg(home)
            .arg("--socket")
            .arg(socket)
            // The harness acts as the person from wherever it runs, an
            // agent's session included. The agent check stays on: it is
            // what refuses a hook that registers second.
            .env("AGENTDOCKER_PERSON_CHECK", "off")
            .env_remove("AGENTDOCKER_AGENT_CHECK")
            .env("AGENTDOCKER_HOME", home)
            .env("AGENTDOCKER_SOCKET", socket)
            .env("AGENTDOCKER_NO_AUTOSTART", "1")
            .env_remove("AGENTDOCKER_TOKEN_FILE")
            .env_remove("AGENTDOCKER_AGENT_ID")
            .env("RUST_LOG", "warn")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap();
        let mut running = Self {
            child,
            socket: socket.to_path_buf(),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(
                running.child.try_wait().unwrap().is_none(),
                "daemon exited at startup"
            );
            if rpc(socket, json!({"op": "ping"})).is_ok_and(|response| response["type"] == "pong") {
                return running;
            }
            assert!(Instant::now() < deadline, "daemon did not become ready");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = rpc(&self.socket, json!({"op": "shutdown"}));
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The staged session, ended with whatever it started.
struct Staged(Child);

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn rpc(socket: &Path, request: Value) -> std::io::Result<Value> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    writeln!(stream, "{request}")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    serde_json::from_str(&line).map_err(std::io::Error::other)
}

/// `request`'s answer, sent from outside every session — from a process whose
/// parent exits before it speaks, as a terminal the person opened is — since
/// the suite may itself run inside an agent's session.
fn from_outside(socket: &Path, request: &Value) -> Value {
    let script = "import os,socket,sys,time\nparent=os.getppid()\nprint('ready',flush=True)\nwhile os.getppid()==parent:\n    time.sleep(0.01)\ns=socket.socket(socket.AF_UNIX)\ns.connect(sys.argv[1])\ns.sendall(sys.argv[2].encode()+b'\\n')\nprint(s.makefile().readline(),end='',flush=True)\n";
    let mut parent = Command::new("sh")
        .arg("-c")
        .arg("python3 -c \"$0\" \"$1\" \"$2\" & read line; exit 0")
        .arg(script)
        .arg(socket)
        .arg(request.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(parent.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "ready");
    writeln!(parent.stdin.take().unwrap(), "exit").unwrap();
    parent.wait().unwrap();
    line.clear();
    out.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn a_resumed_session_whose_mcp_server_starts_first_resumes_its_record() {
    if !Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("node is not installed here; skipping the staged resumption");
        return;
    }
    // Short enough for a Unix socket path.
    let tmp = tempfile::Builder::new()
        .prefix("ad-resume-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = tmp.path().join("home");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = std::fs::canonicalize(&work).unwrap();
    let socket = tmp.path().join("d.sock");
    let daemon = RunningDaemon::start(&home, &socket);

    // The session that ended: its record holds a message, its process has
    // exited.
    let mut earlier = Command::new("sleep").arg("30").spawn().unwrap();
    let registered = rpc(
        &socket,
        json!({"op": "register", "pid": earlier.id(), "spec": {
            "name": "claude-c", "runtime": "claude-code", "workdir": work,
            "labels": {"session_id": "session-c"}}}),
    )
    .unwrap();
    assert_eq!(registered["type"], "agent", "{registered}");
    let c = registered["agent"]["id"].as_str().unwrap().to_owned();
    let sent = rpc(
        &socket,
        json!({"op": "send", "from": "user", "to": c, "kind": "chat",
               "payload": "for C"}),
    )
    .unwrap();
    assert_eq!(sent["type"], "sent", "{sent}");
    // Ended by word before its process goes: the daemon looks for dead
    // processes every second, and a record it found first would already
    // have finished when the word arrived, refusing it.
    let gone = from_outside(&socket, &json!({"op": "deregister", "agent": c}));
    assert_eq!(gone["type"], "agent", "{gone}");
    let _ = earlier.kill();
    let _ = earlier.wait();

    // `claude --resume session-c`, staged: it starts its MCP server at
    // once and its SessionStart hook a moment later, as Claude Code does
    // when the server wins the race.
    let cli = work.join("node_modules/@anthropic-ai/claude-code/cli.js");
    std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
    std::fs::write(
        &cli,
        "const {spawn}=require('child_process');\n\
         const [exe,work,said]=process.argv.slice(4);\n\
         spawn(exe,['mcp','--runtime','claude-code'],{cwd:work,stdio:['pipe','ignore','inherit']});\n\
         setTimeout(()=>{\n\
           const hook=spawn(exe,['hook','claude-code'],{cwd:work,stdio:['pipe',require('fs').openSync(said,'w'),'ignore']});\n\
           hook.stdin.end(JSON.stringify({session_id:'session-c',hook_event_name:'SessionStart',source:'resume',cwd:work}));\n\
         },1500);\n\
         setInterval(()=>{},1000);\n",
    )
    .unwrap();
    let stderr = tmp.path().join("mcp.err");
    let said = tmp.path().join("hook.out");
    let staged = Staged(
        Command::new("node")
            .arg(&cli)
            .args(["--resume", "session-c"])
            .arg(env!("CARGO_BIN_EXE_agentdocker"))
            .arg(&work)
            .arg(&said)
            .current_dir(&work)
            .env("AGENTDOCKER_HOME", &home)
            .env("AGENTDOCKER_SOCKET", &socket)
            .env("AGENTDOCKER_NO_AUTOSTART", "1")
            .env_remove("AGENTDOCKER_AGENT_ID")
            .env_remove("AGENTDOCKER_CLAUDE_CHANNEL_INPUT")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );
    let session = staged.0.id();

    // C is live again under its own id, on the staged session's process,
    // and its MCP server speaks as C.
    let deadline = Instant::now() + Duration::from_secs(30);
    let serving = loop {
        let log = std::fs::read_to_string(&stderr).unwrap_or_default();
        if let Some(line) = log.lines().find(|line| line.contains("serving as")) {
            break line.to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "the MCP server never registered:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let current = rpc(&socket, json!({"op": "inspect", "agent": c})).unwrap();
    assert_eq!(current["type"], "agent", "{current}");
    assert_eq!(current["agent"]["id"], c.as_str(), "{current}");
    assert_eq!(current["agent"]["pid"], session, "C resumed: {current}");
    assert!(
        serving.contains(&format!("serving as claude-c ({c})")),
        "the server speaks as C: {serving}"
    );
    let listed = rpc(&socket, json!({"op": "list"})).unwrap();
    let on_session: Vec<&Value> = listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|agent| agent["pid"] == session)
        .collect();
    assert_eq!(on_session.len(), 1, "one record for the session: {listed}");
    // What was queued for C reaches the session that resumed it.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let hook = std::fs::read_to_string(&said).unwrap_or_default();
        if hook.contains("for C") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "C's message never reached its session: {hook}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(staged);
    drop(daemon);
}

fn has_node() -> bool {
    Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn wait_for_serving(stderr: &Path, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let log = std::fs::read_to_string(stderr).unwrap_or_default();
        if let Some(line) = log.lines().find(|line| line.contains("serving as")) {
            return line.to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "the MCP server never registered within {timeout:?}:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_file_contains(path: &Path, needle: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let content = std::fs::read_to_string(path).unwrap_or_default();
        if content.contains(needle) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{} never contained {needle:?} within {timeout:?}:\n{content}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn antigravity_resumed_with_both_conversation_flag_forms_resumes_its_record() {
    use std::os::unix::process::CommandExt;
    if !has_node() {
        eprintln!("node is not installed here; skipping staged Antigravity resumption");
        return;
    }
    for flag_form in [
        vec!["--conversation=conv-agy"],
        vec!["--conversation", "conv-agy"],
    ] {
        let tmp = tempfile::Builder::new()
            .prefix("ad-agy-res-")
            .tempdir_in("/tmp")
            .unwrap();
        let home = tmp.path().join("home");
        let user_home = tmp.path().join("userhome");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&user_home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let work = std::fs::canonicalize(&work).unwrap();
        let hooks_file = user_home.join(".gemini/config/hooks.json");
        std::fs::create_dir_all(hooks_file.parent().unwrap()).unwrap();
        std::fs::write(
            &hooks_file,
            json!({
                "agentdocker": {
                    "SessionStart": [{
                        "type": "command",
                        "command": "agentdocker hook antigravity"
                    }]
                }
            })
            .to_string(),
        )
        .unwrap();

        let socket = tmp.path().join("d.sock");
        let daemon = RunningDaemon::start(&home, &socket);

        let mut earlier = Command::new("sleep").arg("30").spawn().unwrap();
        let registered = rpc(
            &socket,
            json!({"op": "register", "pid": earlier.id(), "spec": {
                "name": "agy-c", "runtime": "antigravity", "workdir": work,
                "labels": {"session_id": "conv-agy"}}}),
        )
        .unwrap();
        assert_eq!(registered["type"], "agent", "{registered}");
        let c = registered["agent"]["id"].as_str().unwrap().to_owned();
        assert_eq!(
            rpc(
                &socket,
                json!({
                    "op": "role_save", "from": "user", "project": work,
                    "role": "implementer", "name": "Implementer", "tools": []
                })
            )
            .unwrap()["type"],
            "role_def"
        );
        assert_eq!(
            rpc(
                &socket,
                json!({
                    "op": "role_assign", "from": "user", "agent": c,
                    "add": ["implementer"], "remove": []
                })
            )
            .unwrap()["type"],
            "agent"
        );
        let created = rpc(
            &socket,
            json!({
                "op": "task_create", "from": "user", "project": work,
                "title": "keep card", "acceptance": "stays assigned"
            }),
        )
        .unwrap();
        assert_eq!(created["type"], "task", "{created}");
        let task_id = created["task"]["id"].as_str().unwrap().to_owned();
        let pulled = from_outside(
            &socket,
            &json!({"op": "task_pull", "agent": c, "task": task_id}),
        );
        assert_eq!(pulled["type"], "task_detail", "{pulled}");
        assert_eq!(
            rpc(
                &socket,
                json!({"op": "send", "from": "user", "to": c, "kind": "chat", "payload": "for agy"})
            )
            .unwrap()["type"],
            "sent"
        );
        let gone = from_outside(&socket, &json!({"op": "deregister", "agent": c}));
        assert_eq!(gone["type"], "agent", "{gone}");
        let _ = earlier.kill();
        let _ = earlier.wait();

        let driver = tmp.path().join("driver.js");
        std::fs::write(
            &driver,
            "const {spawn}=require('child_process');\n\
             const fs=require('fs');\n\
             const [exe,work,said,rpcOut]=[process.env.AD_EXE,process.env.AD_WORK,process.env.AD_SAID,process.env.AD_RPC_OUT];\n\
             const mcp=spawn(exe,['mcp','--runtime','antigravity'],{cwd:work,stdio:['pipe',fs.openSync(rpcOut,'w'),'inherit']});\n\
             mcp.stdin.write(JSON.stringify({jsonrpc:'2.0',id:1,method:'initialize',params:{}})+'\\n');\n\
             mcp.stdin.write(JSON.stringify({jsonrpc:'2.0',id:2,method:'ping'})+'\\n');\n\
             setTimeout(()=>{\n\
               const hook=spawn(exe,['hook','antigravity'],{cwd:work,stdio:['pipe',fs.openSync(said,'w'),'ignore']});\n\
               hook.stdin.end(JSON.stringify({hookEventName:'SessionStart',conversationId:'conv-agy',cwd:work}));\n\
             },1200);\n\
             setInterval(()=>{},1000);\n",
        )
        .unwrap();
        let stderr = tmp.path().join("mcp.err");
        let said = tmp.path().join("hook.out");
        let rpc_out = tmp.path().join("mcp.out");
        let mut cmd = Command::new("node");
        cmd.arg0("agy")
            .arg(&driver)
            .args(&flag_form)
            .current_dir(&work)
            .env("HOME", &user_home)
            .env("AGENTDOCKER_HOME", &home)
            .env("AGENTDOCKER_SOCKET", &socket)
            .env("AGENTDOCKER_NO_AUTOSTART", "1")
            .env("AD_EXE", env!("CARGO_BIN_EXE_agentdocker"))
            .env("AD_WORK", &work)
            .env("AD_SAID", &said)
            .env("AD_RPC_OUT", &rpc_out)
            .env_remove("AGENTDOCKER_AGENT_ID")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&stderr).unwrap());
        let staged = Staged(cmd.spawn().unwrap());
        let session = staged.0.id();

        // Handshake responds immediately while MCP stays unbound waiting for SessionStart.
        wait_for_file_contains(&rpc_out, "\"id\":2", Duration::from_secs(2));
        let serving = wait_for_serving(&stderr, Duration::from_secs(20));
        assert!(
            serving.contains(&format!("serving as agy-c ({c})")),
            "{flag_form:?}: {serving}"
        );
        let current = rpc(&socket, json!({"op": "inspect", "agent": c})).unwrap();
        assert_eq!(current["agent"]["pid"], session, "{flag_form:?}: {current}");
        assert_eq!(
            current["agent"]["spec"]["labels"]["role"], "implementer",
            "{flag_form:?}: {current}"
        );
        let task = rpc(&socket, json!({"op": "task_get", "task": task_id})).unwrap();
        assert_eq!(
            task["task"]["assignee"],
            c.as_str(),
            "{flag_form:?}: {task}"
        );
        let listed = rpc(&socket, json!({"op": "list"})).unwrap();
        let on_session = listed["agents"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["pid"] == session)
            .count();
        assert_eq!(on_session, 1, "{flag_form:?}: {listed}");
        wait_for_file_contains(&said, "for agy", Duration::from_secs(10));
        drop(staged);
        drop(daemon);
    }
}

#[test]
fn fresh_antigravity_registers_immediately_without_waiting() {
    use std::os::unix::process::CommandExt;
    if !has_node() {
        eprintln!("node is not installed here; skipping fresh Antigravity test");
        return;
    }
    let tmp = tempfile::Builder::new()
        .prefix("ad-agy-fresh-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = tmp.path().join("home");
    let user_home = tmp.path().join("userhome");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&user_home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let work = std::fs::canonicalize(&work).unwrap();
    let socket = tmp.path().join("d.sock");
    let daemon = RunningDaemon::start(&home, &socket);

    let driver = tmp.path().join("driver.js");
    std::fs::write(
        &driver,
        "const {spawn}=require('child_process');\n\
         spawn(process.env.AD_EXE,['mcp','--runtime','antigravity'],{cwd:process.env.AD_WORK,stdio:['pipe','ignore','inherit']});\n\
         setInterval(()=>{},1000);\n",
    )
    .unwrap();
    let stderr = tmp.path().join("mcp.err");
    let started = Instant::now();
    let mut cmd = Command::new("node");
    cmd.arg0("agy")
        .arg(&driver)
        .current_dir(&work)
        .env("HOME", &user_home)
        .env("AGENTDOCKER_HOME", &home)
        .env("AGENTDOCKER_SOCKET", &socket)
        .env("AGENTDOCKER_NO_AUTOSTART", "1")
        .env("AD_EXE", env!("CARGO_BIN_EXE_agentdocker"))
        .env("AD_WORK", &work)
        .env_remove("AGENTDOCKER_AGENT_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&stderr).unwrap());
    let staged = Staged(cmd.spawn().unwrap());
    let serving = wait_for_serving(&stderr, Duration::from_secs(3));
    assert!(serving.contains("serving as "), "{serving}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "fresh session waited {:?}",
        started.elapsed()
    );
    drop(staged);
    drop(daemon);
}

#[test]
fn slow_resumed_session_past_ten_seconds_stays_unbound_and_folds_cleanly() {
    if !has_node() {
        eprintln!("node is not installed here; skipping slow resumption test");
        return;
    }
    let tmp = tempfile::Builder::new()
        .prefix("ad-slow-res-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = tmp.path().join("home");
    let user_home = tmp.path().join("userhome");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&user_home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let work = std::fs::canonicalize(&work).unwrap();
    let settings = user_home.join(".claude/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(
        &settings,
        json!({
            "hooks": {
                "SessionStart": [{
                    "hooks": [{
                        "type": "command",
                        "command": "agentdocker hook claude-code"
                    }]
                }]
            }
        })
        .to_string(),
    )
    .unwrap();
    let socket = tmp.path().join("d.sock");
    let daemon = RunningDaemon::start(&home, &socket);

    let mut earlier = Command::new("sleep").arg("30").spawn().unwrap();
    let registered = rpc(
        &socket,
        json!({"op": "register", "pid": earlier.id(), "spec": {
            "name": "claude-slow", "runtime": "claude-code", "workdir": work,
            "labels": {"session_id": "session-slow"}}}),
    )
    .unwrap();
    let c = registered["agent"]["id"].as_str().unwrap().to_owned();
    let gone = from_outside(&socket, &json!({"op": "deregister", "agent": c}));
    assert_eq!(gone["type"], "agent", "{gone}");
    let _ = earlier.kill();
    let _ = earlier.wait();

    let cli = work.join("node_modules/@anthropic-ai/claude-code/cli.js");
    std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
    std::fs::write(
        &cli,
        "const {spawn}=require('child_process');\n\
         const fs=require('fs');\n\
         const [exe,work,said,rpcOut]=process.argv.slice(4);\n\
         const mcp=spawn(exe,['mcp','--runtime','claude-code'],{cwd:work,stdio:['pipe',fs.openSync(rpcOut,'w'),'inherit']});\n\
         mcp.stdin.write(JSON.stringify({jsonrpc:'2.0',id:1,method:'initialize',params:{}})+'\\n');\n\
         mcp.stdin.write(JSON.stringify({jsonrpc:'2.0',id:2,method:'ping'})+'\\n');\n\
         mcp.stdin.write(JSON.stringify({jsonrpc:'2.0',id:3,method:'tools/list'})+'\\n');\n\
         setTimeout(()=>{\n\
           const hook=spawn(exe,['hook','claude-code'],{cwd:work,stdio:['pipe',fs.openSync(said,'w'),'ignore']});\n\
           hook.stdin.end(JSON.stringify({session_id:'session-slow',hook_event_name:'SessionStart',source:'resume',cwd:work}));\n\
         },11200);\n\
         setInterval(()=>{},1000);\n",
    )
    .unwrap();
    let stderr = tmp.path().join("mcp.err");
    let said = tmp.path().join("hook.out");
    let rpc_out = tmp.path().join("mcp.out");
    let staged = Staged(
        Command::new("node")
            .arg(&cli)
            .args(["--resume", "session-slow"])
            .arg(env!("CARGO_BIN_EXE_agentdocker"))
            .arg(&work)
            .arg(&said)
            .arg(&rpc_out)
            .current_dir(&work)
            .env("HOME", &user_home)
            .env("AGENTDOCKER_HOME", &home)
            .env("AGENTDOCKER_SOCKET", &socket)
            .env("AGENTDOCKER_NO_AUTOSTART", "1")
            .env_remove("AGENTDOCKER_AGENT_ID")
            .env_remove("AGENTDOCKER_CLAUDE_CHANNEL_INPUT")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );
    let session = staged.0.id();

    wait_for_file_contains(&rpc_out, "\"id\":3", Duration::from_secs(3));
    std::thread::sleep(Duration::from_millis(10_400));
    let listed = rpc(&socket, json!({"op": "list"})).unwrap();
    let on_session = listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["pid"] == session)
        .count();
    assert_eq!(
        on_session, 0,
        "must remain unbound past 10s with hooks installed: {listed}"
    );
    let serving = wait_for_serving(&stderr, Duration::from_secs(10));
    assert!(
        serving.contains(&format!("serving as claude-slow ({c})")),
        "{serving}"
    );
    let current = rpc(&socket, json!({"op": "inspect", "agent": c})).unwrap();
    assert_eq!(current["agent"]["pid"], session, "{current}");
    let listed = rpc(&socket, json!({"op": "list"})).unwrap();
    let on_session = listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["pid"] == session)
        .count();
    assert_eq!(on_session, 1, "{listed}");
    drop(staged);
    drop(daemon);
}
