//! Own a dedicated server and native TUI for zero-prompt input binding.
mod lifetime;
#[cfg(windows)]
mod log_reader;

use super::{birth::Witness, bootstrap, ledger::Binding, remote};
use crate::{client::Client, codex_input::transport::birth::BirthObserver, console::Console};
use agentdocker_core::{AgentSpec, ProcessIdentity, ProviderGeneration, Request, Response};
use agentdocker_host::{dirs, procinfo, provider_input};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    time::{Instant, timeout},
};

#[cfg(not(windows))]
use tokio::io::AsyncReadExt;

#[derive(clap::Args)]
pub struct Args {
    /// Actual native Codex executable, not an npm or shell wrapper.
    #[arg(help = "Path to the native Codex executable", long_help)]
    #[arg(long, value_name = "PATH")]
    program: PathBuf,
    /// Provider profile; defaults to CODEX_HOME or ~/.codex. Not rewritten by the launcher.
    #[arg(help = "Path to the provider profile", long_help)]
    #[arg(long)]
    profile: Option<PathBuf>,
    /// Checkout for both children; defaults to the current directory and is canonicalized.
    #[arg(help = "Checkout for both processes", long_help)]
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Agent name to register; defaults to codex-<terminal pid>.
    #[arg(help = "Agent name to register", long_help)]
    #[arg(long, allow_hyphen_values = true)]
    name: Option<String>,
    #[arg(long, hide = true)]
    guided: bool,
    /// Reopen this exact persisted root conversation UUID without a new prompt.
    #[arg(help = "UUID of the root conversation to reopen", long_help)]
    #[arg(long)]
    resume: Option<uuid::Uuid>,
    /// Optional role assigned right after Register from the person's launcher
    /// (`OwnedLauncher`, AD-168 — no bearer token).
    #[arg(long, hide = true)]
    role: Option<String>,
    /// Optional existing role holders replaced atomically when `--role` is applied.
    #[arg(long, hide = true)]
    replace_role: Vec<String>,
    /// Provider configuration flags; --resume preserves saved permissions. No initial prompt.
    #[arg(help = "Provider configuration flags", long_help)]
    #[arg(last = true, allow_hyphen_values = true)]
    arguments: Vec<String>,
    /// The program was resolved by the front end (`agentdocker codex`):
    /// its lifetime owner is started on exactly that program, never by
    /// resolving `PATH` again.
    #[arg(skip)]
    resolved: bool,
}

impl Args {
    /// A launch of `program` in the current directory under the person's
    /// own profile: what `agentdocker codex` starts.
    pub fn new(program: PathBuf, name: Option<String>, arguments: Vec<String>) -> Self {
        Self {
            program,
            profile: None,
            cwd: None,
            name,
            guided: false,
            resume: None,
            role: None,
            replace_role: Vec::new(),
            arguments,
            resolved: true,
        }
    }

    pub fn with_resume(mut self, resume: Option<uuid::Uuid>) -> Self {
        self.resume = resume;
        self
    }

    pub fn with_cwd(mut self, cwd: Option<PathBuf>) -> Self {
        self.cwd = cwd;
        self
    }

    pub fn with_profile(mut self, profile: Option<PathBuf>) -> Self {
        self.profile = profile;
        self
    }

    pub fn with_start_name(mut self, name: agentdocker_core::agent::LaunchName) -> Self {
        self.name = (!name.generated).then_some(name.base);
        self.guided = true;
        self
    }

    pub fn with_role(mut self, role: Option<agentdocker_core::LaunchRole>) -> Self {
        if let Some(lr) = role {
            self.role = Some(lr.role);
            self.replace_role = lr.replace.into_iter().map(|id| id.to_string()).collect();
        }
        self
    }

    /// The lifetime owner's command line for this launch: `codex-native`
    /// on the program already found, with the launch's own options.
    fn owner_arguments(&self) -> Vec<std::ffi::OsString> {
        let mut argv: Vec<std::ffi::OsString> = vec![
            "codex-native".into(),
            "--program".into(),
            self.program.clone().into(),
        ];
        if let Some(profile) = &self.profile {
            argv.extend(["--profile".into(), profile.clone().into()]);
        }
        if let Some(cwd) = &self.cwd {
            argv.extend(["--cwd".into(), cwd.clone().into()]);
        }
        if self.guided {
            argv.push("--guided".into());
        }
        if let Some(name) = &self.name {
            argv.extend(["--name".into(), name.into()]);
        }
        if let Some(resume) = &self.resume {
            argv.extend(["--resume".into(), resume.to_string().into()]);
        }
        if let Some(role) = &self.role {
            argv.extend(["--role".into(), role.into()]);
        }
        for replace in &self.replace_role {
            argv.extend(["--replace-role".into(), replace.into()]);
        }
        if !self.arguments.is_empty() {
            argv.push("--".into());
            argv.extend(self.arguments.iter().map(Into::into));
        }
        argv
    }
}

/// Remote resume restores the destination thread's permissions. Codex rejects
/// direct permission overrides there; refuse them before creating an owner or
/// provider rather than silently dropping a caller's requested restrictions.
fn native_arguments(arguments: &[String], resume: bool) -> Result<Vec<String>> {
    let options = provider_input::codex_arguments(arguments)?;
    if resume {
        let mut values = options.iter();
        while let Some(flag) = values.next() {
            if flag == "--strict-config" {
                continue;
            }
            let value = values
                .next()
                .context("normalized provider option lacks a value")?;
            if !matches!(flag.as_str(), "-c" | "--config") {
                continue;
            }
            if let Some(root) = provider_input::codex_permission_override_root(value) {
                bail!(
                    "native Codex --resume restores saved permissions and cannot apply launch override {root}; omit this override to reuse saved permissions, or start a new conversation"
                );
            }
        }
    }
    Ok(options)
}

fn identity(child: &Child) -> Result<ProcessIdentity> {
    let pid = child.id().context("owned native process has exited")?;
    Ok(ProcessIdentity {
        pid,
        started_at: procinfo::start_time(pid).context("owned native process birth unavailable")?,
    })
}

fn command(program: &Path, cwd: &Path, profile: &Path, home: &Path, client: &Client) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(cwd)
        .env("CODEX_HOME", profile)
        .env("AGENTDOCKER_HOME", home)
        .env("AGENTDOCKER_SOCKET", client.socket_path())
        .env_remove("AGENTDOCKER_AGENT_ID")
        .env_remove(lifetime::ENV)
        .kill_on_drop(true);
    // A provider's later MCP/hook reconnect must not start a shared daemon
    // inside the Windows owner's job. Initial startup happens before admission;
    // later daemon recovery belongs to its service or an outside client.
    #[cfg(windows)]
    command.env("AGENTDOCKER_NO_AUTOSTART", "1");
    command
}

async fn retire(child: &mut Child) -> Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    let process = identity(child)?;
    if let Err(error) = procinfo::end(process.pid, process.started_at, false) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error.into());
        }
    }
    match timeout(Duration::from_secs(5), child.wait()).await {
        Ok(result) => {
            result?;
            Ok(())
        }
        Err(_) => {
            child.start_kill()?;
            timeout(Duration::from_secs(5), child.wait())
                .await
                .context("owned native process did not exit")??;
            bail!("owned native process required forced shutdown");
        }
    }
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! { _ = term.recv() => (), _ = tokio::signal::ctrl_c() => () }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// Drain stderr continuously while retaining at most 256 KiB of private evidence.
async fn log_output(mut input: tokio::process::ChildStderr, path: PathBuf) -> Result<()> {
    let mut file = dirs::create_private_file(&path)?;
    let mut buffer = [0; 8192];
    let mut retained = 0;
    loop {
        #[cfg(not(windows))]
        let n = input.read(&mut buffer).await?;
        #[cfg(windows)]
        let n = log_reader::read(&mut input, &mut buffer).await?;
        if n == 0 {
            break;
        }
        let take = n.min((256 * 1024_usize).saturating_sub(retained));
        file.write_all(&buffer[..take])?;
        retained += take;
    }
    file.sync_all()?;
    Ok(())
}

async fn bind(client: &Client, binding: &Binding, directory: &Path) -> Result<Child> {
    let descriptor = bootstrap::launch(binding)?;
    let mut receiver = Command::new(&descriptor.executable);
    receiver
        .args(&descriptor.args)
        .envs(&descriptor.env)
        .env_remove("AGENTDOCKER_AGENT_ID")
        .env_remove(lifetime::ENV)
        .env("AGENTDOCKER_HOME", dirs::home())
        .current_dir(&descriptor.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(dirs::create_private_file(
            &directory.join("receiver.log"),
        )?))
        .kill_on_drop(true);
    let mut child = receiver
        .spawn()
        .context("cannot start owned native receiver")?;
    let result = wait_binding(client, binding, Some(&mut child)).await;
    if let Err(error) = result {
        if let Err(cleanup) = retire(&mut child).await {
            return Err(error.context(format!("receiver cleanup also failed: {cleanup:#}")));
        }
        return Err(error);
    }
    Ok(child)
}

async fn wait_binding(
    client: &Client,
    binding: &Binding,
    mut child: Option<&mut Child>,
) -> Result<()> {
    let descriptor = bootstrap::launch(binding)?;
    timeout(Duration::from_secs(30), async {
        loop {
            if let Some(child) = child.as_mut() {
                ensure!(
                    child.try_wait()?.is_none(),
                    "native receiver exited before binding"
                );
            }
            ensure!(
                super::alive(binding),
                "native terminal exited before binding"
            );
            if let Response::Agent { agent } = crate::codex_input::call(
                client,
                Request::Inspect {
                    agent: binding.agent.clone(),
                },
            )
            .await?
                && let Some(input) = agent.input_binding
            {
                ensure!(
                    input.provider == binding.provider,
                    "native receiver bound another provider generation"
                );
                ensure!(
                    input.launch.as_ref() == Some(&descriptor),
                    "native receiver bound another launch descriptor"
                );
                if procinfo::start_time(input.controller.pid) == Some(input.controller.started_at)
                    && child
                        .as_ref()
                        .is_none_or(|child| child.id() == Some(input.controller.pid))
                {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("native receiver binding timed out")
    .and_then(|result| result)
}

async fn wait_terminal(
    terminal: &mut Child,
    server: &mut Child,
    receiver: &mut Option<Child>,
) -> Result<()> {
    loop {
        tokio::select! {
            status = terminal.wait() => {
                ensure!(status?.success(), "native Codex terminal exited unsuccessfully");
                return Ok(());
            },
            _ = server.wait() => bail!("dedicated Codex server exited before its terminal"),
            status = async {
                match receiver.as_mut() {
                    Some(child) => child.wait().await,
                    None => std::future::pending().await,
                }
            } => {
                status.context("cannot reap native receiver")?;
                // The daemon owns replacement. Reap our original child promptly:
                // Linux otherwise keeps its zombie PID/birth visible as alive,
                // which prevents the daemon from starting a replacement.
                *receiver = None;
            },
        }
    }
}

struct Startup<'a> {
    client: &'a Client,
    cwd: &'a Path,
    profile: &'a Path,
    program: &'a Path,
    directory: &'a Path,
    port: u16,
    token: &'a str,
    name: Option<String>,
    guided: bool,
    resume: Option<&'a str>,
    options: &'a [String],
    explicit_profile: bool,
}

fn resumed_root(thread: &Value, session: &str, cwd: &Path) -> bool {
    thread["id"].as_str() == Some(session)
        && thread["sessionId"].as_str() == Some(session)
        && thread["cwd"]
            .as_str()
            .and_then(|p| Path::new(p).canonicalize().ok())
            .as_deref()
            == Some(cwd)
        && thread["threadSource"].as_str() == Some("user")
        && thread.get("forkedFromId").is_some_and(Value::is_null)
        && thread.get("parentThreadId").is_some_and(Value::is_null)
        && thread["ephemeral"].as_bool() == Some(false)
        && thread["status"]["type"].as_str() == Some("idle")
}

impl Startup<'_> {
    fn terminal_command(&self) -> Command {
        // The terminal reads local configuration too, even with a remote server.
        // Preserve launch-only settings for both children; do not rewrite the profile.
        let mut terminal = command(
            self.program,
            self.cwd,
            self.profile,
            &dirs::home(),
            self.client,
        );
        terminal.args(self.options);
        if let Some(session) = self.resume {
            terminal.args(["resume", session]);
        }
        terminal
            .args([
                "--no-alt-screen",
                "--remote",
                &format!("ws://127.0.0.1:{}", self.port),
                "--remote-auth-token-env",
                "AGENTDOCKER_NATIVE_CAPABILITY",
            ])
            .env("AGENTDOCKER_NATIVE_CAPABILITY", self.token)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        terminal
    }

    async fn witness(
        &self,
        server: &mut Child,
        tui: &mut Option<Child>,
        console: &mut Console,
    ) -> Result<Binding> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut observer = loop {
            ensure!(
                server.try_wait()?.is_none(),
                "owned Codex server exited during startup"
            );
            match BirthObserver::connect(self.port, self.token).await {
                Ok(observer) => break observer,
                Err(error) if Instant::now() >= deadline => return Err(error),
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        };
        // Inherit the physical terminal. No synthetic input or terminal proxy.
        *tui = Some(
            self.terminal_command()
                .spawn()
                .context("cannot start native Codex terminal")?,
        );
        // The terminal is Codex's from here until it has been retired: a
        // line written under its screen lands in its composer. Whatever this
        // process has to say meanwhile goes to the launch's log.
        console
            .hand_over()
            .context("cannot keep launcher output off the Codex terminal")?;
        let terminal = tui.as_mut().context("native terminal unavailable")?;
        let thread = timeout(Duration::from_secs(45), async {
            loop {
                ensure!(
                    server.try_wait()?.is_none() && terminal.try_wait()?.is_none(),
                    "owned native startup process exited"
                );
                let observed = match self.resume {
                    Some(session) => observer.resumed(session).await?,
                    None => observer.observed().await?,
                };
                if let Some(thread) = observed {
                    return Ok::<Value, anyhow::Error>(thread);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("native terminal thread birth timed out")??;
        let session = thread["id"]
            .as_str()
            .context("native thread birth has no ID")?
            .to_owned();
        let provider = ProviderGeneration {
            process: identity(terminal)?,
            session: session.clone(),
            profile: self
                .profile
                .to_str()
                .context("provider profile is not UTF-8")?
                .into(),
        };
        let server = identity(server)?;
        let launcher = ProcessIdentity {
            pid: std::process::id(),
            started_at: procinfo::start_time(std::process::id())
                .context("native launcher birth unavailable")?,
        };
        let birth = if let Some(expected) = self.resume {
            ensure!(
                resumed_root(&thread, expected, self.cwd),
                "native terminal did not reopen the exact idle root conversation"
            );
            for process in [&provider.process, &server] {
                ensure!(
                    procinfo::inspect(process.pid).is_some_and(|p| p.ppid == launcher.pid),
                    "resumed native process is not owned by this launcher"
                );
            }
            // A resumed conversation must satisfy ordinary persisted history.
            // It can never receive the fresh thread's first-input allowance.
            None
        } else {
            let birth = Witness {
                launcher,
                created_at: thread["createdAt"]
                    .as_i64()
                    .context("native birth timestamp unavailable")?,
            };
            ensure!(
                birth.owns_children(&provider, &server)
                    && birth.matches_empty(
                        &thread,
                        &provider,
                        self.cwd,
                        chrono::Utc::now().timestamp()
                    ),
                "native birth lacks exact owned empty-thread proof"
            );
            Some(birth)
        };
        // What the launch's own options give Codex is what this run is
        // registered as configured with: none when they state none.
        let (model, _) = agentdocker_core::model_choice::given_choices("codex", self.options);
        let mut recorded_command = vec![self.program.to_string_lossy().into_owned()];
        recorded_command.extend(self.options.iter().cloned());
        let mut recorded_env = std::collections::BTreeMap::new();
        if self.explicit_profile {
            recorded_env.insert(
                "CODEX_HOME".to_owned(),
                self.profile.to_string_lossy().into_owned(),
            );
        }
        let mut spec = AgentSpec {
            name: self
                .name
                .clone()
                .unwrap_or_else(|| format!("codex-{}", provider.process.pid)),
            runtime: "codex".into(),
            provider: agentdocker_core::model_choice::given_provider("codex", self.options),
            model,
            command: recorded_command,
            workdir: Some(self.cwd.into()),
            env: recorded_env,
            labels: [("session_id".into(), session)].into(),
            ..Default::default()
        };
        if self.guided {
            agentdocker_core::agent::LaunchName::for_start("codex", None, self.name.as_deref())
                .apply(&mut spec);
        }
        let Response::Agent { agent } = crate::codex_input::call(
            self.client,
            Request::Register {
                spec,
                pid: Some(provider.process.pid),
                session: agentdocker_host::multiplexer::own(),
            },
        )
        .await?
        else {
            bail!("native terminal registration failed");
        };
        let mut binding = Binding {
            agent: agent.id.to_string(),
            provider,
            cwd: self.cwd.into(),
            executable: self.program.into(),
            socket: self.client.socket_path().into(),
            remote: None,
            control: false,
        };
        let record = remote::Record {
            version: if birth.is_some() { 2 } else { 1 },
            provider: binding.provider.clone(),
            server,
            executable: self.program.into(),
            cwd: self.cwd.into(),
            port: self.port,
            token_file: self.directory.join("capability"),
            token_sha256: format!("{:x}", Sha256::digest(self.token.as_bytes())),
            birth,
        };
        let path = self.directory.join("server.json");
        let mut file = dirs::create_private_file(&path)?;
        file.write_all(&serde_json::to_vec(&record)?)?;
        file.sync_all()?;
        binding.remote = Some(remote::describe(&path, &binding)?);
        observer.close().await?;
        Ok(binding)
    }
}

fn record_failure(error: &anyhow::Error, receiver_log: Option<&Path>) {
    if let Ok(mut log) = dirs::private_file(
        &dirs::home().join(agentdocker_core::paths::CODEX_RECONNECT_LOG_FILE),
        true,
        false,
    ) && log.set_len(0).is_ok()
    {
        let _ = writeln!(log, "{error:#}");
        if let Some(path) = receiver_log
            && let Ok(detail) = dirs::open_private_snapshot(path)
        {
            let _ = std::io::copy(&mut std::io::Read::take(detail, 64 * 1024), &mut log);
        }
    }
}

pub async fn run(client: Client, args: Args) -> Result<()> {
    let returning = args.resume.is_some();
    let options = native_arguments(&args.arguments, returning).inspect_err(|error| {
        if returning {
            record_failure(error, None);
        }
    })?;
    let Some(invitation) = std::env::var_os(lifetime::ENV) else {
        // Before the child takes over there is no launcher log. Record
        // listener, directory and spawn errors here, once.
        let mut handed_off = false;
        let result = lifetime::supervise(
            &client,
            args.resolved.then(|| args.owner_arguments()),
            returning,
            &mut handed_off,
        )
        .await;
        if returning
            && !handed_off
            && let Err(error) = &result
        {
            record_failure(error, None);
        }
        return result;
    };
    let owner = lifetime::connect(&invitation).await?;
    let receiver_log = owner.directory.join("receiver.log");
    let ready = owner.directory.join("ready");
    let result = run_owner(client, args, options, owner).await;
    if returning && let Err(error) = result {
        // A session that ran can still end unsuccessfully. Do not report
        // a startup failure or overwrite the last startup diagnostic.
        if ready.exists() {
            return Err(ReportedToLauncher.into());
        }
        // The parent owns the person's one error line. Keep the detail in
        // one private diagnostic file after the failed directory goes away.
        record_failure(&error, Some(&receiver_log));
        return Err(ReportedToLauncher.into());
    }
    result
}

#[derive(Debug)]
pub(crate) struct SessionEnded;

impl std::fmt::Display for SessionEnded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Codex reopened, then the session ended unexpectedly. Run agentdocker ps --all to check its status.")
    }
}

impl std::error::Error for SessionEnded {}

#[derive(Debug)]
pub(crate) struct ReportedToLauncher;

impl std::fmt::Display for ReportedToLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Codex reconnect failed")
    }
}

impl std::error::Error for ReportedToLauncher {}

async fn run_owner(
    client: Client,
    args: Args,
    options: Vec<String>,
    mut owner: lifetime::Connection,
) -> Result<()> {
    let program = args
        .program
        .canonicalize()
        .context("native Codex executable unavailable")?;
    ensure!(program.is_file(), "native Codex executable is not a file");
    let cwd = args
        .cwd
        .unwrap_or(std::env::current_dir()?)
        .canonicalize()?;
    let explicit_profile = args.profile.is_some() || std::env::var_os("CODEX_HOME").is_some();
    let profile = args
        .profile
        .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
        .or_else(|| std::env::home_dir().map(|home| home.join(".codex")))
        .context("Codex profile unavailable")?
        .canonicalize()?;
    crate::codex_input::call(&client, Request::Ping).await?;
    // Any daemon autostart must precede Windows job admission: the shared
    // daemon belongs to the desktop session, not this native provider owner.
    #[cfg(windows)]
    lifetime::contain_owner_until_process_exit()
        .context("cannot contain native lifetime owner processes")?;
    let home = dirs::home();
    let directory = owner.directory.clone();
    // Opened before anything starts, so a launch that could not keep its
    // own output off Codex's screen never starts Codex.
    let mut console = Console::open(&directory.join("launcher.log"))
        .context("cannot open the native launch log")?;
    let token = uuid::Uuid::new_v4().simple().to_string();
    // Own cleanup before the first fallible write/spawn. A startup failure must
    // not leave the capability behind before the normal shutdown path exists.
    let capability_path = tempfile::TempPath::try_from_path(directory.join("capability"))?;
    #[cfg(unix)]
    let mut capability = dirs::create_private_file(&capability_path)?;
    // Console closure can terminate both cleanup processes before Rust Drop.
    // Retain a non-inheritable kernel deletion handle until this owner exits.
    #[cfg(windows)]
    let mut capability = dirs::create_private_delete_on_close_file(&capability_path)?;
    capability.write_all(token.as_bytes())?;
    capability.sync_all()?;
    #[cfg(unix)]
    drop(capability);
    let port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port();
    let mut server = command(&program, &cwd, &profile, &home, &client)
        .arg("app-server")
        .args(&options)
        .args([
            "--listen",
            &format!("ws://127.0.0.1:{port}"),
            "--ws-auth",
            "capability-token",
            "--ws-token-file",
        ])
        .arg(directory.join("capability"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot start dedicated Codex server")?;
    let mut log = tokio::spawn(log_output(
        server
            .stderr
            .take()
            .context("native server log unavailable")?,
        directory.join("server.log"),
    ));
    let mut tui = None;
    let mut receiver = None;
    let resume = args.resume.map(|id| id.hyphenated().to_string());
    let startup = Startup {
        client: &client,
        cwd: &cwd,
        profile: &profile,
        program: &program,
        directory: &directory,
        port,
        token: &token,
        name: args.name,
        guided: args.guided,
        resume: resume.as_deref(),
        options: &options,
        explicit_profile,
    };
    let result = tokio::select! {
        _ = stop_signal() => Ok(()),
        result = lifetime::disconnected(&mut owner.stream) => result,
        result = async {
            let mut binding = startup.witness(&mut server, &mut tui, &mut console).await?;
            let prior = if resume.is_some() {
                super::preflight(&binding).await?;
                super::resume::predecessor(&client, &binding).await?
            } else {
                None
            };
            if let Some(prior) = prior {
                binding = super::resume::handoff(&client, binding, &prior).await?;
                // Handoff publishes the canonical descriptor. Only the daemon
                // starts its receiver, preserving the old queue and ledger.
                wait_binding(&client, &binding, None).await?;
            } else {
                receiver = Some(bind(&client,&binding,&directory).await?);
            }
            if resume.is_some() {
                dirs::create_private_file(&directory.join("ready"))?;
            }
            if let Some(role) = args.role.as_ref() {
                let replace: Vec<agentdocker_core::AgentId> = args
                    .replace_role
                    .iter()
                    .map(|id| agentdocker_core::AgentId::from(id.clone()))
                    .collect();
                let assign = Request::RoleAssign {
                    from: agentdocker_core::HUMAN.into(),
                    agent: binding.agent.clone(),
                    add: vec![role.clone()],
                    remove: Vec::new(),
                    replace,
                };
                match crate::codex_input::call(&client, assign).await {
                    Ok(_) => console.say(format_args!(
                        "assigned launch role {role} to {}",
                        binding.agent
                    )),
                    Err(err) => {
                        let detail = format!("{err:#}");
                        console.say(format_args!(
                            "could not assign launch role {role} to {}: {detail}",
                            binding.agent
                        ));
                        // Codex owns the terminal screen, so surface the failure
                        // to the person's inbox instead of leaving it only in
                        // launcher.log.
                        let notice = Request::Send {
                            from: binding.agent.clone(),
                            to: agentdocker_core::HUMAN.into(),
                            kind: "notice".into(),
                            payload: serde_json::json!({
                                "text": format!(
                                    "Codex session {} started, but launch role `{role}` could not be applied: {detail}",
                                    binding.agent
                                ),
                                "agent": binding.agent,
                                "role": role,
                                "detail": detail,
                            }),
                            reply_to: None,
                            links: Vec::new(),
                            idempotency_key: None,
                        };
                        if let Err(first_err) =
                            crate::codex_input::call(&client, notice.clone()).await
                        {
                            // A fresh state home may have no `user` record yet;
                            // register the person's record once and retry, and
                            // always log any remaining failure to launcher.log.
                            let ensured = crate::codex_input::call(
                                &client,
                                Request::Me {
                                    workdir: Some(cwd.clone()),
                                },
                            )
                            .await;
                            match ensured {
                                Ok(_) => {
                                    if let Err(retry_err) =
                                        crate::codex_input::call(&client, notice).await
                                    {
                                        console.say(format_args!(
                                            "could not deliver launch-role failure notice to user: {retry_err:#}"
                                        ));
                                    }
                                }
                                Err(me_err) => {
                                    console.say(format_args!(
                                        "could not deliver launch-role failure notice to user (send: {first_err:#}; me: {me_err:#})"
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            // Codex has the screen: readiness is the INPUT column's, the
            // app's and this log's to show, never a line under Codex's.
            console.say(format_args!("native input ready: {}", binding.agent));
            let terminal = tui.as_mut().context("native terminal unavailable")?;
            wait_terminal(terminal, &mut server, &mut receiver).await
        } => result,
    };
    let mut cleanup = Ok(());
    // Retire the TUI first so daemon recovery cannot restart its receiver.
    if let Some(child) = tui.as_mut() {
        cleanup = cleanup.and(retire(child).await);
    }
    // Codex has ended: the terminal is this launch's again, for the errors
    // that follow.
    cleanup = cleanup.and(
        console
            .take_back()
            .context("cannot give the launcher its terminal back"),
    );
    if let Some(child) = receiver.as_mut() {
        cleanup = cleanup.and(retire(child).await);
    }
    cleanup = cleanup.and(retire(&mut server).await);
    let logged = match timeout(Duration::from_secs(5), &mut log).await {
        Ok(joined) => joined
            .context("native server log task failed")
            .and_then(|r| r),
        Err(error) => {
            // A descendant may retain the server's stderr after its direct
            // parent exits. Drop the reader before the owner's runtime exits;
            // its Windows job then retires those remaining descendants.
            log.abort();
            let _ = log.await;
            Err(error).context("native server log did not close")
        }
    };
    cleanup = cleanup.and(logged);
    // Retain bounded private diagnostics/record; revoke the dead server capability.
    #[cfg(windows)]
    drop(capability);
    cleanup = cleanup.and(
        capability_path
            .close()
            .or_else(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(error)
                }
            })
            .map_err(Into::into),
    );
    result.and(cleanup)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `agentdocker codex` found is what its lifetime owner runs: the
    /// owner's command line names the program itself, so `PATH` is never
    /// read a second time and cannot have changed in between.
    #[test]
    fn a_resolved_launch_hands_its_owner_the_program_itself() {
        let args = Args::new(
            "/opt/codex/bin/codex".into(),
            Some("reviewer".into()),
            vec!["--model".into(), "gpt-6-astra".into()],
        );
        let owner: Vec<String> = args
            .owner_arguments()
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert_eq!(
            owner,
            [
                "codex-native",
                "--program",
                "/opt/codex/bin/codex",
                "--name",
                "reviewer",
                "--",
                "--model",
                "gpt-6-astra"
            ]
        );
        assert!(args.resolved);
    }

    #[tokio::test]
    async fn native_remote_resume_rejects_permissions_before_supervision() {
        let temporary = tempfile::tempdir().unwrap();
        for key in [
            "approval_policy",
            "approvals_reviewer",
            "default_permissions",
            "sandbox_mode",
            "\"sandbox_mode\"",
            "'approval_policy'",
            "\"permissions\".fixture",
            "sandbox_workspace_write.writable_roots",
            "permissions.fixture",
            "network.enabled",
        ] {
            for argument in [format!("-c={key}=false"), format!("--config= {key} =false")] {
                let arguments = vec!["--strict-config".into(), argument];
                assert_eq!(
                    native_arguments(&arguments, false).unwrap(),
                    provider_input::codex_arguments(&arguments).unwrap()
                );
                let error = run(
                    Client::new(Some(temporary.path().join("absent.socket"))),
                    Args {
                        program: temporary.path().join("missing-provider"),
                        profile: None,
                        cwd: None,
                        name: None,
                        guided: false,
                        resume: Some(
                            uuid::Uuid::parse_str("12345678-1234-1234-1234-123456789abc").unwrap(),
                        ),
                        role: None,
                        replace_role: Vec::new(),
                        arguments,
                        resolved: false,
                    },
                )
                .await
                .unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("--resume restores saved permissions"),
                    "{error:#}"
                );
                assert_eq!(std::fs::read_dir(temporary.path()).unwrap().count(), 0);
            }
        }
    }

    #[test]
    fn native_remote_resume_preserves_nonpermission_configuration_exactly() {
        let arguments: Vec<String> = [
            "--model",
            "approval_policy=literal-model-name",
            "--enable",
            "some_feature",
            "--disable",
            "apps",
            "--strict-config",
            "--config",
            "tui.show_tooltips=false",
            "-c",
            "model_reasoning_effort=\"low\"",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(
            native_arguments(&arguments, true).unwrap(),
            provider_input::codex_arguments(&arguments).unwrap()
        );
        assert!(native_arguments(&["--config".into()], true).is_err());
    }

    #[test]
    fn native_terminal_preserves_launch_only_configuration_on_new_and_resumed_threads() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let client = Client::new(Some(path.join("fixture.socket")));
        let options = provider_input::codex_arguments(&[
            "--model".into(),
            "selected-model".into(),
            "--config".into(),
            "tui.screen_reader_detection_done=true".into(),
            "-c".into(),
            "tui.show_tooltips=false".into(),
            "--disable".into(),
            "apps".into(),
            "--strict-config".into(),
        ])
        .unwrap();
        for resume in [None, Some("12345678-1234-1234-1234-123456789abc")] {
            let startup = Startup {
                client: &client,
                cwd: path,
                profile: path,
                program: path,
                directory: path,
                port: 12345,
                token: "private-test-capability",
                name: None,
                guided: false,
                resume,
                options: &options,
                explicit_profile: false,
            };
            let command = startup.terminal_command();
            let actual: Vec<_> = command
                .as_std()
                .get_args()
                .map(|value| value.to_str().unwrap().to_owned())
                .collect();
            let mut expected = options.clone();
            if let Some(session) = resume {
                expected.extend(["resume".into(), session.into()]);
            }
            expected.extend([
                "--no-alt-screen".into(),
                "--remote".into(),
                "ws://127.0.0.1:12345".into(),
                "--remote-auth-token-env".into(),
                "AGENTDOCKER_NATIVE_CAPABILITY".into(),
            ]);
            assert_eq!(actual, expected);
            assert!(!actual.iter().any(|argument| argument == startup.token));
            assert_eq!(std::fs::read_dir(path).unwrap().count(), 0);
        }
    }

    #[test]
    fn reopen_requires_the_exact_idle_persisted_root_in_its_original_checkout() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().canonicalize().unwrap();
        let thread = serde_json::json!({
            "id":"original", "sessionId":"original", "cwd":cwd,
            "threadSource":"user", "forkedFromId":null, "parentThreadId":null,
            "ephemeral":false, "status":{"type":"idle"},
            "createdAt":1, "preview":"prior conversation", "turns":[{"id":"old"}]
        });
        assert!(resumed_root(&thread, "original", &cwd));
        for (key, value) in [
            ("id", serde_json::json!("different")),
            ("sessionId", serde_json::json!("different")),
            ("cwd", serde_json::json!(cwd.join("other"))),
            ("threadSource", serde_json::json!("subagent")),
            ("forkedFromId", serde_json::json!("parent")),
            ("parentThreadId", serde_json::json!("parent")),
            ("ephemeral", serde_json::json!(true)),
            ("status", serde_json::json!({"type":"active"})),
        ] {
            let mut changed = thread.clone();
            changed[key] = value;
            assert!(!resumed_root(&changed, "original", &cwd), "{key}");
            changed.as_object_mut().unwrap().remove(key);
            assert!(!resumed_root(&changed, "original", &cwd), "missing {key}");
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn receiver_is_reaped_while_native_terminal_remains_running() {
        fn sleeping_child() -> Child {
            Command::new("sleep")
                .arg("60")
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        }
        let mut terminal = sleeping_child();
        let mut server = sleeping_child();
        let receiver = sleeping_child();
        let process = identity(&receiver).unwrap();
        let mut receiver = Some(receiver);
        procinfo::end(process.pid, process.started_at, false).unwrap();
        let observed = async {
            timeout(Duration::from_secs(5), async {
                // A zombie has no live start time but is still our child. Observe
                // without taking the exit status away from wait_terminal.
                loop {
                    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
                    // SAFETY: waitid can write one siginfo_t. We only use its return code.
                    let result = unsafe {
                        libc::waitid(
                            libc::P_PID,
                            process.pid,
                            info.as_mut_ptr(),
                            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                        )
                    };
                    if result == -1 {
                        let error = std::io::Error::last_os_error();
                        if error.raw_os_error() == Some(libc::ECHILD) {
                            break;
                        }
                        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("exited receiver remained a zombie until terminal exit");
        };
        tokio::select! {
            result = wait_terminal(&mut terminal, &mut server, &mut receiver) => {
                panic!("receiver exit must not end the native terminal: {result:?}");
            },
            _ = observed => (),
        }
        assert!(receiver.is_none());
        assert!(terminal.try_wait().unwrap().is_none());
        assert!(server.try_wait().unwrap().is_none());
        retire(&mut terminal).await.unwrap();
        retire(&mut server).await.unwrap();
    }
}
