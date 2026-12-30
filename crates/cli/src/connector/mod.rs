//! The remote connector: how a client of the person's Claude or ChatGPT
//! account — the browser side panel, the web and desktop apps, a terminal
//! reaching the account's connectors — reaches the agents on this machine.
//! Those surfaces speak to a hosted connector only over public HTTPS with
//! OAuth, from the vendor's side, so this is a separate, opt-in process: it
//! binds loopback, a tunnel gives it a public name, and it serves the
//! vendors an MCP endpoint whose tools are the messaging ones. Every client
//! of the account presents the same grant from the same vendor addresses,
//! so nothing here says which one is calling: the agent a consent makes is
//! named for the connector, labelled `surface=unverified`, and what its
//! clients say about their software is kept beside its grant. One
//! connector serves every project the daemon knows: each consent chooses
//! the project its agent joins. The daemon itself never listens on the
//! network.

pub mod cimd;
pub mod clients;
pub mod http;
pub mod net;
pub mod oauth;
pub mod service;
pub mod state;
pub mod tunnel;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agentdocker_core::agent::{
    CONNECTOR_LABEL, GENERATED_NAME, NAME_LABEL, SURFACE_LABEL, UNVERIFIED_SURFACE,
};
use agentdocker_core::{AgentSpec, ErrorCode, Request, Response};
use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use crate::client::{Backend, Client};
use crate::mcp::native_identity::names_codex_conversation;
use crate::mcp::{Identity, McpServer};
use http::{Request as HttpRequest, Response as HttpResponse, escape_html, field};
use oauth::{AgentIdentity, AuthorizeRefusal, OAuthError, Store, Vendor};
use state::{StateError, StateFile};

/// Wrong pairing codes one source may type within `STRIKE_WINDOW` before
/// it is refused for the rest of it: nobody types the code wrong this often.
const SOURCE_STRIKES: u32 = 5;
const STRIKE_WINDOW: chrono::Duration = chrono::Duration::minutes(15);
/// Sources remembered at once; the oldest strikes are forgotten first.
const MAX_SOURCES: usize = 4096;
/// Wrong codes typed against one pairing code, from anywhere, before it is
/// replaced: no guess gets further than this on any code, and nobody is
/// locked out by somebody else's guessing.
const CODE_GUESSES: u32 = 20;
/// How long the page that chooses the project stays good after the code.
const TICKET_LIFETIME: chrono::Duration = chrono::Duration::minutes(10);
/// Consent pages open at once.
const MAX_TICKETS: usize = 64;
/// Registered clients kept at most; DCR is unauthenticated by design, so
/// a flood of registrations must not grow the state file without bound.
const MAX_CLIENTS: usize = 200;
/// Connections served at once.
const MAX_CONNECTIONS: usize = 64;

type ShutdownFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

#[derive(Args, Debug)]
pub struct ConnectorArgs {
    #[command(subcommand)]
    pub command: ConnectorCommand,
}

#[derive(Subcommand, Debug)]
pub enum ConnectorCommand {
    /// Serve the connector on loopback, behind a tunnel you run or one it starts for you.
    #[command(about = "Run the connector locally behind a tunnel", long_about)]
    Serve(ServeArgs),
    /// Internal owned Windows login-task entry point.
    #[cfg(windows)]
    #[command(hide = true)]
    ServiceRun(service::windows::RunArgs),
    /// Whether a connector is serving here: its address, pairing code and tunnel.
    #[command(about = "Check the connector and its pairing status", long_about)]
    Status,
    /// Run the connector as a login service with these serve arguments.
    #[command(about = "Install the connector as a login service", long_about)]
    Install(InstallArgs),
    /// Install and start a new login service, or start its unchanged definition.
    /// Refuses to replace a differently configured service.
    #[command(about = "Install or start the connector service", long_about)]
    Enable(InstallArgs),
    /// Remove the connector service.
    Uninstall {
        /// Say what would be removed without removing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// The agents that have connected through this connector, what their clients said they were, and whether they still can.
    #[command(about = "List agents connected through the connector", long_about)]
    Grants,
    /// End a connector agent's access: its tokens stop working and the agent is marked finished.
    #[command(about = "Revoke a connector agent's access", long_about)]
    Revoke {
        /// The agent's name or id, or the grant id from `grants`.
        #[arg(help = "Agent name, agent ID or grant ID", long_help)]
        agent: String,
    },
}

#[derive(Args, Debug)]
pub struct InstallArgs {
    #[command(flatten)]
    pub serve: ServeArgs,
    /// Say what would be written and run without doing it.
    #[arg(help = "Show what would be written and run", long_help)]
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Debug, Default, Clone)]
pub struct ServeArgs {
    /// Captured by Windows login-service installation, never a serve option.
    #[arg(skip)]
    service_socket: Option<PathBuf>,
    /// The HTTPS address the tunnel publishes this connector at, without a
    /// trailing slash: the vendors add `/mcp` to it. Not needed with a
    /// quick tunnel, which chooses its own; required with a named one.
    #[arg(help = "Public HTTPS address of the connector", long_help)]
    #[arg(long)]
    pub public_url: Option<String>,
    /// The address the person's browser opens for consent, when it is not
    /// --public-url: published as the OAuth authorization endpoint while the
    /// issuer, the token and registration endpoints and /mcp stay on
    /// --public-url. For a tunnel whose host a browser cannot load.
    #[arg(help = "Address to open for consent", long_help)]
    #[arg(long)]
    pub authorize_url: Option<String>,
    /// The loopback address to listen on; port 0 picks a free one.
    #[arg(help = "Loopback address to listen on", long_help)]
    #[arg(long, default_value = "127.0.0.1:0")]
    pub bind: String,
    /// The project the consent page proposes first; the person may pick any project on this machine there.
    #[arg(help = "First project to offer for consent", long_help)]
    #[arg(long)]
    pub project: Option<PathBuf>,
    /// A callback URL to admit besides the vendors' own, for a hosted client of yours.
    #[arg(help = "Additional callback URL to allow", long_help)]
    #[arg(long = "allow-callback")]
    pub allow_callbacks: Vec<String>,
    /// Start the tunnel too: `tailscale` (Funnel on this machine's own stable `*.ts.net` name) or `cloudflared` (a quick tunnel with a random hostname, or with --tunnel-name a named one you routed).
    #[arg(help = "Start a tunnel with the connector", long_help)]
    #[arg(long, value_parser = ["tailscale", "cloudflared"])]
    pub tunnel: Option<String>,
    /// The named cloudflared tunnel to run (`cloudflared tunnel create <name>` and a DNS route first); needs --public-url.
    #[arg(help = "Cloudflared tunnel name", long_help)]
    #[arg(long, requires = "tunnel")]
    pub tunnel_name: Option<String>,
    /// The public HTTPS port for Tailscale Funnel: 443, 8443 or 10000.
    #[arg(help = "HTTPS port for Tailscale Funnel", long_help)]
    #[arg(long, default_value_t = 443, requires = "tunnel")]
    pub tunnel_port: u16,
    /// Where cloudflared is, when not on PATH or in the usual places.
    #[arg(help = "Path to cloudflared", long_help)]
    #[arg(long, requires = "tunnel")]
    pub cloudflared: Option<PathBuf>,
    /// Where the tailscale CLI is, when not on PATH, in the usual places or in the macOS app.
    #[arg(help = "Path to the tailscale command", long_help)]
    #[arg(long, requires = "tunnel")]
    pub tailscale: Option<PathBuf>,
    /// Only admit these addresses at /register, /token and /mcp: a CIDR, `anthropic`, `openai` (its HTTPS feed, refreshed hourly), or `@<file>` (local feed JSON or CIDRs, re-read when changed). Needs the tunnel's client-address header.
    #[arg(help = "Limit access to these client addresses", long_help)]
    #[arg(long = "allow-from")]
    pub allow_from: Vec<String>,
    /// The header the tunnel writes the client address into (cloudflared: cf-connecting-ip, the default with --tunnel cloudflared).
    #[arg(help = "Header carrying the client address", long_help)]
    #[arg(long)]
    pub client_ip_header: Option<String>,
}

impl ServeArgs {
    /// The arguments back as given, for a service definition.
    pub fn to_argv(&self) -> Vec<String> {
        let mut argv = Vec::new();
        if let Some(url) = &self.public_url {
            argv.extend(["--public-url".to_owned(), url.clone()]);
        }
        if let Some(url) = &self.authorize_url {
            argv.extend(["--authorize-url".to_owned(), url.clone()]);
        }
        if self.bind != "127.0.0.1:0" {
            argv.extend(["--bind".to_owned(), self.bind.clone()]);
        }
        if let Some(project) = &self.project {
            argv.extend([
                "--project".to_owned(),
                project.to_string_lossy().into_owned(),
            ]);
        }
        for callback in &self.allow_callbacks {
            argv.extend(["--allow-callback".to_owned(), callback.clone()]);
        }
        if let Some(tunnel) = &self.tunnel {
            argv.extend(["--tunnel".to_owned(), tunnel.clone()]);
        }
        if let Some(name) = &self.tunnel_name {
            argv.extend(["--tunnel-name".to_owned(), name.clone()]);
        }
        if self.tunnel_port != 443 {
            argv.extend(["--tunnel-port".to_owned(), self.tunnel_port.to_string()]);
        }
        if let Some(path) = &self.cloudflared {
            argv.extend([
                "--cloudflared".to_owned(),
                path.to_string_lossy().into_owned(),
            ]);
        }
        if let Some(path) = &self.tailscale {
            argv.extend([
                "--tailscale".to_owned(),
                path.to_string_lossy().into_owned(),
            ]);
        }
        for allow in &self.allow_from {
            argv.extend(["--allow-from".to_owned(), allow.clone()]);
        }
        if let Some(header) = &self.client_ip_header {
            argv.extend(["--client-ip-header".to_owned(), header.clone()]);
        }
        argv
    }

    /// The header to read the client address from: the one given, else
    /// cloudflared's when it runs the tunnel.
    fn client_ip_header(&self) -> String {
        match &self.client_ip_header {
            Some(header) => header.clone(),
            None if self.tunnel.as_deref() == Some("cloudflared") => "cf-connecting-ip".into(),
            None if self.tunnel.as_deref() == Some("tailscale") => "x-forwarded-for".into(),
            None => String::new(),
        }
    }
}

pub async fn run(client: Client, args: ConnectorArgs) -> Result<()> {
    match args.command {
        ConnectorCommand::Serve(args) => serve(client, args, None).await,
        #[cfg(windows)]
        ConnectorCommand::ServiceRun(args) => service::windows::run(client, args).await,
        ConnectorCommand::Status => status(&client).await,
        ConnectorCommand::Install(args) => {
            let mut serve = args.serve;
            serve.service_socket = cfg!(windows).then(|| client.socket_path().to_owned());
            service::install(&serve, args.dry_run)
        }
        ConnectorCommand::Enable(args) => {
            let mut serve = args.serve;
            serve.service_socket = cfg!(windows).then(|| client.socket_path().to_owned());
            service::enable(&serve, args.dry_run)
        }
        ConnectorCommand::Uninstall { dry_run } => service::uninstall(dry_run).await,
        ConnectorCommand::Grants => grants(&client).await,
        ConnectorCommand::Revoke { agent } => revoke(&client, &agent).await,
    }
}

/// Where clients and grants live between runs.
fn state_path() -> PathBuf {
    agentdocker_host::dirs::home()
        .join(agentdocker_core::paths::CONNECTOR_DIR)
        .join("state.json")
}

fn load_store(path: &Path) -> Result<Store> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("{} is not a connector state file", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Store::default()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// The public address, checked: HTTPS, or plain HTTP only on loopback for
/// a trial without a tunnel.
fn public_url(raw: &str) -> Result<String> {
    origin("--public-url", raw)
}

/// The address the browser opens for consent, checked the same way: the
/// person's browser may well reach loopback, a vendor's tunnel never.
fn authorize_url(raw: &str) -> Result<String> {
    origin("--authorize-url", raw)
}

fn origin(flag: &str, raw: &str) -> Result<String> {
    let url = raw.trim().trim_end_matches('/').to_owned();
    if let Some(rest) = url.strip_prefix("http://") {
        let host = rest.split(['/', ':']).next().unwrap_or("");
        if !matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
            bail!("{flag} must be https://; plain http is accepted only on loopback");
        }
    } else if !url.starts_with("https://") {
        bail!("{flag} must start with https://");
    }
    if url.contains(['?', '#']) || url.len() > 512 {
        bail!("{flag} must be a plain origin, with at most a path");
    }
    Ok(url)
}

/// Everything a request handler needs, shared by the connections.
pub struct Connector<B> {
    backend: B,
    public_url: String,
    /// Where the browser is sent for consent when that is not the public
    /// URL; the only endpoint that moves.
    authorize_url: Option<String>,
    /// Proposed first on the consent page; the person may choose another.
    default_project: Option<agentdocker_core::ProjectRef>,
    extra_callbacks: Vec<String>,
    /// The pairing code and every guess at it, under one lock.
    gate: Mutex<Gate>,
    /// The store as this process holds it: clients and grants as the
    /// state file has them, plus codes and access tokens, which live only
    /// here. The state file's lock is always taken before this one.
    store: Mutex<Store>,
    /// Where clients and grants are kept, and the lock every change to them
    /// and every authorization from them is made under; none in a bare
    /// connector, whose store is all in memory.
    state: Option<StateFile>,
    servers: Mutex<HashMap<String, Arc<McpServer<B>>>>,
    /// The header the tunnel writes the client's address into, when known.
    client_ip_header: Option<String>,
    /// Consent pages past the code, by the hash of their ticket.
    tickets: Mutex<HashMap<String, Ticket>>,
    /// The status file and what it says, so the code it shows is current.
    status: Mutex<Option<(PathBuf, service::Serving)>>,
    allowlist: Option<net::Allowlist>,
    fetcher: Arc<cimd::Fetcher>,
}

/// The pairing code in force, the wrong guesses made against it, and the
/// wrong codes by where they came from. A guess is judged, counted, and
/// spends or replaces the code in one step under its lock, so two guesses
/// at once are two guesses in turn: one right code opens one page.
struct Gate {
    code: String,
    guesses: u32,
    strikes: HashMap<String, Strikes>,
}

/// What one typed code comes to.
enum Attempt {
    /// Its source has typed too many wrong codes to try again yet.
    StruckOut,
    Wrong,
    /// Right, and spent: the connector shows another now.
    Right,
}

struct Strikes {
    count: u32,
    since: chrono::DateTime<Utc>,
}

/// A right pairing code, spent on one authorization request: the page that
/// chooses the project is shown, and posts back, only under it.
struct Ticket {
    request: String,
    expires_at: chrono::DateTime<Utc>,
}

/// What a ticket is bound to: the request as the client made it.
fn request_key(pending: &oauth::Pending) -> String {
    oauth::hash(&format!(
        "{}\n{}\n{}\n{}",
        pending.client_id,
        pending.redirect_uri,
        pending.code_challenge,
        pending.state.as_deref().unwrap_or("")
    ))
}

/// A project the consent page offers: its root and the name shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectChoice {
    pub root: PathBuf,
    pub name: String,
}

impl<B: Backend + Clone + Send + Sync + 'static> Connector<B> {
    pub fn new(
        backend: B,
        public_url: String,
        default_project: Option<agentdocker_core::ProjectRef>,
        extra_callbacks: Vec<String>,
        pairing_code: String,
        mut store: Store,
        state_path: Option<PathBuf>,
    ) -> Self {
        store.issuer = public_url.clone();
        Self {
            backend,
            public_url,
            authorize_url: None,
            default_project,
            extra_callbacks,
            gate: Mutex::new(Gate {
                code: pairing_code,
                guesses: 0,
                strikes: HashMap::new(),
            }),
            store: Mutex::new(store),
            state: state_path.map(|path| StateFile::at(&path)),
            servers: Mutex::new(HashMap::new()),
            client_ip_header: None,
            tickets: Mutex::new(HashMap::new()),
            status: Mutex::new(None),
            allowlist: None,
            fetcher: Arc::new(cimd::fetch),
        }
    }

    /// Publish this address as the authorization endpoint, for a browser
    /// that cannot load the public one. Everything else stays on the public
    /// URL: the issuer, the token and registration endpoints, `/mcp`, and
    /// the `iss` every authorization response carries.
    pub fn with_authorize_url(mut self, url: Option<String>) -> Self {
        self.authorize_url = url;
        self
    }

    /// Admit only these addresses at the vendor-facing endpoints.
    pub fn with_allowlist(mut self, allowlist: Option<net::Allowlist>) -> Self {
        self.allowlist = allowlist;
        self
    }

    /// The header the tunnel writes the client's address into, whether or
    /// not any address is allowlisted: wrong codes are counted against it.
    /// Empty is none known.
    pub fn with_client_ip_header(mut self, header: &str) -> Self {
        self.client_ip_header = (!header.is_empty()).then(|| header.to_ascii_lowercase());
        self
    }

    /// Keep the status file under `home` saying what this connector serves,
    /// and write it now.
    pub fn with_status(self, home: PathBuf, serving: service::Serving) -> Self {
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = Some((home, serving));
        self.publish_status(|_| ());
        self
    }

    fn publish_status(&self, update: impl FnOnce(&mut service::Serving)) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let Some((home, serving)) = status.as_mut() else {
            return;
        };
        update(serving);
        if let Err(error) = service::write_status(home, serving) {
            eprintln!("agentdocker connector: could not write the status file: {error:#}");
        }
    }

    /// The pairing code the person types now.
    #[cfg(test)]
    fn pairing_code(&self) -> String {
        self.gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .code
            .clone()
    }

    /// Put a new pairing code in force and show it where the person reads
    /// it; the log says only that it changed. Called under the gate's lock,
    /// so the status file is written in the order the codes were made and
    /// never shows a code already replaced.
    fn replace_code(&self, gate: &mut Gate, why: &str) {
        let code = oauth::pairing_code();
        gate.code = code.clone();
        gate.guesses = 0;
        self.publish_status(|serving| serving.pairing_code = code);
        eprintln!(
            "agentdocker connector: pairing code replaced ({why}); `agentdocker connector status` shows the new one"
        );
    }

    /// Where a consent came from, as the tunnel reports it in the header it
    /// is known to write (the last entry of its last line, as the allowlist
    /// reads it). With no such header known, or none on the request, there
    /// is no source: no source is ever refused, and the code's own budget
    /// is what bounds guessing.
    fn source_of(&self, request: &HttpRequest) -> Option<String> {
        let header = self.client_ip_header.as_deref()?;
        net::client_ip(request, header).map(|ip| ip.to_string())
    }

    /// Judge one typed code, count it and spend or replace the code, in
    /// one step.
    fn attempt(&self, source: Option<&str>, typed: &str, now: chrono::DateTime<Utc>) -> Attempt {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        gate.strikes
            .retain(|_, s| now.signed_duration_since(s.since) < STRIKE_WINDOW);
        if let Some(source) = source
            && gate
                .strikes
                .get(source)
                .is_some_and(|s| s.count >= SOURCE_STRIKES)
        {
            return Attempt::StruckOut;
        }
        if oauth::pairing_code_matches(&gate.code, typed) {
            self.replace_code(&mut gate, "used");
            return Attempt::Right;
        }
        gate.guesses += 1;
        if let Some(source) = source {
            if gate.strikes.len() >= MAX_SOURCES
                && !gate.strikes.contains_key(source)
                && let Some(oldest) = gate
                    .strikes
                    .iter()
                    .min_by_key(|(_, s)| s.since)
                    .map(|(k, _)| k.clone())
            {
                gate.strikes.remove(&oldest);
            }
            gate.strikes
                .entry(source.to_owned())
                .or_insert(Strikes {
                    count: 0,
                    since: now,
                })
                .count += 1;
        }
        if gate.guesses >= CODE_GUESSES {
            self.replace_code(&mut gate, "too many wrong guesses");
        }
        Attempt::Wrong
    }

    /// Spend a right code on this request: a ticket for its next page.
    fn issue_ticket(&self, pending: &oauth::Pending, now: chrono::DateTime<Utc>) -> String {
        let ticket = oauth::random_token();
        let mut tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        tickets.retain(|_, t| t.expires_at > now);
        if tickets.len() >= MAX_TICKETS
            && let Some(oldest) = tickets
                .iter()
                .min_by_key(|(_, t)| t.expires_at)
                .map(|(k, _)| k.clone())
        {
            tickets.remove(&oldest);
        }
        tickets.insert(
            oauth::hash(&ticket),
            Ticket {
                request: request_key(pending),
                expires_at: now + TICKET_LIFETIME,
            },
        );
        ticket
    }

    fn ticket_holds(
        &self,
        ticket: &str,
        pending: &oauth::Pending,
        now: chrono::DateTime<Utc>,
    ) -> bool {
        let mut tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        tickets.retain(|_, t| t.expires_at > now);
        tickets
            .get(&oauth::hash(ticket))
            .is_some_and(|t| t.request == request_key(pending))
    }

    /// What fetches a client's metadata document; tests supply a table.
    #[cfg(test)]
    pub fn with_fetcher(mut self, fetcher: Arc<cimd::Fetcher>) -> Self {
        self.fetcher = fetcher;
        self
    }

    /// The projects the daemon has seen agents in, by root, with the
    /// default first when there is one. A daemon that does not answer
    /// leaves the default alone: the page still works, with less choice.
    async fn known_projects(&self) -> Vec<ProjectChoice> {
        let mut choices: Vec<ProjectChoice> = self
            .default_project
            .iter()
            .map(|p| ProjectChoice {
                root: p.root.clone(),
                name: p.name(),
            })
            .collect();
        if let Ok(Response::Agents { agents, .. }) = self
            .backend
            .call(Request::List {
                all: true,
                project: None,
                labels: Default::default(),
            })
            .await
        {
            let mut roots: Vec<agentdocker_core::ProjectRef> = agents
                .into_iter()
                .filter_map(|agent| agent.project)
                .collect();
            roots.sort_by(|a, b| a.root.cmp(&b.root));
            roots.dedup_by(|a, b| a.root == b.root);
            for project in roots {
                if !choices.iter().any(|c| c.root == project.root) {
                    choices.push(ProjectChoice {
                        name: project.name(),
                        root: project.root,
                    });
                }
            }
        }
        choices
    }

    /// The project a consent form names, if it names one that is here:
    /// a typed folder first, then the chosen entry, then the default.
    /// A path that is not a directory on this machine is a problem the
    /// page shows, not a project.
    fn chosen_project(
        &self,
        form: &[(String, String)],
    ) -> Result<Option<agentdocker_core::ProjectRef>, &'static str> {
        let typed = field(form, "project_path")
            .map(str::trim)
            .filter(|p| !p.is_empty());
        let picked = field(form, "project")
            .map(str::trim)
            .filter(|p| !p.is_empty());
        let Some(named) = typed.or(picked) else {
            return Ok(self.default_project.clone());
        };
        if let Some(default) = &self.default_project
            && default.root == Path::new(named)
        {
            return Ok(Some(default.clone()));
        }
        let path = Path::new(named);
        if !path.is_absolute() {
            return Err("The project is a full path to a folder on this machine.");
        }
        if !path.is_dir() {
            return Err("That folder is not on this machine.");
        }
        Ok(Some(agentdocker_host::project::discover(path)))
    }

    /// A URL-formatted `client_id` is its own registration: fetch its
    /// metadata document (once an hour) and admit it, or say why not
    /// before anything is sent to a callback it names.
    async fn ensure_metadata_client(&self, client_id: &str) -> Result<(), OAuthError> {
        if !oauth::is_metadata_client_id(client_id) {
            return Ok(());
        }
        {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            if store.metadata_client_fresh(client_id, Utc::now()) {
                return Ok(());
            }
            if !store.clients.contains_key(client_id) && !store.make_room(MAX_CLIENTS, Utc::now()) {
                return Err(OAuthError::new(
                    "invalid_client",
                    "this connector holds as many clients as it will; try again in a few minutes",
                ));
            }
        }
        let host = oauth::host_of(client_id).unwrap_or_default();
        if Vendor::of_metadata_host(host, &self.extra_callbacks).is_none() {
            return Err(OAuthError::new(
                "invalid_client",
                format!(
                    "{host} is not a host this connector fetches client metadata from; only the vendors' hosted surfaces can connect"
                ),
            ));
        }
        let fetcher = self.fetcher.clone();
        let url = client_id.to_owned();
        let document = tokio::task::spawn_blocking(move || fetcher(&url))
            .await
            .map_err(|_| {
                OAuthError::new("invalid_client", "the metadata fetch did not finish")
            })??;
        let admitted = self.under_state(
            |store| {
                let before = store.clients.get(client_id).cloned();
                store
                    .admit_metadata_client(client_id, &document, &self.extra_callbacks, Utc::now())
                    .map(|_| before)
            },
            |store, admitted| {
                if let Ok(before) = admitted {
                    match before {
                        Some(before) => store.clients.insert(client_id.to_owned(), before.clone()),
                        None => store.clients.remove(client_id),
                    };
                }
            },
        );
        match admitted {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => return Err(error),
            Err(error) => {
                eprintln!("agentdocker connector: admitting {client_id} refused: {error}");
                return Err(OAuthError::new(
                    "temporarily_unavailable",
                    format!("the connector cannot keep its state just now ({error})"),
                ));
            }
        }
        eprintln!("agentdocker connector: admitted the client metadata document at {client_id}");
        Ok(())
    }

    fn mcp_url(&self) -> String {
        format!("{}/mcp", self.public_url)
    }

    /// Waiting `wait` for the state's lock, for tests of a lock held long.
    #[cfg(test)]
    fn with_state_wait(mut self, wait: std::time::Duration) -> Self {
        self.state = self.state.map(|file| file.waiting(wait));
        self
    }

    /// Change the store under the state file's lock, from the file as it is
    /// now: what another process revoked there is taken in first, then
    /// `change` runs, then the store is published durably before the lock
    /// goes. When the file cannot be locked, read or written, `undo` puts
    /// back what `change` did (it runs only if `change` did) and the caller
    /// answers that it is unavailable: nothing is reported done that is not
    /// kept.
    fn under_state<T>(
        &self,
        change: impl FnOnce(&mut Store) -> T,
        undo: impl FnOnce(&mut Store, &T),
    ) -> Result<T, StateError> {
        let Some(file) = &self.state else {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            return Ok(change(&mut store));
        };
        let held = file.lock()?;
        let disk = file.read(&held, false)?;
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        store.import_revocations(&disk);
        let outcome = change(&mut store);
        if let Err(error) = file.publish(&held, &store) {
            undo(&mut store, &outcome);
            // The refused change had already replaced the file: try to put
            // back what is kept, so the file says what memory says and a
            // restart honours no token that was not handed out. That save
            // can fail too; the log then says which state the file is in.
            if let StateError::Unsynced(_) = error {
                match file.publish(&held, &store) {
                    Ok(()) => {}
                    Err(again @ StateError::Unsynced(_)) => eprintln!(
                        "agentdocker connector: the refused change is taken back out of the state file, not yet durably: {again}"
                    ),
                    Err(again) => eprintln!(
                        "agentdocker connector: a refused change stays in the state file until its next save: {again}"
                    ),
                }
            }
            return Err(error);
        }
        Ok(outcome)
    }

    /// The grant behind a bearer token, decided under the state file's
    /// lock against the file as it is now, so a grant `connector revoke`
    /// ended is refused whether or not the daemon has heard.
    fn authorize(&self, bearer: &str) -> Result<Option<(String, oauth::Grant)>, StateError> {
        let held = match &self.state {
            Some(file) => {
                let held = file.lock()?;
                Some((file.read(&held, false)?, held))
            }
            None => None,
        };
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((disk, _held)) = &held {
            store.import_revocations(disk);
        }
        Ok(store.authenticate(bearer, Utc::now()))
    }

    /// A state that could not be read or kept: said in the log, and to the
    /// client as a refusal to try again, never as a success.
    fn unavailable(&self, what: &str, error: &StateError) -> HttpResponse {
        eprintln!("agentdocker connector: {what} refused: {error}");
        HttpResponse::json(
            503,
            &json!({"error": "temporarily_unavailable", "error_description": format!("the connector cannot keep its state just now ({error}); try again")}),
        )
        .header("Retry-After", "5")
    }

    /// One request in, one response out. Nothing here holds the store
    /// across an await.
    pub async fn handle(&self, request: HttpRequest) -> HttpResponse {
        // The vendor speaks to these three; the person's browser to the
        // rest. An allowlist is exact: no header, no entry.
        if matches!(request.path(), "/register" | "/token" | "/mcp")
            && let Some(allowlist) = &self.allowlist
            && !allowlist.allows(&request)
        {
            eprintln!(
                "agentdocker connector: refused {} from {} (not in --allow-from)",
                request.path(),
                allowlist
                    .client_ip(&request)
                    .map(|ip| ip.to_string())
                    .unwrap_or_else(|| "an unreported address".to_owned())
            );
            return HttpResponse::json(
                403,
                &json!({"error": "forbidden", "error_description": "this address is not one the connector admits"}),
            );
        }
        match (request.method.as_str(), request.path()) {
            ("GET", "/") => self.front_page(),
            ("GET", "/.well-known/oauth-protected-resource")
            | ("GET", "/.well-known/oauth-protected-resource/mcp") => {
                HttpResponse::json(200, &self.resource_metadata())
            }
            ("GET", "/.well-known/oauth-authorization-server")
            | ("GET", "/.well-known/oauth-authorization-server/mcp") => {
                HttpResponse::json(200, &self.server_metadata())
            }
            ("POST", "/register") => self.register(&request),
            ("GET", "/authorize") => self.consent_form(&request).await,
            ("POST", "/authorize") => self.consent(&request).await,
            ("POST", "/token") => self.token(&request).await,
            ("POST", "/mcp") => self.mcp(&request).await,
            ("GET" | "DELETE", "/mcp") => HttpResponse::text(
                405,
                "this connector answers JSON-RPC over POST only; it opens no stream",
            )
            .header("Allow", "POST"),
            _ => HttpResponse::text(404, "not here"),
        }
    }

    fn resource_metadata(&self) -> Value {
        json!({
            "resource": self.mcp_url(),
            "authorization_servers": [self.public_url],
            "scopes_supported": [oauth::SCOPE],
            "bearer_methods_supported": ["header"],
            "resource_name": "AgentDocker connector",
        })
    }

    fn server_metadata(&self) -> Value {
        json!({
            "issuer": self.public_url,
            "authorization_endpoint": format!(
                "{}/authorize",
                self.authorize_url.as_deref().unwrap_or(&self.public_url)
            ),
            "token_endpoint": format!("{}/token", self.public_url),
            "registration_endpoint": format!("{}/register", self.public_url),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": [oauth::SCOPE],
            // A vendor's own metadata document stands in for registration
            // (draft-ietf-oauth-client-id-metadata-document); ChatGPT uses
            // its one stable client and callback when the issuer is named
            // in every authorization response (RFC 9207).
            "client_id_metadata_document_supported": true,
            "authorization_response_iss_parameter_supported": true,
        })
    }

    fn front_page(&self) -> HttpResponse {
        HttpResponse::html(
            200,
            page(
                "AgentDocker connector",
                &format!(
                    "<p>This is an AgentDocker connector. It lets a chat in your Claude or ChatGPT account join the messaging and board of one project on this machine. A connector belongs to the whole account, so every surface of it offers the connector, Claude Code sessions about other work included; it acts only in the project chosen at consent.</p>\
                     <p>Add <code>{}</code> as a custom connector: in Claude under <i>Settings › Connectors › Add custom connector</i>, in ChatGPT under <i>Settings › Connectors › Advanced › Developer mode</i>. Consent asks for the pairing code shown by <code>agentdocker connector status</code> or the desktop's Tools screen, and which project the agent joins.</p>\
                     <p>An agent connected this way has no checkout here: it can find agents, message them, read its inbox and the journal, and nothing else.</p>",
                    escape_html(&self.mcp_url())
                ),
            ),
        )
    }

    fn register(&self, request: &HttpRequest) -> HttpResponse {
        let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
            return HttpResponse::json(
                400,
                &OAuthError {
                    code: "invalid_client_metadata",
                    description: "the registration body is not JSON".into(),
                }
                .json(),
            );
        };
        let outcome = self.under_state(
            |store| {
                if !store.make_room(MAX_CLIENTS, Utc::now()) {
                    return None;
                }
                Some(store.register_client(&body, &self.extra_callbacks, Utc::now()))
            },
            |store, outcome| {
                if let Some(Ok(reply)) = outcome
                    && let Some(id) = reply["client_id"].as_str()
                {
                    store.clients.remove(id);
                }
            },
        );
        match outcome {
            Ok(Some(Ok(reply))) => HttpResponse::json(201, &reply),
            Ok(Some(Err(error))) => HttpResponse::json(400, &error.json()),
            Ok(None) => HttpResponse::json(
                429,
                &json!({"error": "too_many_clients", "error_description": "this connector holds as many registered clients as it will; try again in a few minutes"}),
            ),
            Err(error) => self.unavailable("a registration", &error),
        }
    }

    /// Validate the request and ask for the pairing code, or say why not.
    /// Nothing about this machine is shown before the code is right.
    async fn consent_form(&self, request: &HttpRequest) -> HttpResponse {
        let params = http::parse_query(request.query());
        if let Some(client_id) = field(&params, "client_id")
            && let Err(error) = self.ensure_metadata_client(client_id).await
        {
            return self.refuse_authorization(AuthorizeRefusal::Page(error));
        }
        let pending = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.begin_authorization(&params)
        };
        match pending {
            Ok(pending) => HttpResponse::html(200, self.code_html(&pending, None)),
            Err(refusal) => self.refuse_authorization(refusal),
        }
    }

    fn refuse_authorization(&self, refusal: AuthorizeRefusal) -> HttpResponse {
        match refusal {
            // The connector could not keep its state: the client is fine,
            // and the same request may succeed in a moment.
            AuthorizeRefusal::Page(error) if error.code == "temporarily_unavailable" => {
                HttpResponse::html(
                    503,
                    page(
                        "Try again in a moment",
                        &format!(
                            "<p>{}</p><p>The connector did not go on with this request. Reload this page in a moment; if it keeps happening, the connector's output on the machine that runs it says why.</p>",
                            escape_html(&error.description)
                        ),
                    ),
                )
                .header("Retry-After", "5")
            }
            AuthorizeRefusal::Page(error) => HttpResponse::html(
                400,
                page(
                    "Cannot continue",
                    &format!(
                        "<p>{}</p><p>Only a client registered by Claude or ChatGPT can connect here.</p>",
                        escape_html(&error.description)
                    ),
                ),
            ),
            AuthorizeRefusal::Redirect(pending, error) => {
                HttpResponse::redirect(&pending.error_redirect(&error))
            }
        }
    }

    fn hidden_fields(pending: &oauth::Pending) -> String {
        pending
            .fields()
            .iter()
            .map(|(name, value)| {
                format!(
                    "<input type=\"hidden\" name=\"{name}\" value=\"{}\">",
                    escape_html(value)
                )
            })
            .collect()
    }

    /// The first consent page: who asks, and the pairing code.
    fn code_html(&self, pending: &oauth::Pending, problem: Option<&str>) -> String {
        let hidden = Self::hidden_fields(pending);
        let who = escape_html(&pending.shown_as);
        let problem = problem
            .map(|p| format!("<p class=\"problem\">{}</p>", escape_html(p)))
            .unwrap_or_default();
        page(
            "Connect an agent",
            &format!(
                "<p><b>{who}</b> asks to join a project on this machine.</p>\
                 {problem}\
                 <form method=\"post\" action=\"/authorize\">{hidden}\
                 <label>Pairing code, from <code>agentdocker connector status</code> or the desktop's Tools screen<br><input name=\"pairing_code\" autocomplete=\"off\" autofocus required placeholder=\"ABCDE-FGHJK\"></label>\
                 <button type=\"submit\">Continue</button></form>"
            ),
        )
    }

    /// The second consent page, past the code: what the agent may do, a
    /// name, and which project it joins — the ones the daemon knows to
    /// pick from, or any folder on this machine typed in.
    fn choose_html(
        &self,
        pending: &oauth::Pending,
        ticket: &str,
        projects: &[ProjectChoice],
        problem: Option<&str>,
    ) -> String {
        let hidden = Self::hidden_fields(pending);
        let ticket = escape_html(ticket);
        let who = escape_html(&pending.shown_as);
        let suggested = generated_name(pending.vendor);
        let problem = problem
            .map(|p| format!("<p class=\"problem\">{}</p>", escape_html(p)))
            .unwrap_or_default();
        let options: String = projects
            .iter()
            .enumerate()
            .map(|(i, p)| {
                format!(
                    "<option value=\"{}\"{}>{} — {}</option>",
                    escape_html(&p.root.to_string_lossy()),
                    if i == 0 { " selected" } else { "" },
                    escape_html(&p.name),
                    escape_html(&p.root.to_string_lossy())
                )
            })
            .collect();
        let chooser = if projects.is_empty() {
            "<label>Project this agent joins: the full path of a folder on this machine<br><input name=\"project_path\" required placeholder=\"/Users/you/project\"></label>".to_owned()
        } else {
            format!(
                "<label>Project this agent joins<br><select name=\"project\">{options}</select></label>\
                 <label>…or the full path of another folder on this machine<br><input name=\"project_path\" placeholder=\"/Users/you/project\"></label>"
            )
        };
        page(
            "Connect an agent",
            &format!(
                "<p><b>{who}</b> asks to join a project on this machine. It will be able to find that project's agents, message them, read its own inbox, the journal and the board. It gets no files, leases or worktrees, and nothing of any other project. Your whole account will offer it, Claude Code sessions about other work too, so choose the project you'd want any of them to reach.</p>\
                 {problem}\
                 <form method=\"post\" action=\"/authorize\">{hidden}\
                 <input type=\"hidden\" name=\"consent_ticket\" value=\"{ticket}\">\
                 {chooser}\
                 <label>Name for this agent<br><input name=\"agent_name\" value=\"{suggested}\" maxlength=\"64\" pattern=\"[A-Za-z0-9._-]+\"></label>\
                 <button type=\"submit\">Connect</button></form>"
            ),
        )
    }

    /// A consent form came back. The pairing code proves the person at
    /// this page is the person at the machine, and is spent on it: the
    /// next page, under a ticket, chooses the project and the name.
    async fn consent(&self, request: &HttpRequest) -> HttpResponse {
        let Some(form) = request.form() else {
            return HttpResponse::text(
                415,
                "the consent form posts as application/x-www-form-urlencoded",
            );
        };
        if let Some(client_id) = field(&form, "client_id")
            && let Err(error) = self.ensure_metadata_client(client_id).await
        {
            return self.refuse_authorization(AuthorizeRefusal::Page(error));
        }
        let pending = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.begin_authorization(&form)
        };
        let pending = match pending {
            Ok(pending) => pending,
            Err(refusal) => return self.refuse_authorization(refusal),
        };
        let now = Utc::now();
        if let Some(ticket) = field(&form, "consent_ticket") {
            if !self.ticket_holds(ticket, &pending, now) {
                return HttpResponse::html(
                    403,
                    self.code_html(
                        &pending,
                        Some("That page has expired; type the pairing code again."),
                    ),
                );
            }
            return self.choose(&form, &pending, ticket).await;
        }
        let source = self.source_of(request);
        let typed = field(&form, "pairing_code").unwrap_or("");
        match self.attempt(source.as_deref(), typed, now) {
            Attempt::StruckOut => {
                return HttpResponse::html(
                    429,
                    page(
                        "Too many wrong codes",
                        "<p>Too many wrong pairing codes from here. Try again in a quarter of an hour.</p>",
                    ),
                );
            }
            Attempt::Wrong => {
                eprintln!("agentdocker connector: consent refused, wrong pairing code");
                return HttpResponse::html(
                    403,
                    self.code_html(
                        &pending,
                        Some("That is not the pairing code this connector shows now."),
                    ),
                );
            }
            Attempt::Right => {}
        }
        let ticket = self.issue_ticket(&pending, now);
        let projects = self.known_projects().await;
        HttpResponse::html(200, self.choose_html(&pending, &ticket, &projects, None))
    }

    /// The project and the name, under a ticket that holds: the daemon gets
    /// one new agent identity and the client gets its code.
    async fn choose(
        &self,
        form: &[(String, String)],
        pending: &oauth::Pending,
        ticket: &str,
    ) -> HttpResponse {
        // The page comes back with what was chosen, so a slip costs one
        // field, not the whole form.
        let again = |problem: &str| {
            let chosen: Vec<ProjectChoice> = field(form, "project")
                .filter(|p| !p.trim().is_empty())
                .map(|p| ProjectChoice {
                    root: PathBuf::from(p),
                    name: Path::new(p)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.to_owned()),
                })
                .into_iter()
                .chain(self.default_project.iter().map(|p| ProjectChoice {
                    root: p.root.clone(),
                    name: p.name(),
                }))
                .fold(Vec::new(), |mut choices: Vec<ProjectChoice>, choice| {
                    if !choices.iter().any(|c| c.root == choice.root) {
                        choices.push(choice);
                    }
                    choices
                });
            self.choose_html(pending, ticket, &chosen, Some(problem))
        };
        let project = match self.chosen_project(form) {
            Ok(Some(project)) => project,
            Ok(None) => {
                return HttpResponse::html(400, again("Choose the project this agent joins."));
            }
            Err(problem) => return HttpResponse::html(400, again(problem)),
        };
        let typed_name = field(form, "agent_name")
            .filter(|n| {
                n.len() <= 64
                    && n.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            })
            .map(str::to_owned);
        let generated = typed_name.is_none();
        let name = typed_name.unwrap_or_else(|| generated_name(pending.vendor));
        // A name that is already an agent's here is refused now, on the
        // page, rather than at the token exchange where nobody is looking.
        if !generated
            && let Ok(Response::Agent { agent }) = self
                .backend
                .call(Request::Inspect {
                    agent: name.clone(),
                })
                .await
            && agent.status.is_live()
        {
            return HttpResponse::html(
                409,
                again("That name is already a live agent's here; pick another."),
            );
        }
        // One consent per ticket, and only while it holds: taken out, then
        // judged against the time now, however long the checks above took.
        let taken = self
            .tickets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&oauth::hash(ticket));
        if !taken.is_some_and(|t| t.expires_at > Utc::now() && t.request == request_key(pending)) {
            return HttpResponse::html(
                403,
                self.code_html(
                    pending,
                    Some("That page has expired; type the pairing code again."),
                ),
            );
        }
        let redirect = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.complete_authorization(
                pending,
                name.clone(),
                generated,
                project.root.clone(),
                Utc::now(),
            )
        };
        eprintln!(
            "agentdocker connector: {} consented to join {} as {}; waiting for the token exchange",
            pending.vendor.label(),
            project.name(),
            name
        );
        HttpResponse::redirect(&redirect)
    }

    /// One external, pidless agent per redeemed consent, in the project
    /// the consent chose. It stays registered until revoked, and counts as
    /// connected while it is heard from (`AgentRecord::is_present`). The
    /// callback says whose account the client is, never which of the
    /// account's surfaces will use it, so the record says the surface is
    /// unverified.
    async fn register_agent(&self, consent: &oauth::Consent) -> Result<AgentIdentity> {
        let vendor = consent.vendor;
        let generated = consent.generated;
        let mut attempt = consent.agent_name.clone();
        for _ in 0..3 {
            let mut labels = std::collections::BTreeMap::from([
                (CONNECTOR_LABEL.to_owned(), "true".to_owned()),
                ("vendor".to_owned(), vendor.label().to_owned()),
                (SURFACE_LABEL.to_owned(), UNVERIFIED_SURFACE.to_owned()),
            ]);
            if generated {
                labels.insert(NAME_LABEL.to_owned(), GENERATED_NAME.to_owned());
            }
            let spec = AgentSpec {
                name: attempt.clone(),
                runtime: vendor.runtime().to_owned(),
                workdir: Some(consent.project.clone()),
                labels,
                ..AgentSpec::default()
            };
            match self
                .backend
                .call(Request::Register {
                    spec,
                    pid: None,
                    session: None,
                })
                .await?
            {
                Response::Agent { agent } => {
                    return Ok(AgentIdentity {
                        id: agent.id.to_string(),
                        name: agent.spec.name,
                        runtime: agent.spec.runtime,
                        project: consent.project.clone(),
                    });
                }
                Response::Error {
                    code: ErrorCode::NameTaken,
                    ..
                } if generated => {
                    attempt = generated_name(vendor);
                }
                Response::Error { code, message, .. } => {
                    bail!("{message} ({code:?})");
                }
                other => bail!("unexpected reply to register: {other:?}"),
            }
        }
        bail!("could not find a free name for the connector agent")
    }

    /// The token endpoint. Redeeming a code is where the connector agent
    /// comes into being: the daemon registers it, then the grant and its
    /// first tokens exist. A refresh only rotates.
    async fn token(&self, request: &HttpRequest) -> HttpResponse {
        let Some(form) = request.form() else {
            return HttpResponse::json(
                400,
                &json!({"error": "invalid_request", "error_description": "the token request must be application/x-www-form-urlencoded"}),
            );
        };
        let outcome = match field(&form, "grant_type") {
            Some("authorization_code") => {
                let consent = {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    store.redeem_code(&form, Utc::now())
                };
                match consent {
                    Err(error) => Err(error),
                    Ok(consent) => match self.register_agent(&consent).await {
                        Ok(identity) => {
                            eprintln!(
                                "agentdocker connector: {} connected as {} ({}) in {}",
                                consent.vendor.label(),
                                identity.name,
                                identity.id,
                                consent.project.display()
                            );
                            let agent = identity.id.clone();
                            match self.under_state(
                                |store| store.issue(&consent, identity, Utc::now()),
                                |store, issued| {
                                    if let Some(grant) = store.grant_of(issued) {
                                        store.restore(&grant, None, issued);
                                    }
                                },
                            ) {
                                Ok(issued) => Ok(issued),
                                Err(error) => {
                                    // The grant was not kept, so nothing can
                                    // reach the agent made for it: end it.
                                    let _ = self.backend.call(Request::Deregister { agent }).await;
                                    return self.unavailable("a token exchange", &error);
                                }
                            }
                        }
                        Err(error) => {
                            eprintln!(
                                "agentdocker connector: the daemon refused the connector agent: {error:#}"
                            );
                            Err(OAuthError {
                                code: "invalid_grant",
                                description: format!(
                                    "the daemon did not accept the agent; consent again ({error:#})"
                                ),
                            })
                        }
                    },
                }
            }
            // Under the state file's lock: a grant `connector revoke` ended
            // is refused here, and the rotated token is durable before it
            // is handed out.
            Some("refresh_token") => match self.under_state(
                |store| {
                    let before = store.refreshing(&form);
                    store
                        .refresh(&form, Utc::now())
                        .map(|issued| (issued, before))
                },
                |store, refreshed| {
                    if let Ok((issued, Some((grant, before)))) = refreshed {
                        store.restore(grant, Some(before.clone()), issued);
                    }
                },
            ) {
                Ok(refreshed) => refreshed.map(|(issued, _)| issued),
                Err(error) => return self.unavailable("a token refresh", &error),
            },
            Some(other) => Err(OAuthError {
                code: "unsupported_grant_type",
                description: format!("{other} is not issued here"),
            }),
            None => Err(OAuthError {
                code: "invalid_request",
                description: "grant_type is missing".into(),
            }),
        };
        match outcome {
            Ok(issued) => HttpResponse::json(200, &issued.json()),
            Err(error) => HttpResponse::json(400, &error.json()),
        }
    }

    fn unauthorized(&self, why: &str) -> HttpResponse {
        HttpResponse::json(
            401,
            &json!({"error": "invalid_token", "error_description": why}),
        )
        .header(
            "WWW-Authenticate",
            format!(
                "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\", scope=\"{}\", error=\"invalid_token\"",
                self.public_url,
                oauth::SCOPE
            ),
        )
    }

    /// Streamable HTTP: JSON-RPC in, JSON out. Every accepted request is
    /// a heartbeat for the agent; an agent the daemon no longer holds
    /// live ends its grant.
    async fn mcp(&self, request: &HttpRequest) -> HttpResponse {
        let Some(bearer) = request.bearer() else {
            return self.unauthorized("a bearer token is required");
        };
        let grant = match self.authorize(bearer) {
            Ok(grant) => grant,
            Err(error) => return self.unavailable("an MCP request", &error),
        };
        let Some((grant_id, grant)) = grant else {
            return self.unauthorized("the token is unknown, expired or revoked");
        };
        match self
            .backend
            .call(Request::Inspect {
                agent: grant.agent_id.clone(),
            })
            .await
        {
            Ok(Response::Agent { agent }) if agent.status.is_live() => {}
            // The daemon answered: the agent is over. Only its answer ends
            // a grant; a daemon that is not answering ends nothing.
            Ok(Response::Agent { .. })
            | Ok(Response::Error {
                code: ErrorCode::NotFound,
                ..
            }) => {
                // Refused whether or not the end is kept: the daemon said so.
                if let Err(error) = self.under_state(
                    |store| {
                        store.revoke(&grant_id, Utc::now());
                    },
                    |_, _| {},
                ) {
                    eprintln!(
                        "agentdocker connector: ending the grant of {} was not saved: {error}",
                        grant.agent_name
                    );
                }
                self.servers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&grant.agent_id);
                return self.unauthorized("this connector agent was ended; connect again");
            }
            Ok(other) => {
                eprintln!("agentdocker connector: unexpected reply to inspect: {other:?}");
                return HttpResponse::json(
                    503,
                    &json!({"error": "daemon_unavailable", "error_description": "the daemon gave an unexpected answer; try again"}),
                )
                .header("Retry-After", "5");
            }
            Err(error) => {
                eprintln!("agentdocker connector: the daemon is not answering: {error:#}");
                return HttpResponse::json(
                    503,
                    &json!({"error": "daemon_unavailable", "error_description": "the daemon is not answering; the grant stands, try again"}),
                )
                .header("Retry-After", "5");
            }
        }
        if request.content_type() != Some("application/json") {
            return HttpResponse::json(
                415,
                &json!({"error": "unsupported_media_type", "error_description": "JSON-RPC is posted as application/json"}),
            );
        }
        let incoming: Value = match serde_json::from_slice(&request.body) {
            Ok(value) => value,
            Err(error) => {
                return HttpResponse::json(
                    400,
                    &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {error}")}}),
                );
            }
        };
        // What the client says about its software is kept beside the
        // grant, bounded and without any value a person could be known by:
        // the grant cannot tell its clients apart any other way.
        let user_agent = request.header("user-agent");
        let protocol = request.header("mcp-protocol-version");
        let mut new_client = false;
        {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            for message in messages(&incoming) {
                if let Some(fingerprint) = clients::Fingerprint::of(user_agent, protocol, message) {
                    new_client |= store.observe_client(&grant_id, fingerprint, Utc::now());
                }
            }
        }
        // A client new to the grant is worth saving. Bookkeeping, not
        // authorization: a save that fails is logged and the request goes
        // on, and the next save carries it.
        if new_client && let Err(error) = self.under_state(|_| {}, |_, _| {}) {
            eprintln!(
                "agentdocker connector: a new client of {} was not saved: {error}",
                grant.agent_name
            );
        }
        if messages(&incoming).any(|message| {
            message["method"] == "tools/call"
                && names_codex_conversation(&message["params"]["_meta"])
        }) {
            eprintln!(
                "agentdocker connector: refused a tool call naming a Codex conversation, sent as {}; Codex uses AgentDocker's local MCP server",
                grant.agent_name
            );
        }
        // Only a tool call is somebody using the agent. A vendor's client
        // initializes and lists tools whenever a conversation or session
        // loads the connector — Claude Code loads the claude.ai connectors
        // at every start — and counting those kept a connector agent
        // connected an hour after each, with nobody on the other side. A
        // call from a Codex conversation is refused, and is nobody using it.
        if calls_a_tool(&incoming) {
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(250),
                self.backend.call(Request::Heartbeat {
                    agent: grant.agent_id.clone(),
                }),
            )
            .await;
        }
        let server = {
            let mut servers = self.servers.lock().unwrap_or_else(|e| e.into_inner());
            servers
                .entry(grant.agent_id.clone())
                .or_insert_with(|| {
                    Arc::new(
                        McpServer::new(
                            self.backend.clone(),
                            Identity {
                                id: grant.agent_id.clone(),
                                name: grant.agent_name.clone(),
                                registered_here: false,
                                host_pid: None,
                                host_started_at: None,
                            },
                        )
                        .remote(grant.project.clone())
                        .limit_by_roles(),
                    )
                })
                .clone()
        };
        match server.handle_incoming(incoming).await {
            Some(reply) => HttpResponse::json(200, &reply).emitted_for(grant.agent_id),
            None => HttpResponse::new(202),
        }
    }

    /// Count only authenticated MCP bodies after the actual response flush.
    /// OAuth/consent pages, credentials and refused requests are not model
    /// context; their responses carry no accounting attribution.
    async fn write_response<W: tokio::io::AsyncWrite + Unpin>(
        &self,
        writer: &mut W,
        response: &HttpResponse,
    ) -> std::io::Result<()> {
        http::write_response(writer, response).await?;
        if let Some(agent) = &response.emission_agent {
            crate::emission::record(
                &self.backend,
                agent,
                agentdocker_core::usage::emission::Channel::BrowserMcp,
                response.body.len(),
            )
            .await;
        }
        Ok(())
    }
}

/// The messages of a JSON-RPC body, one or a batch.
fn messages(incoming: &Value) -> std::slice::Iter<'_, Value> {
    match incoming {
        Value::Array(batch) => batch.iter(),
        message => std::slice::from_ref(message).iter(),
    }
}

/// Whether a JSON-RPC body, one message or a batch, calls a tool as the
/// connector's agent: a tool call that names a Codex conversation is
/// refused, and does not count.
fn calls_a_tool(incoming: &Value) -> bool {
    messages(incoming).any(|message| {
        message["method"] == "tools/call" && !names_codex_conversation(&message["params"]["_meta"])
    })
}

/// `claude-connector-k3f9`: the vendor, `connector`, and four random
/// characters. Nothing at consent says which surface of the account will
/// call, so the name says only how it came in.
fn generated_name(vendor: Vendor) -> String {
    let suffix: String = oauth::random_token()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(4)
        .collect::<String>()
        .to_ascii_lowercase();
    format!("{}-{suffix}", vendor.name_prefix())
}

/// A page with no assets to fetch and nothing to run.
fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{title}</title>\
         <style>body{{font:16px/1.5 system-ui,sans-serif;max-width:36rem;margin:3rem auto;padding:0 1rem;color:#1a1a1a}}label{{display:block;margin:1rem 0}}input{{font:inherit;padding:.4rem .6rem;width:100%;box-sizing:border-box}}button{{font:inherit;padding:.5rem 1.2rem}}code{{background:#f2f2f2;padding:.1rem .3rem}}.problem{{color:#a30000}}</style>\
         </head><body><h1>{title}</h1>{body}</body></html>",
        title = escape_html(title),
    )
}

async fn serve(
    client: Client,
    args: ServeArgs,
    service_stop: Option<ShutdownFuture>,
) -> Result<()> {
    let default_project = match &args.project {
        Some(path) => {
            if !path.is_dir() {
                bail!("--project {} is not a directory here", path.display());
            }
            Some(agentdocker_host::project::discover(path))
        }
        None => None,
    };
    if let Response::Error { message, .. } = client.call(&Request::Ping).await? {
        bail!("the daemon is not answering: {message}");
    }
    let allowlist = net::Allowlist::parse(&args.allow_from, &args.client_ip_header())?;
    if let Some(list) = &allowlist {
        // Fail before opening a tunnel when the explicitly selected preset
        // cannot establish its initial admission list.
        list.refresh_openai().await?;
    }
    let listener = TcpListener::bind(&args.bind)
        .await
        .with_context(|| format!("cannot listen on {}", args.bind))?;
    let local = listener.local_addr()?;
    if !local.ip().is_loopback() {
        bail!(
            "the connector listens on loopback only; the tunnel in front of it is what is public"
        );
    }
    // Whatever can fail without the network fails before a tunnel opens.
    let authorize = args
        .authorize_url
        .as_deref()
        .map(authorize_url)
        .transpose()?;
    let home = agentdocker_host::dirs::home();
    let _owner = claim_home(&home)?;
    let path = state_path();
    // Under the state's lock, and made if there was none: from here on a
    // missing state file is a fault the connector refuses on, never an
    // empty store.
    let store = StateFile::at(&path)
        .initialize()
        .with_context(|| format!("cannot open the connector state at {}", path.display()))?;
    // A connector killed before it could clear its Funnel left it
    // publishing a loopback port nothing serves; clear it first.
    clear_stale_funnel(&home, args.tailscale.as_deref()).await?;
    // The tunnel next, so the public name is known before anything is
    // said or written; it dies with this process and this process with it.
    let mut tunnel = match args.tunnel.as_deref() {
        Some("tailscale") => {
            let binary = tunnel::find_tailscale(args.tailscale.as_deref())?;
            Some(tunnel::funnel_tailscale(&binary, local.port(), args.tunnel_port, &home).await?)
        }
        Some("cloudflared") => {
            let binary = tunnel::find_cloudflared(args.cloudflared.as_deref())?;
            let checked = args.public_url.as_deref().map(public_url).transpose()?;
            Some(
                tunnel::spawn_cloudflared(
                    &binary,
                    local.port(),
                    args.tunnel_name.as_deref(),
                    checked.as_deref(),
                )
                .await?,
            )
        }
        Some(other) => bail!("unknown tunnel `{other}`"),
        None => None,
    };
    let public = match (&tunnel, &args.public_url) {
        (Some(tunnel), _) => tunnel.public_url.clone(),
        (None, Some(url)) => public_url(url)?,
        (None, None) => bail!(
            "--public-url is required without --tunnel: the HTTPS address your tunnel publishes this connector at"
        ),
    };
    let prefixes = allowlist.as_ref().map(net::Allowlist::len).unwrap_or(0);
    let pairing = oauth::pairing_code();
    let pid = std::process::id();
    let serving = service::Serving {
        pid,
        public_url: public.clone(),
        authorize_url: authorize.clone(),
        bind: local.to_string(),
        default_project: default_project.as_ref().map(|p| p.root.clone()),
        pairing_code: pairing.clone(),
        started_at: Utc::now(),
        // The tunnel's own birth, read now that it is ours, so a later
        // process given its pid is never taken for it.
        tunnel: tunnel.as_ref().map(|t| service::TunnelStatus {
            provider: t.provider.to_owned(),
            pid: t.pid(),
            name: t.name.clone(),
            started_at: t.pid().and_then(agentdocker_host::procinfo::start_time),
        }),
        allowlist_prefixes: prefixes,
        process_started_at: agentdocker_host::procinfo::start_time(pid),
    };
    let connector = Arc::new(
        Connector::new(
            client,
            public.clone(),
            default_project.clone(),
            args.allow_callbacks.clone(),
            pairing.clone(),
            store,
            Some(path),
        )
        .with_authorize_url(authorize.clone())
        .with_allowlist(allowlist)
        .with_client_ip_header(&args.client_ip_header())
        .with_status(home.clone(), serving),
    );
    // A service's stderr is a log file: the code is shown where only the
    // person reads it, never written there.
    let shown = if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        format!("{pairing}   (typed on the consent page; each code works once)")
    } else {
        "shown by `agentdocker connector status` and the desktop's Tools screen".to_owned()
    };
    eprintln!(
        "AgentDocker connector{}\n  listening on http://{local}, published as {public}{}\n  MCP URL to add as a custom connector: {public}/mcp{}\n  pairing code: {shown}\n  admitted addresses: {}\n  Claude:  Settings › Connectors › Add custom connector › paste the URL › Connect\n  ChatGPT: Settings › Connectors › Advanced › Developer mode › Create › paste the URL, OAuth{}",
        match &default_project {
            Some(p) => format!(
                ", proposing project {} ({}) at consent",
                p.name(),
                p.root.display()
            ),
            None => ", every project on this machine (chosen at consent)".to_owned(),
        },
        match &tunnel {
            Some(t) => match t.pid() {
                Some(pid) => format!(" by {} (pid {pid})", t.provider),
                None => format!(" by {} funnel", t.provider),
            },
            None => String::new(),
        },
        match &authorize {
            Some(url) => format!("\n  consent page (the browser's address): {url}/authorize"),
            None => String::new(),
        },
        if prefixes == 0 {
            "any (no --allow-from)".to_owned()
        } else {
            format!("{prefixes} prefixes (--allow-from)")
        },
        if tunnel.is_none() {
            format!("\n  Tunnel example: cloudflared tunnel --url http://{local}")
        } else {
            String::new()
        }
    );
    let limit = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    let mut shutdown = shutdown_signal();
    let mut service_stop = service_stop.unwrap_or_else(|| Box::pin(std::future::pending()));
    let mut tunnel_check = tokio::time::interval(std::time::Duration::from_secs(2));
    let refresh = refresh_allowlist(&connector);
    tokio::pin!(refresh);
    let outcome = loop {
        tokio::select! {
            accepted = listener.accept() => {
                let stream = match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => {
                        // One refused connection (descriptors exhausted, a
                        // reset) is not a reason to stop serving the rest.
                        eprintln!("agentdocker connector: accept failed: {error}");
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        continue;
                    }
                };
                // Full, the connection is closed now rather than waited
                // on: waiting here would stall shutdown and the tunnel check.
                let Ok(permit) = limit.clone().try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let connector = connector.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let (read, mut write) = stream.into_split();
                    let mut reader = BufReader::new(read);
                    let response = match http::read_request(&mut reader).await {
                        Ok(request) => connector.handle(request).await,
                        Err(http::HttpError::Closed | http::HttpError::Timeout) => return,
                        Err(http::HttpError::Bad(status, why)) => HttpResponse::text(status, why),
                        Err(http::HttpError::Io(_)) => return,
                    };
                    // A reader that never drains the reply does not keep the
                    // connection's place.
                    let _ = tokio::time::timeout(http::READ_DEADLINE, async {
                        let _ = connector.write_response(&mut write, &response).await;
                        let _ = write.shutdown().await;
                    })
                    .await;
                });
            }
            _ = tunnel_check.tick() => {
                if let Some(t) = tunnel.as_mut()
                    && let Some(status) = t.exited()
                {
                    break Err(anyhow::anyhow!(
                        "the tunnel exited ({status}); the connector stops with it"
                    ));
                }
            }
            _ = &mut refresh => unreachable!("allowlist refresh loop does not terminate"),
            _ = &mut shutdown => {
                eprintln!("agentdocker connector: stopping");
                break Ok(());
            }
            _ = &mut service_stop => {
                eprintln!("agentdocker connector: stopping the owned login service");
                break Ok(());
            }
        }
    };
    // The record goes only once the tunnel is down: a Funnel that could not
    // be cleared stays in serve.json for the next start to check and clear.
    let stopped = match tunnel.as_mut() {
        Some(t) => t.stop().await,
        None => Ok(()),
    };
    match stopped {
        Ok(()) => service::clear_status(&home, pid),
        Err(error) => eprintln!(
            "agentdocker connector: could not clear the tunnel ({error}); {} keeps its record for the next start",
            agentdocker_host::connector::status_path(&home).display()
        ),
    }
    outcome
}

/// One connector serves from a home at a time, for as long as it runs: its
/// OAuth state, its status file and its Funnel record are single files, and
/// a second connector would write over the first's.
fn claim_home(home: &Path) -> Result<agentdocker_host::lock::Lock> {
    let dir = home.join(agentdocker_core::paths::CONNECTOR_DIR);
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let lock = agentdocker_host::lock::try_exclusive(&agentdocker_host::connector::lock_path(home))
        .with_context(|| format!("cannot lock {}", dir.display()))?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "a connector already serves from {}; `agentdocker connector status` says which, and it stops before another starts",
                home.display()
            )
        })?;
    // Who holds it, for `connector status` while the tunnel opens: a hint
    // beside the lock, never its authority, so a failure decides nothing.
    #[cfg(unix)]
    if let Err(error) = agentdocker_host::presence::publish(&lock) {
        eprintln!("agentdocker connector: could not record this process as the connector: {error}");
    }
    Ok(lock)
}

/// The Funnel a connector that is gone left recorded. A live connector's
/// is its own business.
fn stale_funnel(home: &Path) -> Option<agentdocker_host::connector::FunnelRecord> {
    agentdocker_host::connector::read_funnel(home).filter(|record| !record.alive())
}

/// Clear the Funnel a stopped connector recorded, when tailscaled still
/// points it at that connector's own address. One pointed elsewhere now is
/// somebody else's and is left alone. One that cannot be checked or
/// cleared stops this start and keeps its record, so it is never forgotten
/// while it may still be open.
pub(crate) async fn clear_stale_funnel(home: &Path, explicit: Option<&Path>) -> Result<()> {
    let Some(record) = stale_funnel(home) else {
        return Ok(());
    };
    let (port, target) = (record.https_port, record.target.clone());
    let unconfirmed = |why: String| {
        anyhow::anyhow!(
            "a stopped connector left a Tailscale Funnel on port {port} for {target}, and {why}; check `tailscale serve status`, clear it with `tailscale funnel --https={port} off` if it still serves {target}, then remove {} and start again",
            agentdocker_host::connector::funnel_path(home).display()
        )
    };
    let binary = tunnel::find_tailscale(explicit).map_err(|error| {
        unconfirmed(format!("tailscale cannot be found to check it ({error:#})"))
    })?;
    match tunnel::funnel_target_now(&binary, port).await {
        Ok(now) if now.as_deref() == Some(target.as_str()) => {
            eprintln!(
                "agentdocker connector: clearing the Funnel on port {port} a stopped connector left"
            );
            tunnel::clear_funnel(&binary, port)
                .await
                .map_err(|error| unconfirmed(format!("clearing it failed ({error})")))?;
        }
        Ok(_) => eprintln!(
            "agentdocker connector: the Funnel on port {port} no longer serves the stopped connector's {target}; left as it is"
        ),
        Err(error) => return Err(unconfirmed(format!("it cannot be read ({error})"))),
    }
    agentdocker_host::connector::clear_funnel(home, record.pid);
    Ok(())
}

/// Clear any recorded Tailscale Funnel after `connector uninstall` stops the
/// service (or left behind by a crashed connector). On `--dry-run`, prints the
/// check without touching tailscaled or disk. A Funnel whose process is still
/// alive after the bounded exit wait (e.g. a separate foreground `connector
/// serve`) is left untouched and reported.
pub(crate) async fn teardown_funnel_after_uninstall(
    home: &Path,
    explicit: Option<&Path>,
    dry_run: bool,
) -> Result<()> {
    if let Some(record) = agentdocker_host::connector::read_funnel(home) {
        if dry_run {
            println!(
                "# would check Tailscale Funnel on port {} (target {}) and clear if still serving it, then remove {}",
                record.https_port,
                record.target,
                agentdocker_host::connector::funnel_path(home).display()
            );
            return Ok(());
        }
        // A service process stopped by bootout/systemctl may take a moment to
        // finish its own graceful teardown and exit.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while agentdocker_host::connector::read_funnel(home).is_some_and(|r| r.alive())
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        if let Some(still) = agentdocker_host::connector::read_funnel(home) {
            if still.alive() {
                eprintln!(
                    "agentdocker connector: a live connector (pid {}) still owns the Tailscale Funnel on port {}; leaving its Funnel and {} untouched",
                    still.pid,
                    still.https_port,
                    agentdocker_host::connector::funnel_path(home).display()
                );
            } else {
                clear_stale_funnel(home, explicit).await?;
            }
        }
    }
    if !dry_run
        && let Some(serving) = agentdocker_host::connector::read_status(home)
        && !serving.alive()
    {
        agentdocker_host::connector::clear_status(home, serving.pid);
    }
    Ok(())
}

/// Polled beside HTTP acceptance, rather than detached: shutdown drops the
/// loop, so an in-flight bounded fetch cannot later rewrite the status file.
async fn refresh_allowlist<B: Backend + Clone + Send + Sync + 'static>(connector: &Connector<B>) {
    let Some(list) = connector
        .allowlist
        .as_ref()
        .filter(|list| list.auto_refresh())
    else {
        return std::future::pending().await;
    };
    loop {
        // Sleep after each attempt: one request at a time, no catch-up burst
        // after sleep/wake, and no immediate retry loop during an outage.
        tokio::time::sleep(net::REFRESH_INTERVAL).await;
        match list.refresh_openai().await {
            Ok(()) => {
                let prefixes = list.len();
                connector.publish_status(|serving| serving.allowlist_prefixes = prefixes);
            }
            Err(error) => eprintln!(
                "agentdocker connector: OpenAI egress refresh failed; keeping last valid list: {error:#}"
            ),
        }
    }
}

/// Ctrl-C, or the SIGTERM a service manager sends.
fn shutdown_signal() -> ShutdownFuture {
    Box::pin(async {
        #[cfg(unix)]
        {
            let mut term =
                match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                    Ok(term) => term,
                    Err(_) => {
                        let _ = tokio::signal::ctrl_c().await;
                        return;
                    }
                };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    })
}

/// What is serving here, from the status file and the process table.
/// `connector status` on macOS and Linux: where the connector stands
/// ([`agentdocker_host::connector::state`]), said as what its files show.
#[cfg(unix)]
async fn status(client: &Client) -> Result<()> {
    use agentdocker_host::connector::{ConnectorState, Evidence};
    let home = agentdocker_host::dirs::home();
    match agentdocker_host::connector::state(&home) {
        ConnectorState::Absent => {
            eprintln!(
                "no connector is serving here; `agentdocker connector serve` or `connector install`"
            );
            Ok(())
        }
        ConnectorState::Starting { pid, from } => {
            match from {
                Evidence::Owner => eprintln!(
                    "The recorded connector process (pid {pid}) is alive; no serving status from it has been published or confirmed."
                ),
                Evidence::Funnel => eprintln!(
                    "The connector process that recorded a Funnel (pid {pid}) is alive; no serving status from it has been published or confirmed."
                ),
            }
            Ok(())
        }
        ConnectorState::Serving(serving) => print_serving(client, &serving).await,
        ConnectorState::Stopped { last, tunnel_left } => {
            match &last {
                Some(serving) => eprintln!(
                    "the connector that started {} (pid {}) is not running; its last address was {}",
                    crate::format::ago(serving.started_at),
                    serving.pid,
                    serving.public_url
                ),
                None => eprintln!("no connector is running here"),
            }
            for line in tunnel_left_lines(&tunnel_left) {
                eprintln!("{line}");
            }
            Ok(())
        }
        ConnectorState::Unknown { why, last } => {
            eprintln!("whether a connector runs here cannot be told ({why})");
            if let Some(serving) = last {
                eprintln!(
                    "  its last recorded address was {} (pid {})",
                    serving.public_url, serving.pid
                );
            }
            Ok(())
        }
    }
}

/// What a stopped connector may have left open, in words that claim no more
/// than its records show.
#[cfg(unix)]
fn tunnel_left_lines(left: &agentdocker_host::connector::TunnelLeft) -> Vec<String> {
    use agentdocker_host::connector::TunnelProcess;
    let mut lines = Vec::new();
    if let Some(funnel) = &left.funnel {
        let (port, target, pid) = (funnel.https_port, &funnel.target, funnel.pid);
        lines.push(format!(
            "  A Tailscale Funnel was recorded for port {port} and target {target} (set or attempted), and may still publish it. The next start checks and clears it only while no process runs under its recorded pid ({pid}), and only if port {port} still points at {target}. To clear it yourself, check `tailscale serve status` first, and run `tailscale funnel --https={port} off` only if port {port} still points at {target}."
        ));
    }
    match &left.process {
        TunnelProcess::None => {}
        TunnelProcess::Live { provider, pid } => {
            lines.push(format!(
                "  {provider} (pid {pid}), its tunnel, is still running"
            ));
        }
        TunnelProcess::Unknown { provider, pid, why } => lines.push(format!(
            "  {provider} (pid {pid}), its tunnel: whether it still runs cannot be told ({why})"
        )),
    }
    lines
}

#[cfg(windows)]
async fn status(client: &Client) -> Result<()> {
    let home = agentdocker_host::dirs::home();
    let Some(serving) = service::read_status(&home) else {
        eprintln!(
            "no connector is serving here (no status file); `agentdocker connector serve` or `connector install`"
        );
        return Ok(());
    };
    let alive = agentdocker_host::procinfo::alive(serving.pid);
    if !alive {
        eprintln!(
            "the connector that started {} (pid {}) is not running; its last address was {}",
            crate::format::ago(serving.started_at),
            serving.pid,
            serving.public_url
        );
        return Ok(());
    }
    print_serving(client, &serving).await
}

/// A serving connector's lines, and how many of its consents are live.
async fn print_serving(client: &Client, serving: &service::Serving) -> Result<()> {
    println!(
        "serving since {} (pid {})",
        crate::format::ago(serving.started_at),
        serving.pid
    );
    println!(
        "  project:      {}",
        match &serving.default_project {
            Some(p) => format!(
                "{} proposed; any project on this machine at consent",
                p.display()
            ),
            None => "chosen at consent, any project on this machine".to_owned(),
        }
    );
    println!("  MCP URL:      {}/mcp", serving.public_url);
    if let Some(url) = &serving.authorize_url {
        println!(
            "  consent at:   {url}/authorize (the browser's address; the rest stays on the MCP URL's host)"
        );
    }
    println!("  listening on: http://{}", serving.bind);
    println!("  pairing code: {}", serving.pairing_code);
    match &serving.tunnel {
        Some(t) => println!(
            "  tunnel:       {}{}{}",
            t.provider,
            t.name
                .as_deref()
                .map(|n| format!(" `{n}`"))
                .unwrap_or_default(),
            t.pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default()
        ),
        None => println!("  tunnel:       yours, in front of the listening address"),
    }
    println!(
        "  admitted:     {}",
        if serving.allowlist_prefixes == 0 {
            "any address".to_owned()
        } else {
            format!("{} prefixes", serving.allowlist_prefixes)
        }
    );
    let store = load_store(&state_path())?;
    let mut active = 0;
    for grant in store.grants.values().filter(|g| g.active()) {
        if let Ok(Response::Agent { agent }) = client
            .call(&Request::Inspect {
                agent: grant.agent_id.clone(),
            })
            .await
            && agent.status.is_live()
        {
            active += 1;
        }
    }
    println!(
        "  connector agents: {active} live of {} consents (`connector grants`)",
        store.grants.len()
    );
    Ok(())
}

async fn grants(client: &Client) -> Result<()> {
    let store = load_store(&state_path())?;
    if store.grants.is_empty() {
        eprintln!("no agent has connected through this connector");
        return Ok(());
    }
    let mut rows = Vec::new();
    for (id, grant) in &store.grants {
        let status = if !grant.active() {
            "revoked".to_owned()
        } else {
            match client
                .call(&Request::Inspect {
                    agent: grant.agent_id.clone(),
                })
                .await
            {
                Ok(Response::Agent { agent }) if agent.status.is_live() => "active".to_owned(),
                Ok(Response::Agent { agent }) => format!("agent {}", agent.status),
                _ => "agent unknown to the daemon".to_owned(),
            }
        };
        rows.push(vec![
            grant.agent_name.clone(),
            grant.runtime.clone(),
            grant.vendor.label().to_owned(),
            grant.project.display().to_string(),
            crate::format::ago(grant.created_at),
            grant
                .last_used_at
                .map(crate::format::ago)
                .unwrap_or_else(|| "never".to_owned()),
            status,
            grant.clients_seen.len().to_string(),
            id[..8].to_owned(),
        ]);
    }
    crate::format::table(
        &[
            "AGENT",
            "RUNTIME",
            "VENDOR",
            "PROJECT",
            "CONNECTED",
            "LAST USED",
            "STATUS",
            "CLIENTS",
            "GRANT",
        ],
        &rows,
    );
    let seen = clients_seen_lines(&store, Utc::now());
    if !seen.is_empty() {
        println!();
        for line in seen {
            println!("{line}");
        }
    }
    Ok(())
}

/// What each grant's clients said about their software, most recent
/// first, for `connector grants`. Every client of an account presents the
/// same grant, so these are the only sign of which one called, and each
/// is the client's own word.
fn clients_seen_lines(store: &Store, now: chrono::DateTime<Utc>) -> Vec<String> {
    let mut lines = Vec::new();
    for (id, grant) in &store.grants {
        if grant.clients_seen.is_empty() {
            continue;
        }
        if lines.is_empty() {
            lines.push(
                "Clients seen, as each described its own software (one grant serves every client of the account; none is verified):"
                    .to_owned(),
            );
        }
        lines.push(format!("  {} (grant {})", grant.agent_name, &id[..8]));
        let mut seen: Vec<&clients::Seen> = grant.clients_seen.iter().collect();
        seen.sort_by_key(|s| std::cmp::Reverse(s.last_seen));
        for client in seen {
            let secs = (now - client.last_seen).num_seconds().max(0);
            lines.push(format!(
                "    {} ago  {}",
                crate::format::span_secs(secs.unsigned_abs()),
                client.fingerprint.describe()
            ));
        }
    }
    lines
}

/// End a connector agent's access, then its record in the daemon, and say
/// what each half came to. Access first, under the state file's lock and
/// from the file as it is now, published durably before it is said: every
/// request that begins after this returns is refused, whether or not the
/// daemon is told. Then the daemon is asked to finish the agent, and its
/// answer keeps its class in the exit status. Run again on a grant already
/// revoked, it keeps the moment it was revoked and asks the daemon again.
async fn revoke(client: &Client, reference: &str) -> Result<()> {
    let file = StateFile::at(&state_path());
    let named = reference.to_owned();
    let revoked = tokio::task::spawn_blocking(move || file.revoke(&named, Utc::now()))
        .await
        .context("the revocation did not finish")??;
    let who = format!("{} ({})", revoked.agent_name, revoked.agent_id);
    if revoked.already {
        eprintln!(
            "{who}: access was already revoked at {}",
            revoked
                .at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        );
    } else {
        eprintln!("{who}: access revoked");
    }
    let deregister = client
        .call_raw(&Request::Deregister {
            agent: revoked.agent_id.clone(),
        })
        .await;
    // The daemon refuses to finish an agent that is already over: ask
    // whether that is why.
    let inspect = match &deregister {
        Ok(Response::Error {
            code: ErrorCode::Invalid,
            ..
        }) => Some(
            client
                .call_raw(&Request::Inspect {
                    agent: revoked.agent_id.clone(),
                })
                .await,
        ),
        _ => None,
    };
    let done = daemon_half(&who, deregister, inspect)?;
    eprintln!("{who}: {done}");
    Ok(())
}

/// What the daemon's half of a revoke came to, from its answer to
/// `deregister` and, when that was `invalid`, to `inspect`. Done is the
/// agent finished now, already over, or unknown to the daemon. Anything
/// else is an error that says access is revoked and what the daemon did
/// not do, carrying the daemon's refusal (so the exit status is its
/// class) or, when the answer was lost or made no sense, nothing more:
/// deregistration unconfirmed.
fn daemon_half(
    who: &str,
    deregister: Result<Response>,
    inspect: Option<Result<Response>>,
) -> Result<&'static str> {
    let refused = |code, message, details| {
        anyhow::Error::new(crate::client::RemoteError {
            code,
            message,
            details,
        })
        .context(format!(
            "{who}: access revoked; the daemon did not finish the agent"
        ))
    };
    match deregister {
        Ok(Response::Agent { .. } | Response::Ok) => Ok("the agent is marked finished"),
        Ok(Response::Error {
            code: ErrorCode::NotFound,
            ..
        }) => Ok("the daemon holds no record of the agent; nothing is left to finish"),
        Ok(Response::Error {
            code: ErrorCode::Invalid,
            message,
            details,
        }) => match inspect {
            Some(Ok(Response::Agent { agent })) if !agent.status.is_live() => {
                Ok("the agent had already finished")
            }
            Some(Ok(Response::Error {
                code: ErrorCode::NotFound,
                ..
            })) => Ok("the daemon holds no record of the agent; nothing is left to finish"),
            _ => Err(refused(ErrorCode::Invalid, message, details)),
        },
        Ok(Response::Error {
            code,
            message,
            details,
        }) => Err(refused(code, message, details)),
        Ok(other) => Err(anyhow!(
            "{who}: access revoked; deregistration unconfirmed: the daemon answered {other:?}"
        )),
        Err(error) => {
            Err(error.context(format!("{who}: access revoked; deregistration unconfirmed")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::mock::Mock;
    use crate::mcp::REMOTE_TOOLS;
    use agentdocker_core::{AgentRecord, AgentStatus};
    use std::sync::atomic::Ordering;

    /// The mock behind an `Arc`, so the connector can clone its backend
    /// for each connector agent's MCP server; `down` makes every call fail
    /// the way a stopped daemon's socket does.
    #[derive(Clone)]
    struct Shared(Arc<Mock>, Arc<std::sync::atomic::AtomicBool>);

    impl Backend for Shared {
        async fn record_emission(
            &self,
            agent: &str,
            emission: agentdocker_core::usage::emission::Emission,
        ) {
            let _ = self
                .0
                .call(Request::RecordEmission {
                    agent: agent.to_owned(),
                    emission,
                })
                .await;
        }

        fn call(&self, request: Request) -> impl std::future::Future<Output = Result<Response>> {
            let inner = self.0.clone();
            let down = self.1.load(Ordering::Relaxed);
            async move {
                if down {
                    anyhow::bail!("connection refused");
                }
                inner.call(request).await
            }
        }
    }

    fn live_agent(name: &str) -> Response {
        let mut agent = AgentRecord::new(
            AgentSpec {
                name: name.into(),
                runtime: "claude-browser".into(),
                ..AgentSpec::default()
            },
            false,
            Utc::now(),
        );
        agent.status = AgentStatus::Running;
        Response::Agent { agent }
    }

    fn connector(responses: Vec<Response>) -> (Connector<Shared>, Arc<Mock>) {
        let (connector, mock, _) = connector_with_switch(responses);
        (connector, mock)
    }

    fn connector_with_switch(
        responses: Vec<Response>,
    ) -> (
        Connector<Shared>,
        Arc<Mock>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let mock = Arc::new(Mock::with(responses));
        let down = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let connector = Connector::new(
            Shared(mock.clone(), down.clone()),
            "https://x.trycloudflare.com".into(),
            Some(agentdocker_core::ProjectRef {
                root: "/p/orchard".into(),
                worktree: None,
                fingerprint: None,
                source: agentdocker_core::ProjectSource::Directory,
            }),
            vec![],
            "ABCD-EFGH".into(),
            Store::default(),
            None,
        );
        (connector, mock, down)
    }

    /// The ticket a consent page past the code carries.
    fn ticket_in(page: &HttpResponse) -> String {
        String::from_utf8_lossy(&page.body)
            .split("name=\"consent_ticket\" value=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("a page past the code carries its ticket")
            .to_owned()
    }

    /// A consent as the person's browser makes it: the pairing code, then,
    /// under the ticket that page carries, `choice`. The second page's
    /// project list is answered here and its request forgotten, so a
    /// test's script and record stay about what it tests.
    async fn consented(connector: &Connector<Shared>, request: &str, choice: &str) -> HttpResponse {
        let mock = &connector.backend.0;
        mock.responses.lock().unwrap().push_front(Response::Agents {
            agents: vec![],
            aliases: Default::default(),
        });
        let before = mock.requests().len();
        let code = connector.pairing_code();
        let page = connector
            .handle(post(
                "/authorize",
                "application/x-www-form-urlencoded",
                &format!("{request}&pairing_code={code}"),
                None,
            ))
            .await;
        assert_eq!(page.status, 200, "{}", String::from_utf8_lossy(&page.body));
        mock.requests.lock().unwrap().truncate(before);
        let ticket = ticket_in(&page);
        let choice = if choice.is_empty() {
            String::new()
        } else {
            format!("&{choice}")
        };
        connector
            .handle(post(
                "/authorize",
                "application/x-www-form-urlencoded",
                &format!("{request}&consent_ticket={ticket}{choice}"),
                None,
            ))
            .await
    }

    /// Consent and redeem a code for a generated name, as a vendor would,
    /// and return the access token.
    async fn connected(connector: &Connector<Shared>, callback: &str) -> String {
        connected_tokens(connector, callback).await["access_token"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// Both tokens of a fresh consent, as the token endpoint answered.
    async fn connected_tokens(connector: &Connector<Shared>, callback: &str) -> Value {
        let registered = json_body(
            &connector
                .handle(post(
                    "/register",
                    "application/json",
                    &format!(r#"{{"redirect_uris":["{callback}"]}}"#),
                    None,
                ))
                .await,
        );
        let client_id = registered["client_id"].as_str().unwrap().to_owned();
        let verifier = "v".repeat(60);
        let consent = consented(
            connector,
            &format!(
                "response_type=code&client_id={client_id}&code_challenge={}&code_challenge_method=S256",
                oauth::s256(&verifier)
            ),
            "",
        )
        .await;
        assert_eq!(
            consent.status,
            302,
            "{}",
            String::from_utf8_lossy(&consent.body)
        );
        let location = consent
            .headers
            .iter()
            .find(|(n, _)| n == "Location")
            .unwrap()
            .1
            .clone();
        let code = location.split("code=").nth(1).unwrap().to_owned();
        json_body(
            &connector
                .handle(post(
                    "/token",
                    "application/x-www-form-urlencoded",
                    &format!("grant_type=authorization_code&code={code}&code_verifier={verifier}"),
                    None,
                ))
                .await,
        )
    }

    #[tokio::test]
    async fn browser_emission_counts_only_flushed_authenticated_mcp_bodies() {
        let registered = live_agent("browser-byte-fixture");
        let Response::Agent { agent } = &registered else {
            unreachable!()
        };
        let expected_agent = agent.id.to_string();
        let (connector, mock) = connector(vec![registered.clone(), registered]);
        let access = connected(&connector, "https://claude.ai/api/mcp/auth_callback").await;
        let request = post(
            "/mcp",
            "application/json",
            r#"{"jsonrpc":"2.0","id":"é界🙂","method":"ping","emission_agent":"forged"}"#,
            Some(&access),
        );
        let response = connector.handle(request).await;
        assert_eq!(response.status, 200);
        assert_eq!(
            response.emission_agent.as_deref(),
            Some(expected_agent.as_str())
        );
        assert!(
            !mock
                .requests()
                .iter()
                .any(|r| matches!(r, Request::RecordEmission { .. }))
        );
        let mut wire = Vec::new();
        connector
            .write_response(&mut wire, &response)
            .await
            .unwrap();
        assert!(wire.ends_with(&response.body));
        assert!(!String::from_utf8_lossy(&wire).contains("emission_agent"));
        let (mut broken, peer) = tokio::io::duplex(1);
        drop(peer);
        assert!(
            connector
                .write_response(&mut broken, &response)
                .await
                .is_err()
        );
        let unauthorized = connector
            .handle(post("/mcp", "application/json", "{}", None))
            .await;
        assert_eq!(unauthorized.status, 401);
        assert!(unauthorized.emission_agent.is_none());
        connector
            .write_response(&mut Vec::new(), &unauthorized)
            .await
            .unwrap();
        let credential_response = HttpResponse::json(200, &json!({"access_token":"fixture-only"}));
        connector
            .write_response(&mut Vec::new(), &credential_response)
            .await
            .unwrap();
        let requests = mock.requests();
        let emissions: Vec<_> = requests
            .iter()
            .filter_map(|r| match r {
                Request::RecordEmission { agent, emission } => Some((agent, emission)),
                _ => None,
            })
            .collect();
        assert_eq!(emissions.len(), 1);
        assert_eq!(emissions[0].0, &expected_agent);
        assert_eq!(
            emissions[0].1.channel,
            agentdocker_core::usage::emission::Channel::BrowserMcp
        );
        assert_eq!(emissions[0].1.bytes, response.body.len() as u64);
    }

    /// A daemon that is not answering is a `503` and nothing more: the
    /// grant stands, and the same token works once the daemon is back.
    #[tokio::test]
    async fn a_silent_daemon_does_not_end_a_grant() {
        let (connector, mock, down) = connector_with_switch(vec![
            live_agent("b"), // Register
            live_agent("b"), // Inspect, once the daemon is back
        ]);
        let access = connected(&connector, "https://claude.ai/api/mcp/auth_callback").await;
        down.store(true, Ordering::Relaxed);
        let outage = connector
            .handle(post(
                "/mcp",
                "application/json",
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
                Some(&access),
            ))
            .await;
        assert_eq!(outage.status, 503);
        assert!(
            outage
                .headers
                .iter()
                .any(|(n, v)| n == "Retry-After" && v == "5")
        );
        assert_eq!(json_body(&outage)["error"], "daemon_unavailable");
        down.store(false, Ordering::Relaxed);
        let back = connector
            .handle(post(
                "/mcp",
                "application/json",
                r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
                Some(&access),
            ))
            .await;
        assert_eq!(back.status, 200, "{}", String::from_utf8_lossy(&back.body));
        assert!(
            !mock
                .requests()
                .iter()
                .any(|r| matches!(r, Request::Heartbeat { .. })),
            "a ping is answered, but it is nobody using the agent"
        );
    }

    fn get(path: &str) -> HttpRequest {
        HttpRequest {
            method: "GET".into(),
            target: path.into(),
            headers: vec![],
            body: vec![],
        }
    }

    fn post(path: &str, content_type: &str, body: &str, bearer: Option<&str>) -> HttpRequest {
        let mut headers = vec![("content-type".to_owned(), content_type.to_owned())];
        if let Some(token) = bearer {
            headers.push(("authorization".to_owned(), format!("Bearer {token}")));
        }
        HttpRequest {
            method: "POST".into(),
            target: path.into(),
            headers,
            body: body.as_bytes().to_vec(),
        }
    }

    fn json_body(response: &HttpResponse) -> Value {
        serde_json::from_slice(&response.body).unwrap()
    }

    #[tokio::test]
    async fn metadata_names_this_server_and_its_one_scope() {
        let (connector, _) = connector(vec![]);
        let resource = json_body(
            &connector
                .handle(get("/.well-known/oauth-protected-resource"))
                .await,
        );
        assert_eq!(resource["resource"], "https://x.trycloudflare.com/mcp");
        assert_eq!(
            resource["authorization_servers"][0],
            "https://x.trycloudflare.com"
        );
        let server = json_body(
            &connector
                .handle(get("/.well-known/oauth-authorization-server"))
                .await,
        );
        assert_eq!(server["issuer"], "https://x.trycloudflare.com");
        assert_eq!(
            server["authorization_endpoint"], "https://x.trycloudflare.com/authorize",
            "without --authorize-url every endpoint shares the public host"
        );
        assert_eq!(
            server["token_endpoint"],
            "https://x.trycloudflare.com/token"
        );
        assert_eq!(
            server["registration_endpoint"],
            "https://x.trycloudflare.com/register"
        );
        assert_eq!(server["code_challenge_methods_supported"], json!(["S256"]));
        assert_eq!(
            server["token_endpoint_auth_methods_supported"],
            json!(["none"])
        );
        let unauthenticated = connector
            .handle(post("/mcp", "application/json", "{}", None))
            .await;
        assert_eq!(unauthenticated.status, 401);
        let challenge = unauthenticated
            .headers
            .iter()
            .find(|(n, _)| n == "WWW-Authenticate")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(challenge.contains(
            "resource_metadata=\"https://x.trycloudflare.com/.well-known/oauth-protected-resource\""
        ));
        assert_eq!(connector.handle(get("/mcp")).await.status, 405);
        assert_eq!(connector.handle(get("/nothing")).await.status, 404);
        let front = connector.handle(get("/")).await;
        assert!(String::from_utf8_lossy(&front.body).contains("https://x.trycloudflare.com/mcp"));
    }

    /// `--authorize-url` moves the one endpoint the person's browser opens
    /// and nothing the vendor's tunnel reaches: the issuer, the token and
    /// registration endpoints, the resource and the `iss` on every
    /// authorization response stay on the public URL.
    #[tokio::test]
    async fn an_authorize_url_moves_only_the_endpoint_the_browser_opens() {
        let (connector, _) = connector(vec![
            Response::error(ErrorCode::NotFound, "no such agent"), // Inspect: the typed name is free
        ]);
        let connector = connector.with_authorize_url(Some("http://127.0.0.1:8080".into()));
        let server = json_body(
            &connector
                .handle(get("/.well-known/oauth-authorization-server/mcp"))
                .await,
        );
        assert_eq!(
            server["authorization_endpoint"],
            "http://127.0.0.1:8080/authorize"
        );
        assert_eq!(server["issuer"], "https://x.trycloudflare.com");
        assert_eq!(
            server["token_endpoint"],
            "https://x.trycloudflare.com/token"
        );
        assert_eq!(
            server["registration_endpoint"],
            "https://x.trycloudflare.com/register"
        );
        let resource = json_body(
            &connector
                .handle(get("/.well-known/oauth-protected-resource/mcp"))
                .await,
        );
        assert_eq!(resource["resource"], "https://x.trycloudflare.com/mcp");
        assert_eq!(
            resource["authorization_servers"],
            json!(["https://x.trycloudflare.com"])
        );
        // The consent the browser makes at the moved endpoint still names
        // the public URL as its issuer (RFC 9207).
        let request = pending_request(&connector, "s3").await;
        let consent = consented(&connector, &request, "agent_name=claude-connector-split").await;
        assert_eq!(
            consent.status,
            302,
            "{}",
            String::from_utf8_lossy(&consent.body)
        );
        let location = consent
            .headers
            .iter()
            .find(|(n, _)| n == "Location")
            .map(|(_, v)| v.clone())
            .unwrap();
        assert!(
            location.ends_with("&state=s3&iss=https%3A%2F%2Fx.trycloudflare.com"),
            "the issuer is the public URL, not the browser's: {location}"
        );
    }

    /// Registration, consent with the pairing code, the code exchange
    /// and a first MCP call, in the order the vendor performs them; the
    /// daemon sees one registration and the messaging tools only.
    /// A registered client and an authorization request for it, as query
    /// pairs the consent pages post.
    async fn pending_request(connector: &Connector<Shared>, state: &str) -> String {
        let registered = json_body(
            &connector
                .handle(post(
                    "/register",
                    "application/json",
                    r#"{"redirect_uris":["https://claude.ai/api/mcp/auth_callback"]}"#,
                    None,
                ))
                .await,
        );
        let client_id = registered["client_id"].as_str().unwrap().to_owned();
        format!(
            "response_type=code&client_id={client_id}&code_challenge={}&code_challenge_method=S256&state={state}",
            oauth::s256(&"v".repeat(60))
        )
    }

    fn from(mut request: HttpRequest, address: &str) -> HttpRequest {
        request.headers.push((
            "x-forwarded-for".to_owned(),
            format!("198.51.100.9, {address}"),
        ));
        request
    }

    #[tokio::test]
    async fn wrong_codes_cost_their_source_and_wear_out_a_code_but_lock_nobody_out() {
        let (connector, mock) = connector(vec![]);
        let home = tempfile::TempDir::new().unwrap();
        let serving = service::Serving {
            pid: std::process::id(),
            public_url: "https://x.trycloudflare.com".into(),
            authorize_url: None,
            bind: "127.0.0.1:1".into(),
            default_project: None,
            pairing_code: "ABCD-EFGH".into(),
            started_at: Utc::now(),
            tunnel: None,
            allowlist_prefixes: 0,
            process_started_at: None,
        };
        let connector = connector
            .with_client_ip_header("x-forwarded-for")
            .with_status(home.path().to_path_buf(), serving);
        let request = pending_request(&connector, "s1").await;
        let code_from = |code: &str, address: &str| {
            from(
                post(
                    "/authorize",
                    "application/x-www-form-urlencoded",
                    &format!("{request}&pairing_code={code}"),
                    None,
                ),
                address,
            )
        };

        // One source: five wrong codes, then not even the right one.
        for _ in 0..SOURCE_STRIKES {
            assert_eq!(
                connector
                    .handle(code_from("ZZZZZ-ZZZZZ", "203.0.113.7"))
                    .await
                    .status,
                403
            );
        }
        assert_eq!(
            connector
                .handle(code_from("ABCD-EFGH", "203.0.113.7"))
                .await
                .status,
            429,
            "that source waits out its window"
        );
        // Another source is not held back by it, and the code is unchanged.
        mock.responses.lock().unwrap().push_back(Response::Agents {
            agents: vec![],
            aliases: Default::default(),
        });
        let chooser = connector
            .handle(code_from("ABCD-EFGH", "203.0.113.8"))
            .await;
        assert_eq!(
            chooser.status,
            200,
            "{}",
            String::from_utf8_lossy(&chooser.body)
        );

        // Spent, the code is replaced, and the status file says the new one.
        let replaced = connector.pairing_code();
        assert_ne!(replaced, "ABCD-EFGH");
        assert_eq!(
            service::read_status(home.path()).unwrap().pairing_code,
            replaced,
            "the person reads the code in force"
        );

        // Guesses from everywhere wear a code out: it is replaced, never
        // closed, so the person's next code still works.
        for n in 0..CODE_GUESSES {
            let status = connector
                .handle(code_from("ZZZZZ-ZZZZZ", &format!("192.0.2.{}", n + 1)))
                .await
                .status;
            assert_eq!(status, 403);
        }
        let fresh = connector.pairing_code();
        assert_ne!(fresh, replaced, "guessed at too often, the code changes");
        assert_eq!(
            service::read_status(home.path()).unwrap().pairing_code,
            fresh
        );
        assert_eq!(
            connector
                .handle(code_from(&replaced, "192.0.2.200"))
                .await
                .status,
            403,
            "the worn-out code opens nothing"
        );
        mock.responses.lock().unwrap().push_back(Response::Agents {
            agents: vec![],
            aliases: Default::default(),
        });
        assert_eq!(
            connector
                .handle(code_from(&fresh, "192.0.2.201"))
                .await
                .status,
            200,
            "nobody is locked out"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_right_code_typed_at_once_on_many_pages_opens_one() {
        let (connector, _mock) = connector(vec![]);
        let connector = Arc::new(connector.with_client_ip_header("x-forwarded-for"));
        let code = connector.pairing_code();
        let mut requests = Vec::new();
        for n in 0..8 {
            requests.push(pending_request(&connector, &format!("s{n}")).await);
        }
        // Every attempt is spawned first and held at the barrier, then all
        // are let go at once.
        let start = Arc::new(tokio::sync::Barrier::new(requests.len()));
        let attempts: Vec<_> = requests
            .into_iter()
            .map(|request| {
                let connector = connector.clone();
                let code = code.clone();
                let start = start.clone();
                tokio::spawn(async move {
                    start.wait().await;
                    connector
                        .handle(post(
                            "/authorize",
                            "application/x-www-form-urlencoded",
                            &format!("{request}&pairing_code={code}"),
                            None,
                        ))
                        .await
                        .status
                })
            })
            .collect();
        let mut opened = 0;
        for attempt in attempts {
            match attempt.await.unwrap() {
                200 => opened += 1,
                status => assert_eq!(status, 403),
            }
        }
        assert_eq!(opened, 1, "a code is spent by the first page it opens");
    }

    #[tokio::test]
    async fn with_no_trusted_header_nobody_is_struck_out() {
        let (connector, _mock) = connector(vec![]);
        let request = pending_request(&connector, "s1").await;
        let typed = |code: &str| {
            from(
                post(
                    "/authorize",
                    "application/x-www-form-urlencoded",
                    &format!("{request}&pairing_code={code}"),
                    None,
                ),
                "203.0.113.7",
            )
        };
        for _ in 0..SOURCE_STRIKES + 2 {
            assert_eq!(connector.handle(typed("ZZZZZ-ZZZZZ")).await.status, 403);
        }
        let code = connector.pairing_code();
        assert_eq!(
            connector.handle(typed(&code)).await.status,
            200,
            "a header the tunnel is not known to write is nobody's address"
        );
    }

    #[tokio::test]
    async fn a_ticket_that_lapses_while_its_page_is_checked_chooses_nothing() {
        let (connector, mock) = connector(vec![]);
        let request = pending_request(&connector, "s1").await;
        let code = connector.pairing_code();
        let chooser = connector
            .handle(post(
                "/authorize",
                "application/x-www-form-urlencoded",
                &format!("{request}&pairing_code={code}"),
                None,
            ))
            .await;
        assert_eq!(chooser.status, 200);
        let ticket = ticket_in(&chooser);
        let form = http::parse_query(&format!("{request}&consent_ticket={ticket}"));
        let pending = connector
            .store
            .lock()
            .unwrap()
            .begin_authorization(&form)
            .ok()
            .unwrap();
        // It held when the page came back; it lapses before it is spent.
        for held in connector.tickets.lock().unwrap().values_mut() {
            held.expires_at = Utc::now() - chrono::Duration::seconds(1);
        }
        mock.requests.lock().unwrap().clear();
        let lapsed = connector.choose(&form, &pending, &ticket).await;
        assert_eq!(
            lapsed.status,
            403,
            "{}",
            String::from_utf8_lossy(&lapsed.body)
        );
        assert!(
            connector.tickets.lock().unwrap().is_empty(),
            "a lapsed ticket is gone, not left to try again"
        );
    }

    #[tokio::test]
    async fn a_ticket_chooses_only_for_the_request_it_was_issued_on() {
        let (connector, _mock) = connector(vec![Response::Agents {
            agents: vec![],
            aliases: Default::default(),
        }]);
        let first = pending_request(&connector, "s1").await;
        let second = pending_request(&connector, "s2").await;
        let code = connector.pairing_code();
        let chooser = connector
            .handle(post(
                "/authorize",
                "application/x-www-form-urlencoded",
                &format!("{first}&pairing_code={code}"),
                None,
            ))
            .await;
        assert_eq!(chooser.status, 200);
        let ticket = ticket_in(&chooser);
        let elsewhere = connector
            .handle(post(
                "/authorize",
                "application/x-www-form-urlencoded",
                &format!("{second}&consent_ticket={ticket}"),
                None,
            ))
            .await;
        assert_eq!(
            elsewhere.status, 403,
            "another request's ticket chooses nothing"
        );
        let html = String::from_utf8_lossy(&elsewhere.body);
        assert!(
            html.contains("name=\"pairing_code\"") && !html.contains("/p/orchard"),
            "it asks for the code again and shows nothing more: {html}"
        );
        assert_eq!(
            connector
                .handle(post(
                    "/authorize",
                    "application/x-www-form-urlencoded",
                    &format!("{first}&consent_ticket={ticket}"),
                    None,
                ))
                .await
                .status,
            302,
            "its own request it still chooses for"
        );
    }

    /// A fake tailscale whose serve configuration points the Funnel on
    /// `port` at `proxy`, recording every command it is given; with
    /// `status_fails`, reading the configuration fails.
    #[cfg(unix)]
    fn fake_tailscale(dir: &Path, port: u16, proxy: &str, status_fails: bool) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.join("tailscale");
        let log = dir.join("calls.log");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\necho \"$*\" >> {log}\nif [ \"$1\" = serve ]; then {}; fi\nexit 0\n",
                if status_fails {
                    "echo broken >&2; exit 1".to_owned()
                } else {
                    format!(
                        "echo '{{\"Web\":{{\"mac.tail1.ts.net:{port}\":{{\"Handlers\":{{\"/\":{{\"Proxy\":\"{proxy}\"}}}}}}}}}}'"
                    )
                },
                log = log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    #[cfg(unix)]
    /// A stopped connector's Funnel is said as recorded, set or attempted,
    /// and clearing it by hand starts by checking where the port points.
    #[cfg(unix)]
    #[test]
    fn a_stopped_connectors_funnel_advice_checks_its_target_first() {
        use agentdocker_host::connector::{FunnelRecord, TunnelLeft, TunnelProcess};
        let left = TunnelLeft {
            funnel: Some(FunnelRecord {
                pid: 1,
                https_port: 8443,
                target: "127.0.0.1:9".into(),
                process_started_at: None,
            }),
            process: TunnelProcess::Live {
                provider: "cloudflared".into(),
                pid: 77,
            },
        };
        let lines = tunnel_left_lines(&left);
        assert!(
            lines[0].contains("recorded for port 8443 and target 127.0.0.1:9 (set or attempted)"),
            "{}",
            lines[0]
        );
        assert!(
            lines[0].contains(
                "The next start checks and clears it only while no process runs under its recorded pid (1), and only if port 8443 still points at 127.0.0.1:9."
            ),
            "{}",
            lines[0]
        );
        assert!(lines[0].contains("check `tailscale serve status` first"));
        assert!(lines[0].contains("only if port 8443 still points at 127.0.0.1:9"));
        assert!(lines[1].contains("cloudflared (pid 77), its tunnel, is still running"));
    }

    /// A home a connector has just claimed reads as starting: its process
    /// recorded itself beside the lock and has published no serving status.
    #[cfg(unix)]
    #[test]
    fn a_claimed_home_reads_as_starting_until_its_status_is_published() {
        use agentdocker_host::connector::{ConnectorState, Evidence};
        let home = tempfile::tempdir().unwrap();
        let _held = claim_home(home.path()).unwrap();
        assert_eq!(
            agentdocker_host::connector::state(home.path()),
            ConnectorState::Starting {
                pid: std::process::id(),
                from: Evidence::Owner
            }
        );
    }

    #[tokio::test]
    async fn a_stale_funnel_is_cleared_only_while_it_still_serves_the_stopped_connector() {
        let record = agentdocker_host::connector::FunnelRecord {
            // Well above any live pid on a test machine.
            pid: u32::MAX - 7,
            https_port: 443,
            target: "127.0.0.1:8765".into(),
            process_started_at: None,
        };
        let calls = |dir: &Path| std::fs::read_to_string(dir.join("calls.log")).unwrap_or_default();

        // Still its own: cleared, and the record with it.
        let home = tempfile::TempDir::new().unwrap();
        let tools = tempfile::TempDir::new().unwrap();
        agentdocker_host::connector::write_funnel(home.path(), &record).unwrap();
        let fake = fake_tailscale(tools.path(), 443, "http://127.0.0.1:8765", false);
        clear_stale_funnel(home.path(), Some(&fake)).await.unwrap();
        assert!(calls(tools.path()).contains("funnel --https=443 off"));
        assert!(agentdocker_host::connector::read_funnel(home.path()).is_none());

        // Pointed at something else since: somebody else's, left alone.
        agentdocker_host::connector::write_funnel(home.path(), &record).unwrap();
        let tools = tempfile::TempDir::new().unwrap();
        let fake = fake_tailscale(tools.path(), 443, "http://127.0.0.1:3000", false);
        clear_stale_funnel(home.path(), Some(&fake)).await.unwrap();
        assert!(
            !calls(tools.path()).contains("off"),
            "{}",
            calls(tools.path())
        );
        assert!(agentdocker_host::connector::read_funnel(home.path()).is_none());

        // Cannot be read: this start stops, and the record is kept.
        agentdocker_host::connector::write_funnel(home.path(), &record).unwrap();
        let tools = tempfile::TempDir::new().unwrap();
        let fake = fake_tailscale(tools.path(), 443, "", true);
        let error = clear_stale_funnel(home.path(), Some(&fake))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot be read"), "{error}");
        assert!(!calls(tools.path()).contains("off"));
        assert_eq!(
            agentdocker_host::connector::read_funnel(home.path()),
            Some(record),
            "the evidence stays"
        );
    }

    #[test]
    fn one_connector_serves_from_a_home_at_a_time() {
        let home = tempfile::TempDir::new().unwrap();
        let first = claim_home(home.path()).unwrap();
        let error = claim_home(home.path()).unwrap_err().to_string();
        assert!(error.contains("already serves"), "{error}");
        drop(first);
        // A test forking in parallel can hold the descriptor for a moment
        // before its exec, as the host lock's own test allows for.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while claim_home(home.path()).is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "free again once it stops"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn only_a_gone_connectors_funnel_is_cleared() {
        let home = tempfile::TempDir::new().unwrap();
        let record = |pid: u32| agentdocker_host::connector::FunnelRecord {
            pid,
            https_port: 8443,
            target: "127.0.0.1:8765".into(),
            process_started_at: None,
        };
        assert_eq!(
            stale_funnel(home.path()),
            None,
            "no record, nothing to clear"
        );
        let gone = record(u32::MAX - 7);
        agentdocker_host::connector::write_funnel(home.path(), &gone).unwrap();
        assert_eq!(stale_funnel(home.path()), Some(gone));
        if cfg!(unix) {
            agentdocker_host::connector::write_funnel(home.path(), &record(std::process::id()))
                .unwrap();
            assert_eq!(
                stale_funnel(home.path()),
                None,
                "a live connector's is its own"
            );
        }
    }

    /// The connector's whole serve future, as the binary runs it: on a
    /// thread with the binary's stack. Every record it carries has the
    /// session's team and every claim its owner, and the future wants more
    /// than the 2 MiB a test thread has; the binary gives it `MAIN_STACK`,
    /// so the test does too (as `parse_cli` does for clap's parser).
    #[test]
    fn a_vendor_connects_an_agent_end_to_end() {
        std::thread::Builder::new()
            .stack_size(crate::MAIN_STACK)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a runtime")
                    .block_on(a_vendor_connects_an_agent_end_to_end_body())
            })
            .expect("a thread with the binary's stack")
            .join()
            .expect("the test does not panic");
    }

    async fn a_vendor_connects_an_agent_end_to_end_body() {
        let (connector, mock) = connector(vec![
            Response::Agents {
                agents: vec![],
                aliases: Default::default(),
            }, // List, for the consent page's project chooser
            Response::error(ErrorCode::NotFound, "no such agent"), // Inspect: the typed name is free
            live_agent("claude-connector-test"), // Register, at the token exchange
            live_agent("claude-connector-test"), // Inspect before initialize
            live_agent("claude-connector-test"), // Inspect before tools/list
            live_agent("claude-connector-test"), // Inspect: no role limits its tools
            live_agent("claude-connector-test"), // Inspect before send_message
            Response::Ok,                        // Heartbeat
            Response::Ok,                        // Send
            live_agent("claude-connector-test"), // Inspect before the broadcast
            Response::Ok,                        // Heartbeat
            Response::Ok,                        // Send to the project
            live_agent("claude-connector-test"), // Inspect before the notification
            live_agent("claude-connector-test"), // Inspect before the refused claim
            Response::Ok,                        // Heartbeat
        ]);
        let registered = connector
            .handle(post(
                "/register",
                "application/json",
                r#"{"redirect_uris":["https://claude.ai/api/mcp/auth_callback"],"client_name":"Claude"}"#,
                None,
            ))
            .await;
        assert_eq!(registered.status, 201);
        let client_id = json_body(&registered)["client_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let verifier = "v".repeat(60);
        let challenge = oauth::s256(&verifier);

        let form = connector
            .handle(get(&format!(
                "/authorize?response_type=code&client_id={client_id}&redirect_uri=https%3A%2F%2Fclaude.ai%2Fapi%2Fmcp%2Fauth_callback&code_challenge={challenge}&code_challenge_method=S256&state=s1"
            )))
            .await;
        assert_eq!(form.status, 200);
        let html = String::from_utf8_lossy(&form.body);
        assert!(html.contains("<b>Claude (Claude)</b>"), "{html}");
        assert!(html.contains("name=\"pairing_code\""));
        assert!(html.contains(&format!("value=\"{challenge}\"")));
        assert!(
            !html.contains("/p/orchard")
                && !html.contains("<select")
                && !html.contains("project_path"),
            "nothing about this machine before the code: {html}"
        );
        assert!(
            mock.requests().is_empty(),
            "the first page asks the daemon nothing"
        );

        let request = format!(
            "response_type=code&client_id={client_id}&redirect_uri=https%3A%2F%2Fclaude.ai%2Fapi%2Fmcp%2Fauth_callback&code_challenge={challenge}&code_challenge_method=S256&state=s1"
        );
        let posted = |fields: &str| {
            post(
                "/authorize",
                "application/x-www-form-urlencoded",
                &format!("{request}&{fields}"),
                None,
            )
        };
        let wrong = connector.handle(posted("pairing_code=ABCD-XXXX")).await;
        assert_eq!(wrong.status, 403);
        assert!(
            !String::from_utf8_lossy(&wrong.body).contains("/p/orchard"),
            "a wrong code shows nothing more"
        );
        assert!(
            mock.requests().is_empty(),
            "a wrong code asks the daemon nothing"
        );
        let chooser = connector.handle(posted("pairing_code=abcd+efgh")).await;
        assert_eq!(
            chooser.status,
            200,
            "{}",
            String::from_utf8_lossy(&chooser.body)
        );
        let html = String::from_utf8_lossy(&chooser.body);
        assert!(
            html.contains("<option value=\"/p/orchard\" selected>orchard — /p/orchard</option>")
                && html.contains("name=\"project_path\""),
            "past the code, the default project is proposed and any folder may be typed: {html}"
        );
        assert!(
            matches!(&mock.requests()[..], [Request::List { all: true, .. }]),
            "the second page asks the daemon which projects it knows"
        );
        mock.requests.lock().unwrap().clear();
        assert_ne!(connector.pairing_code(), "ABCD-EFGH", "a code works once");
        assert_eq!(
            connector
                .handle(posted("pairing_code=ABCD-EFGH"))
                .await
                .status,
            403,
            "the spent code opens nothing"
        );
        let ticket = ticket_in(&chooser);
        let forged = connector
            .handle(posted(
                "consent_ticket=forged&agent_name=claude-connector-test",
            ))
            .await;
        assert_eq!(forged.status, 403, "no ticket, no choice");
        assert!(mock.requests().is_empty());
        let right = connector
            .handle(posted(&format!(
                "consent_ticket={ticket}&agent_name=claude-connector-test"
            )))
            .await;
        assert!(
            matches!(&mock.requests()[..], [Request::Inspect { agent }] if agent == "claude-connector-test"),
            "consent checks the name and registers nothing yet"
        );
        assert_eq!(
            right.status,
            302,
            "{}",
            String::from_utf8_lossy(&right.body)
        );
        assert_eq!(
            connector
                .handle(posted(&format!(
                    "consent_ticket={ticket}&agent_name=claude-connector-again"
                )))
                .await
                .status,
            403,
            "one consent per ticket"
        );
        let location = right
            .headers
            .iter()
            .find(|(n, _)| n == "Location")
            .map(|(_, v)| v.clone())
            .unwrap();
        assert!(location.starts_with("https://claude.ai/api/mcp/auth_callback?code="));
        assert!(
            location.ends_with("&state=s1&iss=https%3A%2F%2Fx.trycloudflare.com"),
            "the response names its issuer (RFC 9207): {location}"
        );
        let code = location
            .split("code=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .to_owned();

        let token = connector
            .handle(post(
                "/token",
                "application/x-www-form-urlencoded",
                &format!(
                    "grant_type=authorization_code&code={code}&client_id={client_id}&redirect_uri=https%3A%2F%2Fclaude.ai%2Fapi%2Fmcp%2Fauth_callback&code_verifier={verifier}"
                ),
                None,
            ))
            .await;
        assert_eq!(
            token.status,
            200,
            "{}",
            String::from_utf8_lossy(&token.body)
        );
        let issued = json_body(&token);
        assert_eq!(issued["token_type"], "Bearer");
        let access = issued["access_token"].as_str().unwrap().to_owned();
        assert!(
            matches!(
                &mock.requests()[1],
                Request::Register { spec, pid: None, .. }
                    if spec.name == "claude-connector-test"
                        && spec.runtime == "claude-browser"
                        && spec.workdir.as_deref() == Some(Path::new("/p/orchard"))
                        && spec.labels.get("connector").map(String::as_str) == Some("true")
                        && spec.labels.get("surface").map(String::as_str) == Some("unverified")
            ),
            "the agent is registered when the code is redeemed, its surface unverified"
        );

        let init = connector
            .handle(post(
                "/mcp",
                "application/json",
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
                Some(&access),
            ))
            .await;
        assert_eq!(init.status, 200);
        let reply = json_body(&init);
        assert!(
            reply["result"]["instructions"]
                .as_str()
                .unwrap()
                .contains("reaching the project orchard")
        );
        let listed = json_body(
            &connector
                .handle(post(
                    "/mcp",
                    "application/json",
                    r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
                    Some(&access),
                ))
                .await,
        );
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        let mut names = names;
        names.sort_unstable();
        let mut expected = REMOTE_TOOLS.to_vec();
        expected.sort_unstable();
        assert_eq!(names, expected);
        // The browser's tools carry their hints, so a host that asks before
        // writes lets the reads through, and none of them is destructive.
        for tool in listed["result"]["tools"].as_array().unwrap() {
            let hints = &tool["annotations"];
            assert!(hints["readOnlyHint"].is_boolean(), "{}", tool["name"]);
            assert_eq!(hints["destructiveHint"], false, "{}", tool["name"]);
            assert_eq!(hints["openWorldHint"], false, "{}", tool["name"]);
        }
        let sent = connector
            .handle(post(
                "/mcp",
                "application/json",
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"send_message","arguments":{"to":"claude-cf616fe2","text":"the docs page says the flag was renamed"}}}"#,
                Some(&access),
            ))
            .await;
        assert_eq!(sent.status, 200);
        assert!(json_body(&sent)["error"].is_null());
        let requests = mock.requests();
        // Initializing and listing tools is a client loading the connector,
        // not anybody using the agent: only the tool call is heard from.
        assert_eq!(
            requests
                .iter()
                .filter(|r| matches!(r, Request::Heartbeat { .. }))
                .count(),
            1
        );
        assert!(matches!(
            requests.last().unwrap(),
            Request::Send { to, .. } if to == "claude-cf616fe2"
        ));
        let broadcast = connector
            .handle(post(
                "/mcp",
                "application/json",
                r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"send_message","arguments":{"to":"project","text":"to everyone in orchard"}}}"#,
                Some(&access),
            ))
            .await;
        assert_eq!(broadcast.status, 200);
        assert!(
            matches!(
                mock.requests().last().unwrap(),
                Request::Send { to, .. } if to == "project:/p/orchard"
            ),
            "a project broadcast names the served project, not this process's directory"
        );
        let notification = connector
            .handle(post(
                "/mcp",
                "application/json",
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                Some(&access),
            ))
            .await;
        assert_eq!(notification.status, 202);
        let refused = json_body(
            &connector
                .handle(post(
                    "/mcp",
                    "application/json",
                    r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"claim","arguments":{"resource":"path:/p/orchard"}}}"#,
                    Some(&access),
                ))
                .await,
        );
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("no checkout here")
        );
        // A refused call was still somebody asking; the notification was not.
        assert_eq!(
            mock.requests()
                .iter()
                .filter(|r| matches!(r, Request::Heartbeat { .. }))
                .count(),
            3
        );
        assert!(calls_a_tool(&serde_json::json!([
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "whoami"}}
        ])));
        assert!(!calls_a_tool(
            &serde_json::json!([{"jsonrpc": "2.0", "id": 6, "method": "tools/list"}])
        ));
    }

    /// An agent the daemon has ended (revoked, or deregistered by hand)
    /// loses its tokens on its next request, and a client's callback that
    /// is not a vendor's never gets a code.
    #[tokio::test]
    async fn an_ended_agent_is_refused_and_foreign_callbacks_never_register() {
        let (connector, _) = connector(vec![live_agent("b"), {
            let mut ended = AgentRecord::new(
                AgentSpec {
                    name: "b".into(),
                    ..AgentSpec::default()
                },
                false,
                Utc::now(),
            );
            ended.status = AgentStatus::Exited { code: Some(0) };
            Response::Agent { agent: ended }
        }]);
        let foreign = connector
            .handle(post(
                "/register",
                "application/json",
                r#"{"redirect_uris":["https://attacker.example/cb"]}"#,
                None,
            ))
            .await;
        assert_eq!(foreign.status, 400);
        assert_eq!(json_body(&foreign)["error"], "invalid_redirect_uri");

        let registered = json_body(
            &connector
                .handle(post(
                    "/register",
                    "application/json",
                    r#"{"redirect_uris":["https://chatgpt.com/connector_platform_oauth_redirect"]}"#,
                    None,
                ))
                .await,
        );
        let client_id = registered["client_id"].as_str().unwrap().to_owned();
        let verifier = "v".repeat(60);
        let consent = consented(
            &connector,
            &format!(
                "response_type=code&client_id={client_id}&code_challenge={}&code_challenge_method=S256",
                oauth::s256(&verifier)
            ),
            "",
        )
        .await;
        assert_eq!(consent.status, 302);
        let location = consent
            .headers
            .iter()
            .find(|(n, _)| n == "Location")
            .unwrap()
            .1
            .clone();
        assert!(
            location.starts_with("https://chatgpt.com/connector_platform_oauth_redirect?code=")
        );
        let code = location.split("code=").nth(1).unwrap().to_owned();
        let issued = json_body(
            &connector
                .handle(post(
                    "/token",
                    "application/x-www-form-urlencoded",
                    &format!("grant_type=authorization_code&code={code}&code_verifier={verifier}"),
                    None,
                ))
                .await,
        );
        let access = issued["access_token"].as_str().unwrap().to_owned();
        let gone = connector
            .handle(post(
                "/mcp",
                "application/json",
                r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
                Some(&access),
            ))
            .await;
        assert_eq!(gone.status, 401);
        assert!(
            json_body(&gone)["error_description"]
                .as_str()
                .unwrap()
                .contains("ended")
        );
        let refresh = connector
            .handle(post(
                "/token",
                "application/x-www-form-urlencoded",
                &format!(
                    "grant_type=refresh_token&refresh_token={}",
                    issued["refresh_token"].as_str().unwrap()
                ),
                None,
            ))
            .await;
        assert_eq!(refresh.status, 400);
        assert_eq!(json_body(&refresh)["error"], "invalid_grant");
    }

    /// A vendor whose `client_id` is its metadata document's URL needs no
    /// registration: the document is fetched from the vendor's host once
    /// an hour, the page names that host, the code goes back with the
    /// issuer named, and the exchange works with the URL as client_id.
    /// Any other host is refused before a byte is fetched.
    #[tokio::test]
    async fn a_vendor_connects_through_its_metadata_document() {
        let fetches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = fetches.clone();
        let fetcher: Arc<cimd::Fetcher> = Arc::new(move |url: &str| {
            counted.fetch_add(1, Ordering::Relaxed);
            match url {
                "https://chatgpt.com/oauth/client.json" => Ok(json!({
                    "client_id": url,
                    "client_name": "ChatGPT",
                    "redirect_uris": ["https://chatgpt.com/connector_platform_oauth_redirect"],
                    "token_endpoint_auth_method": "none",
                })),
                "https://claude.ai/oauth/elsewhere.json" => Ok(json!({
                    "client_id": "https://claude.ai/oauth/other.json",
                    "redirect_uris": ["https://claude.ai/api/mcp/auth_callback"],
                })),
                _ => Err(OAuthError::new(
                    "invalid_client",
                    "not fetched in this test",
                )),
            }
        });
        let (connector, mock) = connector(vec![
            Response::error(ErrorCode::NotFound, "no such agent"), // Inspect: the typed name is free
            live_agent("chatgpt-connector-test"), // Register, at the token exchange
        ]);
        let connector = connector.with_fetcher(fetcher);
        let server = json_body(
            &connector
                .handle(get("/.well-known/oauth-authorization-server"))
                .await,
        );
        assert_eq!(server["client_id_metadata_document_supported"], true);
        assert_eq!(
            server["authorization_response_iss_parameter_supported"],
            true
        );

        // Not a vendor host: refused on the page, nothing fetched.
        let foreign = connector
            .handle(get(
                "/authorize?response_type=code&client_id=https%3A%2F%2Fevil.example%2Fclient.json&redirect_uri=https%3A%2F%2Fclaude.ai%2Fapi%2Fmcp%2Fauth_callback&code_challenge=cccccccccccccccccccccccccccccccccccccccccccccc&code_challenge_method=S256",
            ))
            .await;
        assert_eq!(foreign.status, 400);
        assert_eq!(fetches.load(Ordering::Relaxed), 0);
        // A vendor host whose document names another URL: refused.
        let mismatched = connector
            .handle(get(
                "/authorize?response_type=code&client_id=https%3A%2F%2Fclaude.ai%2Foauth%2Felsewhere.json&redirect_uri=https%3A%2F%2Fclaude.ai%2Fapi%2Fmcp%2Fauth_callback&code_challenge=cccccccccccccccccccccccccccccccccccccccccccccc&code_challenge_method=S256",
            ))
            .await;
        assert_eq!(mismatched.status, 400);
        assert!(
            String::from_utf8_lossy(&mismatched.body).contains("does not name its own URL"),
            "{}",
            String::from_utf8_lossy(&mismatched.body)
        );
        assert_eq!(fetches.load(Ordering::Relaxed), 1);

        let client_id = "https%3A%2F%2Fchatgpt.com%2Foauth%2Fclient.json";
        let verifier = "v".repeat(60);
        let challenge = oauth::s256(&verifier);
        let query = format!(
            "response_type=code&client_id={client_id}&redirect_uri=https%3A%2F%2Fchatgpt.com%2Fconnector_platform_oauth_redirect&code_challenge={challenge}&code_challenge_method=S256&state=s2"
        );
        let form = connector.handle(get(&format!("/authorize?{query}"))).await;
        assert_eq!(form.status, 200, "{}", String::from_utf8_lossy(&form.body));
        let html = String::from_utf8_lossy(&form.body);
        assert!(
            html.contains("<b>ChatGPT (chatgpt.com)</b>"),
            "the host, not the document's name: {html}"
        );
        assert_eq!(fetches.load(Ordering::Relaxed), 2);
        let again = connector.handle(get(&format!("/authorize?{query}"))).await;
        assert_eq!(again.status, 200);
        assert_eq!(
            fetches.load(Ordering::Relaxed),
            2,
            "a fresh document is not fetched again"
        );

        let consent = consented(
            &connector,
            &query,
            "agent_name=chatgpt-connector-test&project=%2Fp%2Forchard",
        )
        .await;
        assert_eq!(
            consent.status,
            302,
            "{}",
            String::from_utf8_lossy(&consent.body)
        );
        let location = consent
            .headers
            .iter()
            .find(|(n, _)| n == "Location")
            .map(|(_, v)| v.clone())
            .unwrap();
        assert!(
            location.starts_with("https://chatgpt.com/connector_platform_oauth_redirect?code=")
        );
        assert!(
            location.ends_with("&state=s2&iss=https%3A%2F%2Fx.trycloudflare.com"),
            "{location}"
        );
        let code = location
            .split("code=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .to_owned();
        let token = connector
            .handle(post(
                "/token",
                "application/x-www-form-urlencoded",
                &format!(
                    "grant_type=authorization_code&code={code}&client_id={client_id}&redirect_uri=https%3A%2F%2Fchatgpt.com%2Fconnector_platform_oauth_redirect&code_verifier={verifier}"
                ),
                None,
            ))
            .await;
        assert_eq!(
            token.status,
            200,
            "{}",
            String::from_utf8_lossy(&token.body)
        );
        assert!(
            matches!(
                mock.requests().last(),
                Some(Request::Register { spec, .. })
                    if spec.runtime == "chatgpt-browser"
                        && spec.workdir.as_deref() == Some(Path::new("/p/orchard"))
            ),
            "{:?}",
            mock.requests().last()
        );
        let store = connector.store.lock().unwrap();
        let grant = store.grants.values().next().unwrap();
        assert_eq!(grant.client_id, "https://chatgpt.com/oauth/client.json");
        assert_eq!(grant.vendor, Vendor::ChatGpt);
    }

    /// One connector, every project: the consent page proposes the
    /// default and takes any folder on this machine, refuses one that is
    /// not here, and the connector agent is registered where the person
    /// said, with `project` broadcasts going there.
    #[tokio::test]
    async fn consent_chooses_the_project_the_connector_agent_joins() {
        let here = tempfile::tempdir().unwrap();
        let root = here.path().canonicalize().unwrap();
        let (connector, mock) = connector(vec![
            live_agent("claude-connector-here"), // Register
            live_agent("claude-connector-here"), // Inspect before send_message
            Response::Ok,                        // Heartbeat
            Response::Ok,                        // Send
        ]);
        let registered = json_body(
            &connector
                .handle(post(
                    "/register",
                    "application/json",
                    r#"{"redirect_uris":["https://claude.ai/api/mcp/auth_callback"]}"#,
                    None,
                ))
                .await,
        );
        let client_id = registered["client_id"].as_str().unwrap().to_owned();
        let verifier = "v".repeat(60);
        let request = format!(
            "response_type=code&client_id={client_id}&code_challenge={}&code_challenge_method=S256",
            oauth::s256(&verifier)
        );
        let consent = |project: &str| {
            format!(
                "project=%2Fp%2Forchard&project_path={}",
                http::percent_encode(project)
            )
        };
        let missing = consented(&connector, &request, &consent("/no/such/folder/here")).await;
        assert_eq!(missing.status, 400);
        let html = String::from_utf8_lossy(&missing.body);
        assert!(
            html.contains("That folder is not on this machine."),
            "{html}"
        );
        assert!(
            html.contains("<option value=\"/p/orchard\" selected>"),
            "the page comes back with its choices: {html}"
        );
        let relative = consented(&connector, &request, &consent("orchard")).await;
        assert_eq!(relative.status, 400);
        assert!(
            mock.requests().is_empty(),
            "a refused project asks the daemon nothing"
        );

        let chosen = consented(&connector, &request, &consent(&root.to_string_lossy())).await;
        assert_eq!(
            chosen.status,
            302,
            "{}",
            String::from_utf8_lossy(&chosen.body)
        );
        let location = chosen
            .headers
            .iter()
            .find(|(n, _)| n == "Location")
            .map(|(_, v)| v.clone())
            .unwrap();
        let code = location
            .split("code=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .to_owned();
        let issued = json_body(
            &connector
                .handle(post(
                    "/token",
                    "application/x-www-form-urlencoded",
                    &format!("grant_type=authorization_code&code={code}&code_verifier={verifier}"),
                    None,
                ))
                .await,
        );
        let access = issued["access_token"].as_str().unwrap().to_owned();
        assert!(
            matches!(
                &mock.requests()[0],
                Request::Register { spec, .. } if spec.workdir.as_deref() == Some(root.as_path())
            ),
            "{:?}",
            mock.requests()[0]
        );
        let sent = connector
            .handle(post(
                "/mcp",
                "application/json",
                r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"send_message","arguments":{"to":"project","text":"hello"}}}"#,
                Some(&access),
            ))
            .await;
        assert_eq!(sent.status, 200);
        assert!(
            matches!(
                mock.requests().last(),
                Some(Request::Send { to, .. }) if *to == format!("project:{}", root.display())
            ),
            "a project broadcast goes to the project the consent chose: {:?}",
            mock.requests().last()
        );
    }

    #[test]
    fn the_public_url_is_https_or_loopback() {
        assert_eq!(
            public_url("https://x.trycloudflare.com/").unwrap(),
            "https://x.trycloudflare.com"
        );
        assert_eq!(
            public_url("http://127.0.0.1:8080").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert!(public_url("http://example.com").is_err());
        assert!(public_url("ftp://x").is_err());
        assert!(public_url("https://x/?a=1").is_err());
    }

    #[test]
    fn the_authorize_url_is_checked_like_the_public_one() {
        assert_eq!(
            authorize_url("http://localhost:8080/").unwrap(),
            "http://localhost:8080"
        );
        assert_eq!(
            authorize_url("https://consent.example/").unwrap(),
            "https://consent.example"
        );
        let refused = authorize_url("http://example.com").unwrap_err().to_string();
        assert!(refused.starts_with("--authorize-url"), "{refused}");
        assert!(authorize_url("https://x/#f").is_err());
    }

    #[test]
    fn the_service_definition_keeps_the_authorize_url() {
        let args = ServeArgs {
            public_url: Some("https://node.example.ts.net".into()),
            authorize_url: Some("http://127.0.0.1:8765".into()),
            bind: "127.0.0.1:0".into(),
            tunnel_port: 443,
            ..ServeArgs::default()
        };
        assert_eq!(
            args.to_argv(),
            [
                "--public-url",
                "https://node.example.ts.net",
                "--authorize-url",
                "http://127.0.0.1:8765"
            ]
        );
    }

    #[test]
    fn the_state_file_round_trips_privately() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connector/state.json");
        assert!(
            load_store(&path).unwrap().grants.is_empty(),
            "absent is empty"
        );
        let mut store = Store::default();
        store
            .register_client(
                &json!({"redirect_uris": ["https://claude.ai/api/mcp/auth_callback"]}),
                &[],
                Utc::now(),
            )
            .unwrap();
        let file = StateFile::at(&path);
        file.publish(&file.lock().unwrap(), &store).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(load_store(&path).unwrap().clients, store.clients);
        std::fs::write(&path, "{broken").unwrap();
        assert!(load_store(&path).is_err());
    }

    /// A request as a vendor's client makes it, with its own headers.
    fn with_headers(mut request: HttpRequest, headers: &[(&str, &str)]) -> HttpRequest {
        request.headers.extend(
            headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
        );
        request
    }

    /// A name the connector makes up says how the agent came in — the
    /// vendor's account and `connector` — never that it is a browser, and
    /// the record says its surface is unverified; the runtime stays the
    /// one existing records, logos and the inventory know.
    #[tokio::test]
    async fn a_made_up_name_says_connector_and_the_surface_is_unverified() {
        let (connector, mock) = connector(vec![live_agent("made-up")]);
        connected(&connector, "https://claude.ai/api/mcp/auth_callback").await;
        let requests = mock.requests();
        let Some(Request::Register { spec, .. }) = requests.first() else {
            panic!("{requests:?}");
        };
        let suffix = spec
            .name
            .strip_prefix("claude-connector-")
            .unwrap_or_else(|| panic!("{}", spec.name));
        assert_eq!(suffix.len(), 4);
        assert_eq!(spec.runtime, "claude-browser");
        assert_eq!(spec.labels["surface"], "unverified");
        assert_eq!(spec.labels["connector"], "true");
        assert_eq!(spec.labels["vendor"], "Claude");
        assert_eq!(spec.labels[NAME_LABEL], GENERATED_NAME);
        assert!(generated_name(Vendor::ChatGpt).starts_with("chatgpt-connector-"));
        assert!(generated_name(Vendor::Other).starts_with("connector-"));
        assert_eq!(Vendor::Other.label(), "another client");
    }

    /// Each client's description of its software is kept on the grant —
    /// `User-Agent`, `clientInfo`, protocol version and the names of its
    /// `_meta` keys, never their values — and a tool call that names a
    /// Codex conversation is refused, with the way to the local server,
    /// and is no heartbeat.
    #[tokio::test]
    async fn clients_are_fingerprinted_and_a_codex_call_is_refused_without_a_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connector/state.json");
        // As `serve` starts: the state file made before anything is served.
        StateFile::at(&path).initialize().unwrap();
        let mock = Arc::new(Mock::with(vec![
            live_agent("chatgpt-connector-fixture"), // Register
            live_agent("chatgpt-connector-fixture"), // Inspect before initialize
            live_agent("chatgpt-connector-fixture"), // Inspect before send_message
            Response::Ok,                            // Heartbeat
            Response::Ok,                            // Send
            live_agent("chatgpt-connector-fixture"), // Inspect before the Codex call
            live_agent("chatgpt-connector-fixture"), // Inspect before the second initialize
        ]));
        let connector = Connector::new(
            Shared(
                mock.clone(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            ),
            "https://x.trycloudflare.com".into(),
            Some(agentdocker_core::ProjectRef {
                root: "/p/orchard".into(),
                worktree: None,
                fingerprint: None,
                source: agentdocker_core::ProjectSource::Directory,
            }),
            vec![],
            "ABCD-EFGH".into(),
            Store::default(),
            Some(path.clone()),
        );
        let access = connected(
            &connector,
            "https://chatgpt.com/connector_platform_oauth_redirect",
        )
        .await;
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"openai-mcp","version":"1.0.0"}}}"#;
        let initialized = connector
            .handle(with_headers(
                post("/mcp", "application/json", init, Some(&access)),
                &[("user-agent", "openai-mcp/1.0.0")],
            ))
            .await;
        assert_eq!(initialized.status, 200);
        let sent = connector
            .handle(with_headers(
                post(
                    "/mcp",
                    "application/json",
                    r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"send_message","arguments":{"to":"project","text":"hello"},"_meta":{"openai/locale":"fr-FR","openai/userLocation":{"city":"Lyon"}}}}"#,
                    Some(&access),
                ),
                &[
                    ("user-agent", "openai-mcp/1.0.0"),
                    ("mcp-protocol-version", "2025-06-18"),
                ],
            ))
            .await;
        assert_eq!(sent.status, 200);
        assert!(json_body(&sent)["error"].is_null(), "{}", json_body(&sent));
        let before = mock.requests().len();
        let codex = connector
            .handle(with_headers(
                post(
                    "/mcp",
                    "application/json",
                    r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"send_message","arguments":{"to":"project","text":"from a terminal"},"_meta":{"threadId":"019a-root-thread","sessionId":"019a-root-thread","x-codex-turn-metadata":{"thread_id":"019a-root-thread","session_id":"019a-root-thread"}}}}"#,
                    Some(&access),
                ),
                &[("user-agent", "codex_cli_rs/0.162.0")],
            ))
            .await;
        assert_eq!(codex.status, 200);
        let refusal = json_body(&codex);
        let message = refusal["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("Codex conversation") && message.contains("local MCP server"),
            "{message}"
        );
        assert!(
            matches!(&mock.requests()[before..], [Request::Inspect { .. }]),
            "a refused Codex call is no heartbeat and reaches nothing: {:?}",
            &mock.requests()[before..]
        );
        assert_eq!(
            mock.requests()
                .iter()
                .filter(|r| matches!(r, Request::Heartbeat { .. }))
                .count(),
            1,
            "only the vendor client's tool call was somebody using the agent"
        );
        // Seen again: nothing new to keep.
        connector
            .handle(with_headers(
                post("/mcp", "application/json", init, Some(&access)),
                &[("user-agent", "openai-mcp/1.0.0")],
            ))
            .await;

        let saved = std::fs::read_to_string(&path).unwrap();
        for value in ["fr-FR", "Lyon", "019a-root-thread", "from a terminal"] {
            assert!(!saved.contains(value), "{value} is not kept: {saved}");
        }
        let store = load_store(&path).unwrap();
        let grant = store.grants.values().next().unwrap();
        let seen: Vec<&clients::Fingerprint> =
            grant.clients_seen.iter().map(|s| &s.fingerprint).collect();
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert_eq!(
            seen[0],
            &clients::Fingerprint {
                user_agent: Some("openai-mcp/1.0.0".into()),
                client_name: Some("openai-mcp".into()),
                client_version: Some("1.0.0".into()),
                protocol_version: Some("2025-06-18".into()),
                meta_keys: vec![],
            }
        );
        assert_eq!(seen[1].meta_keys, ["openai/locale", "openai/userLocation"]);
        assert_eq!(seen[1].protocol_version.as_deref(), Some("2025-06-18"));
        assert_eq!(seen[2].user_agent.as_deref(), Some("codex_cli_rs/0.162.0"));
        assert_eq!(
            seen[2].meta_keys,
            ["sessionId", "threadId", "x-codex-turn-metadata"]
        );

        let mut listed = Store::default();
        let mut shown = grant.clone();
        let now = Utc::now();
        for (seen, minutes) in shown.clients_seen.iter_mut().zip([3, 2, 0]) {
            seen.last_seen = now - chrono::Duration::minutes(minutes);
        }
        listed.grants.insert("0123456789abcdef".into(), shown);
        assert_eq!(
            clients_seen_lines(&listed, now),
            [
                "Clients seen, as each described its own software (one grant serves every client of the account; none is verified):",
                "  chatgpt-connector-fixture (grant 01234567)",
                "    0s ago  user-agent \"codex_cli_rs/0.162.0\" · _meta keys sessionId, threadId, x-codex-turn-metadata",
                "    2m ago  user-agent \"openai-mcp/1.0.0\" · protocol 2025-06-18 · _meta keys openai/locale, openai/userLocation",
                "    3m ago  user-agent \"openai-mcp/1.0.0\" · client openai-mcp 1.0.0 · protocol 2025-06-18",
            ],
            "most recent first"
        );
        assert!(clients_seen_lines(&Store::default(), now).is_empty());
    }

    /// A connector over a state file in `dir`, made as `serve` makes it,
    /// waiting a tenth of a second for the state's lock; with the switch
    /// that takes its daemon down, and the file as a second process sees it.
    fn on_disk(
        dir: &Path,
        responses: Vec<Response>,
    ) -> (
        Connector<Shared>,
        Arc<Mock>,
        Arc<std::sync::atomic::AtomicBool>,
        StateFile,
    ) {
        let mock = Arc::new(Mock::with(responses));
        let down = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let file = StateFile::at(&dir.join("connector/state.json"));
        let store = file.initialize().unwrap();
        let connector = Connector::new(
            Shared(mock.clone(), down.clone()),
            "https://x.trycloudflare.com".into(),
            Some(agentdocker_core::ProjectRef {
                root: "/p/orchard".into(),
                worktree: None,
                fingerprint: None,
                source: agentdocker_core::ProjectSource::Directory,
            }),
            vec![],
            "ABCD-EFGH".into(),
            store,
            Some(file.path().to_owned()),
        )
        .with_state_wait(std::time::Duration::from_millis(100));
        (connector, mock, down, file)
    }

    /// The file as another process reads it, under the lock.
    fn on_file(file: &StateFile) -> Store {
        let held = file.lock().unwrap();
        file.read(&held, false).unwrap()
    }

    fn refresh_with(token: &str) -> HttpRequest {
        post(
            "/token",
            "application/x-www-form-urlencoded",
            &format!("grant_type=refresh_token&refresh_token={token}"),
            None,
        )
    }

    fn ping(access: &str) -> HttpRequest {
        post(
            "/mcp",
            "application/json",
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            Some(access),
        )
    }

    /// `connector revoke` from another process, with the daemon down: the
    /// cached refresh token is refused and nothing new is issued, the
    /// access token is refused without asking the daemon, and a serving
    /// write afterwards (a registration) keeps the grant revoked.
    #[tokio::test]
    async fn a_revoke_ends_refresh_and_tools_at_once_daemon_or_not() {
        let dir = tempfile::tempdir().unwrap();
        let (connector, mock, down, file) = on_disk(dir.path(), vec![live_agent("revoked-one")]);
        let issued = connected_tokens(&connector, "https://claude.ai/api/mcp/auth_callback").await;
        let (access, refresh) = (
            issued["access_token"].as_str().unwrap(),
            issued["refresh_token"].as_str().unwrap(),
        );
        let revoked = StateFile::at(file.path())
            .revoke("revoked-one", Utc::now())
            .unwrap();
        assert!(!revoked.already);
        down.store(true, Ordering::Relaxed);
        let asked = mock.requests().len();

        let refused = connector.handle(refresh_with(refresh)).await;
        assert_eq!(refused.status, 400);
        assert_eq!(json_body(&refused)["error"], "invalid_grant");
        let refused = connector.handle(ping(access)).await;
        assert_eq!(refused.status, 401);
        assert_eq!(mock.requests().len(), asked, "the daemon was not asked");

        let registered = connector
            .handle(post(
                "/register",
                "application/json",
                r#"{"redirect_uris":["https://claude.ai/api/mcp/auth_callback"]}"#,
                None,
            ))
            .await;
        assert_eq!(registered.status, 201);
        let kept = on_file(&file);
        let grant = &kept.grants[&revoked.grant_id];
        assert_eq!(
            grant.revoked_at(),
            Some(revoked.at),
            "the serving write kept it"
        );
        assert_eq!(grant.state, oauth::GrantState::Revoked { at: revoked.at });
        assert_eq!(kept.clients.len(), 2, "and kept its own change");
    }

    /// A refresh before the revoke hands out tokens; the revoke after it
    /// ends them both, whichever is used next.
    #[tokio::test]
    async fn a_revoke_after_a_refresh_ends_the_tokens_it_handed_out() {
        let dir = tempfile::tempdir().unwrap();
        let (connector, _mock, down, file) = on_disk(dir.path(), vec![live_agent("refreshed")]);
        let issued = connected_tokens(&connector, "https://claude.ai/api/mcp/auth_callback").await;
        let rotated = connector
            .handle(refresh_with(issued["refresh_token"].as_str().unwrap()))
            .await;
        assert_eq!(rotated.status, 200);
        let rotated = json_body(&rotated);
        StateFile::at(file.path())
            .revoke("refreshed", Utc::now())
            .unwrap();
        down.store(true, Ordering::Relaxed);
        assert_eq!(
            connector
                .handle(ping(rotated["access_token"].as_str().unwrap()))
                .await
                .status,
            401
        );
        assert_eq!(
            connector
                .handle(refresh_with(rotated["refresh_token"].as_str().unwrap()))
                .await
                .status,
            400
        );
    }

    /// A revoke waits for a writer holding the lock and changes only its
    /// grant in what that writer published: both survive, in that order.
    #[tokio::test]
    async fn a_revoke_waits_for_the_lock_and_keeps_what_the_holder_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let (connector, _mock, _down, file) = on_disk(dir.path(), vec![live_agent("waited")]);
        connected(&connector, "https://claude.ai/api/mcp/auth_callback").await;
        let held = file.lock().unwrap();
        let path = file.path().to_owned();
        let revoking =
            std::thread::spawn(move || StateFile::at(&path).revoke("waited", Utc::now()));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!revoking.is_finished(), "the revoke waits for the lock");
        // What a serving write does under the lock: read, change, publish.
        let mut store = file.read(&held, false).unwrap();
        store
            .register_client(
                &json!({"redirect_uris": ["https://chatgpt.com/connector_platform_oauth_redirect"]}),
                &[],
                Utc::now(),
            )
            .unwrap();
        file.publish(&held, &store).unwrap();
        drop(held);
        let revoked = revoking.join().unwrap().unwrap();
        let after = on_file(&file);
        assert!(!after.grants[&revoked.grant_id].active());
        assert_eq!(
            after.clients.len(),
            2,
            "the holder's client survived the revoke"
        );
    }

    /// A grant, a rotation and a registration the server makes while
    /// another grant is revoked all survive the revoke.
    #[tokio::test]
    async fn the_server_s_own_changes_survive_a_revoke_of_another_grant() {
        let dir = tempfile::tempdir().unwrap();
        let (connector, _mock, _down, file) = on_disk(
            dir.path(),
            vec![live_agent("first-agent"), live_agent("second-agent")],
        );
        connected(&connector, "https://claude.ai/api/mcp/auth_callback").await;
        StateFile::at(file.path())
            .revoke("first-agent", Utc::now())
            .unwrap();
        let second = connected_tokens(&connector, "https://claude.ai/api/mcp/auth_callback").await;
        let rotated = connector
            .handle(refresh_with(second["refresh_token"].as_str().unwrap()))
            .await;
        assert_eq!(rotated.status, 200);
        let kept = on_file(&file);
        let by_name = |name: &str| {
            kept.grants
                .values()
                .find(|g| g.agent_name == name)
                .unwrap()
                .clone()
        };
        assert!(!by_name("first-agent").active());
        let second = by_name("second-agent");
        assert!(second.active());
        assert_eq!(
            second.state,
            oauth::GrantState::Active {
                refresh_hash: Some(oauth::hash(
                    json_body(&rotated)["refresh_token"].as_str().unwrap()
                ))
            },
            "the rotation was published"
        );
        assert_eq!(kept.clients.len(), 2);
    }

    /// Whatever keeps the state from being locked, read or kept refuses:
    /// no token, no tool call, nothing said done; and a refused refresh
    /// leaves the refresh token as it was, so it works once the fault is
    /// gone.
    #[tokio::test]
    async fn a_state_that_cannot_be_locked_read_or_kept_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let (connector, _mock, _down, file) = on_disk(
            dir.path(),
            vec![
                live_agent("faulted"),
                live_agent("faulted"),
                live_agent("faulted"),
            ],
        );
        let issued = connected_tokens(&connector, "https://claude.ai/api/mcp/auth_callback").await;
        let (access, refresh) = (
            issued["access_token"].as_str().unwrap().to_owned(),
            issued["refresh_token"].as_str().unwrap().to_owned(),
        );
        let good = std::fs::read(file.path()).unwrap();
        let refuses = |why: &'static str| {
            let connector = &connector;
            let (access, refresh) = (access.clone(), refresh.clone());
            async move {
                let answer = connector.handle(refresh_with(&refresh)).await;
                assert_eq!(answer.status, 503, "{why}: refresh");
                assert_eq!(json_body(&answer)["error"], "temporarily_unavailable");
                assert_eq!(
                    connector.handle(ping(&access)).await.status,
                    503,
                    "{why}: mcp"
                );
            }
        };

        let held = file.lock().unwrap();
        refuses("lock held").await;
        drop(held);

        std::fs::write(file.path(), "{broken").unwrap();
        refuses("corrupt").await;

        std::fs::remove_file(file.path()).unwrap();
        refuses("missing").await;
        std::fs::write(file.path(), &good).unwrap();

        // Permissions bind everyone but root, who reads and writes anyway.
        #[cfg(unix)]
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path, mode| {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
            };
            mode(file.path(), 0o000);
            refuses("unreadable").await;
            mode(file.path(), 0o600);

            // The file reads but cannot be replaced: the refresh is refused
            // and undone, while a tool call, which writes nothing, goes on.
            let folder = file.path().parent().unwrap().to_owned();
            mode(&folder, 0o500);
            let answer = connector.handle(refresh_with(&refresh)).await;
            mode(&folder, 0o700);
            assert_eq!(answer.status, 503, "publish failing");
            assert_eq!(
                std::fs::read(file.path()).unwrap(),
                good,
                "the old file stands"
            );

            // The file is replaced but its folder cannot be synced: the
            // refresh is refused, and the rotation it wrote is taken back
            // out, so a fresh read of the file, as after a restart, still
            // honours the refresh token the client holds.
            mode(&folder, 0o300);
            let answer = connector.handle(refresh_with(&refresh)).await;
            let kept = on_file(&file);
            mode(&folder, 0o700);
            assert_eq!(answer.status, 503, "sync failing");
            let form = [
                ("grant_type".to_owned(), "refresh_token".to_owned()),
                ("refresh_token".to_owned(), refresh.clone()),
            ];
            assert!(
                kept.refreshing(&form).is_some(),
                "the file still holds the refresh token the client has"
            );
        }

        let answer = connector.handle(refresh_with(&refresh)).await;
        assert_eq!(answer.status, 200, "the token was never spent");
        assert!(on_file(&file).grants.values().all(oauth::Grant::active));
    }

    /// A revoke that replaces the file but cannot sync its folder says the
    /// revocation is written and not durable, and how to finish. Run again
    /// while that lasts it says the same, keeping the first moment; once
    /// the state can be saved it publishes before it says done.
    #[cfg(unix)]
    #[test]
    fn a_revoke_not_made_durable_says_so_and_a_retry_finishes_it() {
        use std::os::unix::fs::PermissionsExt;
        // Root syncs a folder it cannot read all the same.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = StateFile::at(&dir.path().join("connector/state.json"));
        let mut store = Store::default();
        store.issue(
            &oauth::Consent {
                vendor: Vendor::Claude,
                client_id: "c".into(),
                agent_name: "unsynced".into(),
                generated: false,
                project: "/p/orchard".into(),
            },
            AgentIdentity {
                id: "a1".into(),
                name: "unsynced".into(),
                runtime: "claude".into(),
                project: "/p/orchard".into(),
            },
            Utc::now(),
        );
        file.publish(&file.lock().unwrap(), &store).unwrap();
        let folder = file.path().parent().unwrap().to_owned();
        let mode = |mode| {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        let first: chrono::DateTime<Utc> = "2026-09-17T22:00:00Z".parse().unwrap();

        mode(0o300);
        let unsynced = file.revoke("unsynced", first);
        let again = file.revoke("unsynced", first + chrono::Duration::hours(1));
        let kept = on_file(&file);
        mode(0o700);

        let said = unsynced.as_ref().unwrap_err().to_string();
        assert!(
            said.contains("written but not confirmed durable")
                && said.contains("agentdocker connector revoke a1"),
            "{said}"
        );
        let Err(state::RevokeError::NotDurable(revoked, state::StateError::Unsynced(_))) = unsynced
        else {
            panic!("{unsynced:?}")
        };
        assert!(!revoked.already);
        assert_eq!(revoked.at, first);
        assert_eq!(
            kept.grants[&revoked.grant_id].revoked_at(),
            Some(first),
            "the file holds the revocation, so the server refuses the grant"
        );
        let Err(state::RevokeError::NotDurable(retried, _)) = again else {
            panic!("a retry that could not publish said it was done: {again:?}")
        };
        assert!(retried.already);
        assert_eq!(retried.at, first);

        let finished = file
            .revoke("unsynced", first + chrono::Duration::hours(2))
            .unwrap();
        assert!(finished.already);
        assert_eq!(finished.at, first);
    }

    /// A metadata client whose admission the state cannot keep is told to
    /// try again, as registration and tokens are: a 503 page, not a
    /// refusal that reads as permanent; the same request then goes on.
    #[tokio::test]
    async fn a_metadata_client_is_told_to_try_again_when_the_state_cannot_be_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (connector, _mock, _down, file) = on_disk(dir.path(), vec![]);
        let fetcher: Arc<cimd::Fetcher> = Arc::new(|url: &str| {
            Ok(json!({
                "client_id": url,
                "client_name": "ChatGPT",
                "redirect_uris": ["https://chatgpt.com/connector_platform_oauth_redirect"],
                "token_endpoint_auth_method": "none",
            }))
        });
        let connector = connector.with_fetcher(fetcher);
        let authorize = || {
            get(&format!(
                "/authorize?response_type=code&client_id=https%3A%2F%2Fchatgpt.com%2Foauth%2Fclient.json&redirect_uri=https%3A%2F%2Fchatgpt.com%2Fconnector_platform_oauth_redirect&code_challenge={}&code_challenge_method=S256&state=s",
                oauth::s256(&"v".repeat(60))
            ))
        };

        let held = file.lock().unwrap();
        let answer = connector.handle(authorize()).await;
        drop(held);
        let body = String::from_utf8_lossy(&answer.body).into_owned();
        assert_eq!(answer.status, 503, "{body}");
        assert!(
            answer
                .headers
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("retry-after") && value == "5")
        );
        assert!(
            body.contains("Try again in a moment") && !body.contains("Only a client registered"),
            "{body}"
        );
        assert!(on_file(&file).clients.is_empty(), "nothing was admitted");

        assert_eq!(connector.handle(authorize()).await.status, 200);
    }

    /// `connector revoke` is durable and happens once: a fresh reader of
    /// the file sees it, as after a crash; revoking again keeps the moment
    /// and says it was already revoked; a name nobody has is not found,
    /// in a home where nothing ever connected too.
    #[test]
    fn a_revoke_is_durable_and_kept_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = StateFile::at(&dir.path().join("connector/state.json"));
        assert!(matches!(
            file.revoke("nobody", Utc::now()),
            Err(state::RevokeError::NoGrant(_))
        ));
        let mut store = Store::default();
        store.issue(
            &oauth::Consent {
                vendor: Vendor::Claude,
                client_id: "c".into(),
                agent_name: "kept-once".into(),
                generated: false,
                project: "/p/orchard".into(),
            },
            AgentIdentity {
                id: "a1".into(),
                name: "kept-once".into(),
                runtime: "claude".into(),
                project: "/p/orchard".into(),
            },
            Utc::now(),
        );
        file.publish(&file.lock().unwrap(), &store).unwrap();
        let first: chrono::DateTime<Utc> = "2026-09-17T22:00:00Z".parse().unwrap();
        let revoked = file.revoke("kept-once", first).unwrap();
        assert!(!revoked.already);
        assert_eq!(revoked.agent_id, "a1");
        let fresh = StateFile::at(file.path());
        assert_eq!(
            on_file(&fresh).grants[&revoked.grant_id].revoked_at(),
            Some(first)
        );
        let bytes = std::fs::read(file.path()).unwrap();
        let again = file
            .revoke("a1", first + chrono::Duration::hours(1))
            .unwrap();
        assert!(again.already);
        assert_eq!(again.at, first);
        assert_eq!(
            std::fs::read(file.path()).unwrap(),
            bytes,
            "nothing rewritten"
        );
    }

    /// The daemon's half of a revoke keeps the class of what happened in
    /// the exit status; done is finished now, already over, or unknown.
    #[test]
    fn each_daemon_answer_to_a_revoke_keeps_its_exit_class() {
        use crate::client::exit_code_for;
        let error = |code| {
            Ok(Response::Error {
                code,
                message: "said".into(),
                details: None,
            })
        };
        let over = || {
            let Response::Agent { mut agent } = live_agent("over") else {
                unreachable!()
            };
            agent.status = AgentStatus::Exited { code: Some(0) };
            Ok(Response::Agent { agent })
        };
        for (deregister, inspect) in [
            (Ok(live_agent("done")), None),
            (Ok(Response::Ok), None),
            (error(ErrorCode::NotFound), None),
            (error(ErrorCode::Invalid), Some(over())),
            (error(ErrorCode::Invalid), Some(error(ErrorCode::NotFound))),
        ] {
            assert!(daemon_half("agent (a1)", deregister, inspect).is_ok());
        }
        for (deregister, inspect, class) in [
            (
                error(ErrorCode::Invalid),
                Some(Ok(live_agent("managed"))),
                2,
            ),
            (error(ErrorCode::Forbidden), None, 5),
            (error(ErrorCode::IdentityMismatch), None, 5),
            (error(ErrorCode::Paused), None, 5),
            (error(ErrorCode::Conflict), None, 4),
            (error(ErrorCode::Internal), None, 1),
            (error(ErrorCode::Unconfirmed), None, 1),
            (error(ErrorCode::Unavailable), None, 6),
            (
                Ok(Response::Agents {
                    agents: vec![],
                    aliases: Default::default(),
                }),
                None,
                1,
            ),
            (Err(anyhow!("connection reset")), None, 1),
        ] {
            let failed = daemon_half("agent (a1)", deregister, inspect).unwrap_err();
            let said = format!("{failed:#}");
            assert!(said.starts_with("agent (a1): access revoked; "), "{said}");
            assert_eq!(exit_code_for(&failed), class, "{said}");
        }
    }

    #[cfg(unix)]
    fn fake_tailscale_for_uninstall(dir: &Path, serving: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let state = dir.join("serving");
        std::fs::write(&state, serving).unwrap();
        let script = r#"#!/bin/sh
echo "$*" >> @LOG@
case "$1" in
serve)
  t=$(cat @STATE@)
  if [ -n "$t" ]; then
    printf '{"Web":{"mac.tail1.ts.net:%s":{"Handlers":{"/":{"Proxy":"%s"}}}}}\n' "${t%% *}" "${t#* }"
  else
    echo '{}'
  fi ;;
funnel)
  if [ "$3" = off ]; then
    : > @STATE@
  fi ;;
esac
exit 0
"#
        .replace("@LOG@", &dir.join("calls.log").display().to_string())
        .replace("@STATE@", &state.display().to_string());
        let bin = dir.join("tailscale");
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn teardown_funnel_after_uninstall_clears_matching_stale_and_spares_foreign_or_live() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let dead_pid = 999_999_001;

        // 1. Dry run previews without calling tailscale or deleting funnel.json.
        let ts1_dir = dir.path().join("ts1");
        std::fs::create_dir_all(&ts1_dir).unwrap();
        let ts1 = fake_tailscale_for_uninstall(&ts1_dir, "443 http://127.0.0.1:41234");
        agentdocker_host::connector::write_funnel(
            &home,
            &agentdocker_host::connector::FunnelRecord {
                pid: dead_pid,
                https_port: 443,
                target: "127.0.0.1:41234".into(),
                process_started_at: None,
            },
        )
        .unwrap();
        teardown_funnel_after_uninstall(&home, Some(&ts1), true)
            .await
            .unwrap();
        assert!(agentdocker_host::connector::read_funnel(&home).is_some());
        assert!(!ts1_dir.join("calls.log").exists());

        // 2. Real teardown clears matching Funnel, removes funnel.json AND stale serve.json.
        agentdocker_host::connector::write_status(
            &home,
            &service::Serving {
                pid: dead_pid,
                public_url: "https://mac.tail1.ts.net".into(),
                authorize_url: None,
                bind: "127.0.0.1:41234".into(),
                default_project: None,
                pairing_code: "ABCDE-FGHJK".into(),
                started_at: Utc::now(),
                tunnel: None,
                allowlist_prefixes: 0,
                process_started_at: None,
            },
        )
        .unwrap();
        teardown_funnel_after_uninstall(&home, Some(&ts1), false)
            .await
            .unwrap();
        let log1 = std::fs::read_to_string(ts1_dir.join("calls.log")).unwrap();
        assert!(log1.contains("funnel --https=443 off"), "{log1}");
        assert!(agentdocker_host::connector::read_funnel(&home).is_none());
        assert!(agentdocker_host::connector::read_status(&home).is_none());

        // 3. Foreign target on the same port is NOT turned off (spared), while our stale record goes.
        let ts2_dir = dir.path().join("ts2");
        std::fs::create_dir_all(&ts2_dir).unwrap();
        let ts2 = fake_tailscale_for_uninstall(&ts2_dir, "443 http://127.0.0.1:9999");
        agentdocker_host::connector::write_funnel(
            &home,
            &agentdocker_host::connector::FunnelRecord {
                pid: dead_pid,
                https_port: 443,
                target: "127.0.0.1:41234".into(),
                process_started_at: None,
            },
        )
        .unwrap();
        teardown_funnel_after_uninstall(&home, Some(&ts2), false)
            .await
            .unwrap();
        let log2 = std::fs::read_to_string(ts2_dir.join("calls.log")).unwrap();
        assert!(!log2.contains("funnel --https=443 off"), "{log2}");
        assert_eq!(
            std::fs::read_to_string(ts2_dir.join("serving")).unwrap(),
            "443 http://127.0.0.1:9999"
        );
        assert!(agentdocker_host::connector::read_funnel(&home).is_none());

        // 4. Live connector PID (current process) is left untouched with its funnel.json intact.
        let ts3_dir = dir.path().join("ts3");
        std::fs::create_dir_all(&ts3_dir).unwrap();
        let ts3 = fake_tailscale_for_uninstall(&ts3_dir, "443 http://127.0.0.1:41234");
        let live_pid = std::process::id();
        agentdocker_host::connector::write_funnel(
            &home,
            &agentdocker_host::connector::FunnelRecord {
                pid: live_pid,
                https_port: 443,
                target: "127.0.0.1:41234".into(),
                process_started_at: agentdocker_host::procinfo::start_time(live_pid),
            },
        )
        .unwrap();
        teardown_funnel_after_uninstall(&home, Some(&ts3), false)
            .await
            .unwrap();
        assert!(!ts3_dir.join("calls.log").exists());
        assert!(agentdocker_host::connector::read_funnel(&home).is_some());
    }
}
