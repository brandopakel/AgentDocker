//! `agentdocker`: command-line client for `agentd`, and `agentd` itself.
//!
//! One executable is both programs. Invoked as `agentd` (the link packages
//! ship beside `agentdocker`), or as `agentdocker daemon run`, it is the
//! daemon; otherwise the CLI. See [`agentdocker_host::program`].
// The MCP tool schemas are one `json!` each; the board's are deep.
#![recursion_limit = "256"]

mod agentfile;
mod agy;
mod attach;
mod client;
mod codex_input;
mod connector;
mod console;
mod crew;
mod desktop;
mod emission;
mod format;
mod gate;
mod gate_runs;
mod git_hook;
#[cfg(test)]
mod guide_lists;
mod guided;
#[cfg(test)]
mod help_tests;
mod hooks;
mod input_status;
mod mcp;
mod opencode_plugin;
mod out;
mod provider_status;
mod pty_channel;
mod reconnect;
mod repo;
mod rtk;
mod secret_review;
mod sender;
mod service;
mod setup;
mod skill;
mod teams;
mod top;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use agentdocker_core::contest::Direction;
use agentdocker_core::multiplexer::Session;
use agentdocker_core::readiness::{self, Decision};
use agentdocker_core::{
    Activity, AgentActivity, AgentRecord, AgentSpec, Contest, ContestId, DiscoveredProcess, HUMAN,
    Lease, LeaseId, LeaseMode, Measure, MessageId, Metric, Request, Response, Standing, VcsState,
    protocol::DEFAULT_LEASE_TTL_SECS,
};
use agentdocker_core::{Change, ProjectRef};
use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};

use crate::client::Client;

#[derive(Parser)]
#[command(
    name = "agentdocker",
    version,
    max_term_width = 100,
    about = "Docker-style control plane for AI agents",
    propagate_version = true
)]
struct Cli {
    /// Socket of the agentd daemon.
    #[arg(
        long,
        global = true,
        env = "AGENTDOCKER_SOCKET",
        hide_env_values = true
    )]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Guided arrow-key terminal launcher: pick a role and tool, set up
    /// wiring if needed, and start the session with its role and idle wake.
    #[command(about = "Choose a role and tool, then start a session", long_about)]
    Start(guided::StartArgs),
    /// Report provider availability or resume delivery after checking a limit.
    #[command(
        about = "Check a provider or resume delivery after a limit",
        long_about
    )]
    Provider(provider_status::ProviderArgs),
    /// Preview a legacy identity repair; apply its exact plan only with daemon and sessions stopped.
    #[command(
        hide = true,
        override_usage = "agentdocker identity-repair [OPTIONS] --home <HOME>\n       --keep <KEEP> --retire <RETIRE>"
    )]
    IdentityRepair {
        #[arg(long)]
        home: PathBuf,
        #[arg(long)]
        keep: String,
        #[arg(long)]
        retire: String,
        #[arg(long, value_name = "PLAN_SHA256")]
        apply: Option<String>,
    },
    /// Print the portable coordination SKILL.md without connecting to a daemon.
    #[command(about = "Print the portable AgentDocker SKILL.md", long_about)]
    Skill,
    /// Check that agentd is reachable.
    Ping,
    /// Build an image with an explicit engine and retain immutable input provenance.
    #[command(about = "Build a container image and record its inputs", long_about)]
    ImageBuild {
        #[arg(long)]
        /// Container engine: docker or podman (required; no fallback).
        #[arg(help = "Required container engine", long_help)]
        engine: agentdocker_core::ContainerEngine,
        #[arg(long)]
        /// Docker context or Podman connection name.
        connection: Option<String>,
        /// Local directory to capture as build context (maximum 256 MiB).
        #[arg(help = "Local directory to use as build context", long_help)]
        context: PathBuf,
        #[arg(short = 'f', long, default_value = "Containerfile")]
        /// Recipe path relative to the context.
        file: PathBuf,
        #[arg(long, default_value_t = 600)]
        /// Engine build timeout in seconds (1–3600).
        timeout: u64,
        #[arg(long)]
        /// Print the complete JSON record instead of only its ID.
        #[arg(help = "Print the full record as JSON", long_help)]
        json: bool,
    },
    /// List retained image build records, including finished sessions.
    #[command(about = "List saved image builds", long_about)]
    Images,
    /// Create a new linked checkout and branch without changing existing
    /// files. With no path it goes in the project's own worktrees folder,
    /// in a folder named for the branch.
    #[command(about = "Create a linked checkout on a new branch", long_about)]
    WorktreeCreate {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        agent: String,
        /// Where the new checkout goes, when not in the project's
        /// worktrees folder (`.agentdocker/worktrees/<branch>` inside the
        /// project, unless the daemon's `[worktrees] dir` says otherwise).
        /// Outside the checkout, or inside that folder.
        #[arg(help = "Directory for the new checkout", long_help)]
        path: Option<String>,
        #[arg(long, value_name = "NAME")]
        /// Name of the new branch.
        branch: String,
        /// Start point: a branch, tag or commit (default: this session's HEAD).
        #[arg(help = "Branch, tag or commit to start from", long_help)]
        #[arg(long)]
        from: Option<String>,
        /// A directory of this checkout to seed the new one with, such as
        /// `target` or `node_modules` (repeatable): cloned copy-on-write
        /// where the filesystem can (APFS, reflink), else copied; not on
        /// Windows yet.
        #[arg(help = "Directory to copy into the new checkout", long_help)]
        #[arg(long = "seed-build", value_name = "DIR")]
        seed_build: Vec<String>,
    },
    /// What the post-commit hook of a worktree AgentDocker created runs:
    /// report the commit just made there, so the daemon keeps it as the
    /// authorship of the agent whose session made it.
    #[command(hide = true)]
    ReportCommit {
        /// The worktree's witness file, in its own git directory.
        #[arg(help = "Witness file in the worktree's Git directory", long_help)]
        #[arg(long)]
        witness: PathBuf,
    },
    /// Commit this agent's checkout, journaled and attributed to it
    #[command(about = "Commit changes and record which agent made them", long_about)]
    Commit {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        #[arg(
            help = "Agent name, ID or unique prefix",
            long_help = "Agent id, name or unique prefix (defaults to this session)."
        )]
        agent: String,
        #[arg(short, long)]
        #[arg(help = "The commit message.")]
        message: String,
        #[arg(short, long)]
        #[arg(
            help = "Stage tracked changes and deletions first",
            long_help = "Stage tracked modifications and deletions first, as `git commit -a` does."
        )]
        all: bool,
        #[arg(long)]
        #[arg(
            help = "Push the branch after committing",
            long_help = "Push the branch to its upstream once the commit is made."
        )]
        push: bool,
    },
    /// Show tracked changes in this agent's checkout.
    WorktreeDiff {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        agent: String,
    },
    /// Remove a worktree that is done with: an ended session's own
    /// (`worktree-remove <agent>`), or, asked by a running agent of the
    /// project, one nobody works in, named with `--path` or `--branch`.
    /// The worktree must be clean, and its branch is deleted only when
    /// git considers it merged.
    #[command(about = "Remove a clean worktree nobody is using", long_about)]
    WorktreeRemove {
        /// The ended session whose worktree goes: agent id, name or
        /// unique prefix.
        #[arg(help = "Ended session whose worktree to remove", long_help)]
        #[arg(
            required_unless_present_any = ["path", "branch"],
            conflicts_with_all = ["path", "branch"]
        )]
        agent: Option<String>,
        /// The worktree at this path.
        #[arg(long, conflicts_with = "branch")]
        path: Option<String>,
        /// The worktree that has this branch checked out.
        #[arg(long)]
        branch: Option<String>,
        /// Who asks, with `--path` or `--branch`: agent id, name or unique
        /// prefix (defaults to this session).
        #[arg(help = "Agent making the request", long_help)]
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// Inspect or clean what AgentDocker has put in a git repository
    /// (witness hook, `.git/info/exclude`, worktrees, crash probes, and
    /// repo-local setup).
    #[command(
        about = "Inspect or remove AgentDocker files in a Git repository",
        long_about
    )]
    Repo(repo::RepoArgs),
    /// What an agent's branch would bring to the branch in the project's
    /// main checkout: its commits and files, and what stops a merge now.
    #[command(
        about = "Preview an agent's commits, files and merge blockers",
        long_about
    )]
    ReviewBranch {
        /// Agent id, name or unique prefix.
        agent: String,
        /// Print the diff too.
        #[arg(long)]
        patch: bool,
        #[arg(long)]
        json: bool,
    },
    /// Merge an agent's branch into the branch in the project's main
    /// checkout with a merge commit. Refused, with nothing changed, when its
    /// work is not committed, the main checkout has uncommitted changes,
    /// it would conflict, someone holds files there, or its branch moved
    /// since `review-branch` (pass the head it printed).
    #[command(about = "Merge an agent's branch into the main checkout", long_about)]
    MergeBranch {
        /// Agent id, name or unique prefix.
        agent: String,
        /// The head `review-branch` showed; the merge is refused if it moved.
        #[arg(help = "Commit shown by review-branch", long_help)]
        #[arg(long)]
        head: String,
    },
    /// Preview or prepare an uncommitted merge of validated source code.
    #[command(about = "Preview or prepare a merge of validated code", long_about)]
    Integrate {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        agent: String,
        /// Source worktree path containing the validated commit.
        #[arg(help = "Worktree containing the validated code", long_help)]
        source: String,
        #[arg(long, value_name = "ID")]
        /// Passing validation identifier for the source checkout.
        #[arg(help = "Passing validation for the source", long_help)]
        validation: String,
        #[arg(long)]
        /// Prepare an uncommitted merge and retain the target lease for review.
        #[arg(help = "Prepare the merge without committing", long_help)]
        apply: bool,
    },
    /// Issue a scoped container credential; the secret is written to a new private file.
    #[command(about = "Issue a credential for container access", long_about)]
    GrantAccess {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        agent: String,
        #[arg(long, default_value = "/workspace")]
        /// Checkout mount path inside the container.
        container_root: String,
        #[arg(long, default_value_t = 3600)]
        /// Credential lifetime in seconds (1–86400).
        ttl: u64,
        #[arg(long)]
        /// New private file in which to store the credential.
        #[arg(help = "New private file for the credential", long_help)]
        token_file: PathBuf,
    },
    /// Revoke container access without prematurely releasing a live writer's leases.
    #[command(about = "Revoke container access", long_about)]
    RevokeAccess { grant: String },
    /// Persist task context and content identity before an optional lease release.
    #[command(about = "Save the task context and a record of the code", long_about)]
    Checkpoint(CheckpointArgs),
    /// Inspect or explicitly accept a verified session handoff.
    Resume {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        #[arg(
            help = "Agent name, ID or unique prefix",
            long_help = "Agent id, name or unique prefix (defaults to this session)."
        )]
        agent: String,
        checkpoint: String,
        #[arg(long)]
        #[arg(
            help = "Accept the handoff after checking the content",
            long_help = "Accept this handoff after verifying unchanged content."
        )]
        acknowledge: bool,
    },
    /// List persisted checkpoints, including finished sessions; `prune` forgets old ones.
    #[command(about = "List saved checkpoints or prune old ones", long_about)]
    Checkpoints {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        #[arg(
            help = "Agent name, ID or unique prefix",
            long_help = "Agent id, name or unique prefix (defaults to this session)."
        )]
        agent: Option<String>,
        /// Every checkpoint, whoever wrote it, whatever --as or the session
        /// says: the way to read one whose author's record is forgotten.
        #[arg(help = "Include every agent's checkpoints", long_help)]
        #[arg(long)]
        all: bool,
        #[command(subcommand)]
        action: Option<CheckpointAction>,
    },
    /// Hand this agent's work to another: a checkpoint addressed to it, with leases, reads, changes, diff, unread messages and journal bundled around it.
    #[command(about = "Pass work to another agent with a checkpoint", long_about)]
    Handoff(HandoffArgs),
    /// List handoffs for --as or AGENTDOCKER_AGENT_ID; all when neither is set.
    #[command(about = "List handoffs for one agent or all agents", long_about)]
    Handoffs {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        /// Agent id, name or unique prefix.
        agent: Option<String>,
    },
    /// Write this agent's work as a bundle nobody is addressed to yet, as JSON on stdout, to carry to another host.
    #[command(about = "Export this agent's work as a JSON bundle", long_about)]
    Export {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        agent: String,
        #[arg(long)]
        /// What whoever imports it should continue.
        task: Option<String>,
        #[arg(long)]
        /// Anything the daemon does not already know.
        note: Option<String>,
    },
    /// Bring an exported bundle here for an agent, from a file or stdin; it is then accepted with `resume`.
    #[command(
        about = "Import an agent's bundle from a file or standard input",
        long_about
    )]
    Import {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        agent: String,
        /// Bundle JSON file (default: stdin).
        file: Option<PathBuf>,
    },
    /// Execute a check and retain its command, log, and before/after code fingerprints.
    #[command(
        about = "Run a check and save its log and code fingerprints",
        long_about
    )]
    Validate {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        #[arg(
            help = "Agent name, ID or unique prefix",
            long_help = "Agent id, name or unique prefix (defaults to this session)."
        )]
        agent: String,
        #[arg(long, default_value_t = 300)]
        #[arg(help = "Maximum validation runtime in seconds (1–600).")]
        timeout: u64,
        #[arg(required = true, trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// List retained validation evidence for a session.
    Validations {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        #[arg(
            help = "Agent name, ID or unique prefix",
            long_help = "Agent id, name or unique prefix (defaults to this session)."
        )]
        agent: String,
    },
    /// Record content immediately before reading files or searching a directory.
    #[command(about = "Record files or directories before reading them", long_about)]
    Observe {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        #[arg(
            help = "Agent name, ID or unique prefix",
            long_help = "Agent id, name or unique prefix (defaults to this session)."
        )]
        agent: String,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Verify retained observations against current physical content.
    #[command(about = "Check whether observed files have changed", long_about)]
    Stale {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        #[arg(
            help = "Agent name, ID or unique prefix",
            long_help = "Agent id, name or unique prefix (defaults to this session)."
        )]
        agent: String,
        paths: Vec<String>,
    },
    /// Show durable read observations for a session.
    Reads {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        #[arg(
            help = "Agent name, ID or unique prefix",
            long_help = "Agent id, name or unique prefix (defaults to this session)."
        )]
        agent: String,
    },
    /// List agents (live ones by default), grouped by project.
    Ps {
        /// Include finished agents.
        #[arg(short, long)]
        all: bool,
        /// Only agents in this project: an id (or unique prefix), or a path
        /// inside it such as `.`.
        #[arg(help = "List agents in this project", long_help)]
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        /// Only agents carrying this label (repeatable).
        #[arg(short = 'l', long = "label", value_name = "KEY=VALUE")]
        labels: Vec<String>,
        /// Do not look for running agent processes nobody registered.
        #[arg(help = "Skip discovery of unregistered agents", long_help)]
        #[arg(long)]
        no_discover: bool,
        /// Show input readiness and reconnect guidance for sessions needing attention.
        #[arg(help = "Show input readiness and reconnect advice", long_help)]
        #[arg(long)]
        input_details: bool,
        #[command(flatten)]
        look: out::Look,
    },
    /// Find running agent processes (Claude Code, Codex, ...) nobody registered.
    #[command(
        about = "Find running agent processes nobody has registered",
        long_about
    )]
    Discover,
    /// The ledger: file changes seen in a project, with who held each file.
    #[command(about = "Show file changes and who held each file", long_about)]
    Changes {
        /// Project: an id prefix or a path inside it (default: current directory).
        #[arg(help = "Project ID prefix or path", long_help)]
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        /// Only entries after this sequence number.
        #[arg(long)]
        since: Option<u64>,
        /// Only this file, or everything beneath a directory.
        #[arg(help = "File or directory to include", long_help)]
        #[arg(long)]
        path: Option<String>,
        /// Only changes attributed to this agent.
        #[arg(long)]
        agent: Option<String>,
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: usize,
    },
    /// Paths changed in more than one checkout of a project: what will collide when the branches meet.
    #[command(about = "Find paths changed in more than one checkout", long_about)]
    Overlap {
        /// Project: an id prefix or a path inside it (default: current directory).
        #[arg(help = "Project ID prefix or path", long_help)]
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        /// Only ledger entries after this sequence number.
        #[arg(long)]
        since: Option<u64>,
        /// Only overlaps involving this agent's checkout.
        #[arg(
            long = "as",
            env = "AGENTDOCKER_AGENT_ID",
            hide_env_values = true,
            value_name = "AGENT"
        )]
        agent: Option<String>,
    },
    /// Who changed a file, oldest first.
    Blame {
        path: String,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Register a running process found by `discover`, by pid. From
    /// inside an agent's session only a process it may name, as `register
    /// --pid` does; from your own terminal or the app, any.
    #[command(about = "Register a running process by its process ID", long_about)]
    Adopt {
        #[arg(required_unless_present = "all")]
        pid: Option<u32>,
        /// Register every process `discover` finds.
        #[arg(long, conflicts_with = "pid")]
        all: bool,
        /// Agent name (default: <runtime>-<pid>).
        #[arg(long, conflicts_with = "all")]
        name: Option<String>,
        /// Runtime (default: recognised from the command line, else custom).
        #[arg(help = "Runtime to use", long_help)]
        #[arg(long, conflicts_with = "all")]
        runtime: Option<String>,
    },
    /// What you can read: every conversation with its unread count, newest first.
    #[command(about = "List conversations and their unread counts", long_about)]
    Conversations {
        /// Project: an id prefix or a path inside it (default: everywhere).
        #[arg(help = "Project ID prefix or path", long_help)]
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        /// Read as this agent rather than as yourself.
        #[arg(
            long = "as",
            env = "AGENTDOCKER_AGENT_ID",
            hide_env_values = true,
            value_name = "AGENT"
        )]
        agent: Option<String>,
    },
    /// Where one of your messages stands with each agent it was queued for:
    /// answered, delivered, received by the model, shown to its session, or
    /// why it is still waiting. Never "read": nothing says a model read it.
    #[command(about = "Check delivery of a message to each recipient", long_about)]
    Delivery {
        /// The message id `send` printed.
        message: String,
        #[arg(long)]
        json: bool,
    },
    /// The archived messages of one conversation, oldest first.
    History {
        /// `everyone:<project>`, `all`, `channel:<id>`, `dm:<a>:<b>` or `notices:<agent>`, as `conversations` lists them.
        #[arg(help = "Conversation to read", long_help)]
        conversation: String,
        /// Only messages before this archive sequence, for paging back.
        #[arg(help = "Show messages before this sequence number", long_help)]
        #[arg(long)]
        before: Option<u64>,
        /// How many, at most.
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Mark the conversation read through the last message shown.
        #[arg(help = "Mark the conversation read up to this point", long_help)]
        #[arg(long)]
        read: bool,
        /// Read as this agent rather than as yourself: `--read` then moves
        /// that agent's cursor, never the person's.
        #[arg(help = "Read as this agent", long_help)]
        #[arg(
            long = "as",
            env = "AGENTDOCKER_AGENT_ID",
            hide_env_values = true,
            value_name = "AGENT"
        )]
        agent: Option<String>,
    },
    /// A thread: one message and the replies under it.
    Thread {
        /// The root message id.
        message: String,
        /// Only replies after this archive sequence, for paging.
        #[arg(help = "Show replies after this sequence number", long_help)]
        #[arg(long)]
        after: Option<u64>,
        /// How many replies, at most.
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Search the archived messages.
    Search {
        query: String,
        /// Project: an id prefix or a path inside it (default: everywhere).
        #[arg(help = "Project ID prefix or path", long_help)]
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        /// Search as this agent rather than as yourself: only what it could list.
        #[arg(help = "Search messages available to this agent", long_help)]
        #[arg(
            long = "as",
            env = "AGENTDOCKER_AGENT_ID",
            hide_env_values = true,
            value_name = "AGENT"
        )]
        agent: Option<String>,
        /// How many matches, at most.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// The rooms agents share when they turn out to be on the same work: who is in them, and how the reviews stand.
    #[command(about = "List channels, their members and review status", long_about)]
    Channels {
        /// Project: an id prefix or a path inside it (default: the agent's own).
        #[arg(help = "Project ID prefix or path", long_help)]
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        /// Include closed channels that have not been pruned.
        #[arg(help = "Include closed channels", long_help)]
        #[arg(long)]
        all: bool,
        /// Only channels this agent is in.
        #[arg(
            long = "as",
            env = "AGENTDOCKER_AGENT_ID",
            hide_env_values = true,
            value_name = "AGENT"
        )]
        agent: Option<String>,
    },
    /// Open, close, or prune a channel.
    Channel(ChannelArgs),
    /// The board of work: cards in columns, pulled by agents one at a time.
    #[command(about = "Manage work on the project board", long_about)]
    Task(TaskArgs),
    /// A project's plans: specs in Markdown that cards carry out.
    #[command(
        about = "Manage project plans and the cards that carry them out",
        long_about
    )]
    Plan(PlanArgs),
    /// A project's memory: facts its agents and the person keep for each
    /// other, said to every new session in the project.
    #[command(about = "Manage facts shared across project sessions", long_about)]
    Memory(MemoryArgs),
    /// Where the work stands in a project, from AgentDocker's own records:
    /// the cards left open, the newest checkpoints, the questions waiting on
    /// the person and the leases held. A session is told it at its start;
    /// an agent reads its own project's, the person any project's.
    #[command(about = "Summarize work in progress in a project", long_about)]
    Brief {
        /// All of it, not the first 16 KiB, with up to 2,000 open pull
        /// requests asked of GitHub rather than 100.
        #[arg(help = "Show the full brief and check more pull requests", long_help)]
        #[arg(long)]
        all: bool,
        /// The brief as JSON, exactly what the text is made from.
        #[arg(help = "Print the brief as JSON", long_help)]
        #[arg(long)]
        json: bool,
        /// For the person: the project, by id or a path in it (this
        /// directory's by default).
        #[arg(help = "Project ID or path", long_help)]
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// A project's files, kept beside the work and linked to cards.
    #[command(about = "Manage project files and link them to cards", long_about)]
    File(FileArgs),
    /// The webhook sinks in agentd.toml: what each attempt to post came to.
    #[command(about = "Show the results of webhook delivery attempts", long_about)]
    Webhook(WebhookArgs),
    /// Ask the other members of a channel to review this agent's work.
    #[command(about = "Ask other channel members to review your work", long_about)]
    ReviewRequest {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        agent: String,
        /// Channel id or unique prefix.
        channel: String,
        #[arg(long)]
        /// Anything the reviewers should know before they look.
        #[arg(help = "Note for the reviewers", long_help)]
        note: Option<String>,
    },
    /// Give a verdict on another member's work. Requested changes block it; approvals settle it.
    #[command(about = "Give a verdict on another channel member's work", long_about)]
    Review {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        agent: String,
        /// Channel id or unique prefix.
        channel: String,
        #[arg(long)]
        /// Whose work (default: the only other member).
        of: Option<String>,
        #[arg(long, group = "verdict")]
        /// Good to land.
        approve: bool,
        #[arg(long, group = "verdict")]
        /// Not yet; say what to change in the note.
        changes: bool,
        #[arg(long, group = "verdict")]
        /// Neither approves nor blocks.
        comment: bool,
        /// What you want to say.
        note: Option<String>,
    },
    /// Give your verdict on a branch at the commit you read. An approval counts at the gate for the roles you hold; any later commit makes it stale.
    #[command(about = "Record a review verdict on a specific commit", long_about)]
    Verdict(gate::VerdictArgs),
    /// Every retained verdict on a branch or pull request, oldest first: its word, commit, reviewer, counts and what it kept of the reviewer's model.
    #[command(
        about = "List review verdicts for a branch or pull request",
        long_about
    )]
    Verdicts(gate::VerdictsArgs),
    /// The retained receipts of commits witnessed on a branch or pull request's branch: who wrote each, how the daemon named them, and what the receipts cannot establish.
    #[command(
        about = "Show who made each commit witnessed by the daemon",
        long_about
    )]
    Authorship(gate::AuthorshipArgs),
    /// Whether a pull request or branch may land: approved at its head as it is now. Exits 1 when not.
    #[command(about = "Check whether a pull request or branch can merge", long_about)]
    Gate(gate::GateArgs),
    /// Record a local gate run (scripts/verify.sh does this when it ends).
    #[command(about = "Record a local verification run", long_about)]
    GateRun {
        #[command(subcommand)]
        command: gate_runs::GateRunCommand,
    },
    /// The local gate runs recorded, newest first: each its runner's report of what it ran, how it ended and on which head.
    #[command(about = "List recorded verification runs, newest first", long_about)]
    GateRuns(gate_runs::GateRunsArgs),
    /// The agent tools installed on this machine — CLI, version, apps — their support tier, and whether AgentDocker is wired into each.
    #[command(
        about = "List installed agent tools and their capabilities",
        long_about
    )]
    Runtimes {
        /// Print the runtime inventory as JSON, including `support_tier` and `missing_capabilities`.
        #[arg(help = "Print the runtime inventory as JSON", long_help)]
        #[arg(long)]
        json: bool,
    },
    /// Open the desktop app: a native window over the same socket, showing agents, runtimes, the journal, leases and events.
    #[command(about = "Open the AgentDocker desktop app", long_about)]
    Ui,
    /// Install, inspect or roll back the native desktop for this user.
    #[command(about = "Install, inspect or roll back the desktop app", long_about)]
    Desktop(desktop::DesktopArgs),
    /// Connect this terminal to a managed agent's. Ctrl-] detaches and leaves it running.
    #[command(
        about = "Connect this terminal to a managed agent's terminal",
        long_about
    )]
    Attach {
        /// Agent id, name or unique prefix.
        agent: String,
    },
    /// Connect installed agent tools, retaining a private receipt for review and undo.
    #[command(about = "Connect installed agent tools to AgentDocker", long_about)]
    #[command(group(clap::ArgGroup::new("guided").args(["preview", "apply", "undo", "health", "list", "show"])))]
    Setup {
        /// Runtimes to set up (default: every installed one); see `runtimes`.
        #[arg(help = "Runtimes to set up", long_help)]
        runtimes: Vec<String>,
        /// Say what would change without changing it.
        #[arg(long)]
        dry_run: bool,
        /// Save a private, reviewable plan without changing provider configuration.
        #[arg(help = "Save a setup plan without applying it", long_help)]
        #[arg(long, conflicts_with_all = ["dry_run", "apply", "undo", "health"])]
        preview: bool,
        /// Apply exactly this saved plan; refuse changed provider configuration.
        #[arg(help = "Apply the saved plan if still current", long_help)]
        #[arg(long, conflicts_with_all = ["dry_run", "runtimes", "undo", "health"])]
        apply: Option<String>,
        /// Undo this plan only where its configuration is still unchanged.
        #[arg(help = "Undo unchanged parts of a saved plan", long_help)]
        #[arg(long, conflicts_with_all = ["dry_run", "runtimes", "health"])]
        undo: Option<String>,
        /// Check inventory wiring and the daemon connection; no provider/model call.
        #[arg(help = "Check tool setup and the daemon connection", long_help)]
        #[arg(long, conflicts_with = "dry_run")]
        health: bool,
        /// List saved plans, including interrupted setup operations.
        #[arg(help = "List saved setup plans", long_help)]
        #[arg(long, conflicts_with_all = ["dry_run", "runtimes"])]
        list: bool,
        /// Show a saved plan without changing provider configuration.
        #[arg(help = "Show a saved plan", long_help)]
        #[arg(long, conflicts_with_all = ["dry_run", "runtimes"])]
        show: Option<String>,
        /// Print a machine-readable plan or health report without configuration secrets.
        #[arg(help = "Print the plan or health report as JSON", long_help)]
        #[arg(long, conflicts_with = "dry_run")]
        json: bool,
        /// Preview guided start and idle wake for `claude`, `codex` and `agy`. Run `agentdocker setup --apply <id>` to install the wrappers in your shell's startup file.
        #[arg(help = "Preview guided start and idle wake in the shell", long_help)]
        #[arg(long, conflicts_with_all = ["dry_run", "runtimes", "health", "list", "show"])]
        shell: bool,
        /// Plan a marked block in this repository's git `pre-commit` hook that refuses a commit over a path another live agent holds; `--apply <id>` installs it, `--undo <id>` takes it back. A daemon that cannot be reached lets the commit through. With `--remove`, takes the block out at once.
        #[arg(help = "Plan a Git hook to check leases before commits", long_help)]
        #[arg(long, conflicts_with_all = ["dry_run", "runtimes", "health", "list", "show", "shell"])]
        git_hook: bool,
        /// Take AgentDocker's wiring out of the tools (all, or those named): MCP entries, hooks, skills, the OpenCode plugin and the shell block; with `--git-hook`, this repository's pre-commit block. Only entries that run AgentDocker go; `--preview` saves the plan first, `--undo` puts it back.
        #[arg(help = "Remove AgentDocker setup from tools", long_help)]
        #[arg(long, conflicts_with_all = ["dry_run", "apply", "undo", "health", "list", "show", "shell"])]
        remove: bool,
        /// Say what of AgentDocker's is still in the tools' files (all, or those named): what `--remove` would take out, and what it would find and leave, with why. Changes nothing, saves nothing, and exits 1 when anything is left.
        #[arg(help = "Show what remains in tool configuration", long_help)]
        #[arg(long, conflicts_with_all = ["dry_run", "preview", "apply", "undo", "health", "list", "show", "shell", "git_hook", "remove", "agent"])]
        leftovers: bool,
        /// Docker Agent only: the agent YAML file to add AgentDocker's MCP toolset to (its default agent, the one `docker agent run` runs: `root`, else the first), or to take it out of with `--remove`. Docker Agent reads MCP servers from each agent's file, so `setup docker-agent` needs one.
        #[arg(help = "Docker Agent YAML file to configure", long_help)]
        #[arg(long, value_name = "FILE", conflicts_with_all = ["apply", "undo", "health", "list", "show", "shell"])]
        agent: Option<PathBuf>,
    },
    /// Launch a command as a supervised agent and print its id.
    Run(RunArgs),
    /// Announce an already-running process as an agent and print its id.
    #[command(about = "Register a running process as an agent", long_about)]
    Register(RegisterArgs),
    /// Mark an externally managed agent as finished.
    Deregister {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
    },
    /// Give an agent a role, so `role:<name>` names it as a recipient.
    #[command(about = "Assign a role to an agent", long_about)]
    Role(RoleArgs),
    /// Unavailable in this release: define agents in `Agentfile.toml` and run `agentdocker up` / `agentdocker down`.
    #[command(hide = true, disable_help_flag = true, disable_help_subcommand = true)]
    Team {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        _args: Vec<std::ffi::OsString>,
    },
    /// A project's roles, each with its colour: the five every project
    /// offers and your own. Nothing holds one until you give it.
    #[command(about = "List the roles available in a project", long_about)]
    Roles {
        #[command(subcommand)]
        action: Option<RolesAction>,
        #[arg(long, value_name = "ID|PATH", global = true)]
        project: Option<String>,
    },
    /// Arm an Antigravity CLI session to stand by at the end of each turn
    /// its model finishes: it listens for up to DURATION (`8h`, `30m`,
    /// `90s`; at most 24h) for a message, and goes on with one when it
    /// comes. Its terminal tab's title counts the time down and says when
    /// it has stopped listening, as `ps` does. `off` ends it. The person arms any session;
    /// an agent may shorten or end its own, and arm itself only in a
    /// session launched to stand by (`agentdocker agy`).
    #[command(about = "Set how long Antigravity listens between turns", long_about)]
    Standby {
        /// Agent id, name or unique prefix (omitted interactively opens the picker).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        agent: Option<String>,
        #[arg(value_name = "DURATION|off", value_parser = parse_standby)]
        bound: Option<u64>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// Start the Antigravity CLI in this terminal, armed to stand by for
    /// messages at the end of each turn (`--standby`, 30 minutes unless
    /// said): its own options after `--`. Esc gives the prompt back at
    /// once. Not on Windows.
    #[command(about = "Start Antigravity CLI with standby enabled", long_about)]
    Agy(agy::Args),
    /// Give a live agent a name of your choosing (its id stays the same).
    #[command(about = "Change a live agent's name", long_about)]
    Rename {
        /// Agent id, name or unique prefix.
        agent: String,
        /// The new name: up to 64 characters, unique among live agents.
        #[arg(help = "New name for the agent", long_help)]
        name: String,
    },
    /// Bring an ended session back under its own record, with its
    /// conversation, roles, cards, and live messages.
    #[command(
        about = "Bring back an ended session on its original record",
        long_about
    )]
    Reconnect(Box<ReconnectArgs>),
    /// Signal an agent to stop.
    Stop {
        agent: String,
        /// SIGKILL instead of SIGTERM.
        #[arg(short, long)]
        force: bool,
    },
    /// Replace a managed container after confirming exit; print the new agent ID.
    #[command(about = "Replace a managed container after it exits", long_about)]
    Restart { agent: String },
    /// Forget a finished agent.
    Rm { agent: String },
    /// Show everything known about an agent, as JSON.
    Inspect { agent: String },
    /// Show an agent's captured output.
    Logs {
        agent: String,
        /// Keep streaming until the agent exits.
        #[arg(short, long)]
        follow: bool,
        /// Lines to replay first; 0 for all.
        #[arg(long, default_value_t = 100)]
        tail: usize,
        /// Show a compressed view through rtk, where it is installed. The
        /// retained log itself is never altered.
        #[arg(help = "Compress output with rtk when available", long_help)]
        #[arg(long, conflicts_with = "follow")]
        compress: bool,
    },
    /// Show the retained log of one validation, as evidence or compressed
    #[command(about = "Show the saved log for a check", long_about)]
    Validation {
        /// The validation id, from `validate` or `validations`.
        #[arg(help = "ID of the validation to show", long_help)]
        id: String,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        #[arg(
            help = "Agent whose validations to search",
            long_help = "Agent whose validations to look in (defaults to this session)."
        )]
        agent: String,
        /// Show a compressed view through rtk, where it is installed. The
        /// retained log itself is never altered.
        #[arg(help = "Compress output with rtk when available", long_help)]
        #[arg(long)]
        compress: bool,
    },
    /// Report that an agent is alive.
    #[command(hide = true)]
    Heartbeat {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
    },
    /// Send a message to an agent, this project (`project`), a topic (`topic:name`), or everyone (`all`; sent by an agent, only its own project).
    #[command(about = "Send a message to an agent or group", long_about)]
    Send(SendArgs),
    /// Report an observed provider turn state (expires after five minutes).
    #[command(hide = true)]
    ReportActivity {
        /// Agent ID or name (defaults to AGENTDOCKER_AGENT_ID).
        #[arg(help = "Agent ID or name", long_help)]
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
        /// Current provider activity: working or idle.
        #[arg(value_parser = ["working", "idle"])]
        activity: String,
    },
    /// Adapter-only contact observation, bound to an exact process birth.
    #[command(
        hide = true,
        override_usage = "agentdocker report-adapter [OPTIONS] --as <AGENT>\n       --process-started-at <PROCESS_STARTED_AT> <ADAPTER>"
    )]
    ReportAdapter {
        /// Agent ID or name (defaults to AGENTDOCKER_AGENT_ID).
        #[arg(help = "Agent ID or name", long_help)]
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
        /// Exact process birth timestamp in RFC 3339 format.
        #[arg(long)]
        process_started_at: chrono::DateTime<chrono::Utc>,
        #[arg(value_parser = ["mcp", "hooks"])]
        adapter: String,
    },
    /// Adapter-only durable input evidence, bound to an exact process birth.
    #[command(
        hide = true,
        override_usage = "agentdocker report-input [OPTIONS] --as <AGENT>\n       --process-started-at <PROCESS_STARTED_AT> --json <JSON>"
    )]
    ReportInput {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        /// Agent ID or name (defaults to AGENTDOCKER_AGENT_ID).
        #[arg(help = "Agent ID or name", long_help)]
        agent: String,
        #[arg(long)]
        /// Exact process birth timestamp for this report, in RFC 3339 format.
        #[arg(help = "Process start time in RFC 3339 form", long_help)]
        process_started_at: chrono::DateTime<chrono::Utc>,
        #[arg(long)]
        /// InputReport serialized as JSON (ready, paused or received evidence).
        #[arg(help = "Input report as JSON", long_help)]
        json: String,
    },
    /// Stream messages without consuming them; acknowledge received IDs with inbox --ack.
    ///
    /// Topics keep their messages: watching as an agent first replays what
    /// each matching topic kept since the last message the agent
    /// acknowledged there (everything kept, the first time), then streams
    /// live. Acknowledging a topic message's id with `inbox --ack` moves
    /// that topic on past it.
    #[command(about = "Stream messages without acknowledging them", long_about)]
    Watch {
        /// Receive messages addressed to this agent.
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
        /// Receive the messages addressed to you, the human.
        #[arg(long, conflicts_with = "agent")]
        me: bool,
        /// Replay kept topic messages after this sequence (the `seq:` a
        /// topic line shows) instead of from the agent's acknowledgements;
        /// without an agent, topics are otherwise live only.
        #[arg(help = "Replay messages after this sequence number", long_help)]
        #[arg(long)]
        after_seq: Option<u64>,
        /// Topic patterns, e.g. `repo/#` or `reviews/+/done`.
        #[arg(help = "Topic patterns to watch", long_help)]
        topics: Vec<String>,
    },
    /// Register yourself, the person at the keyboard, as an agent named
    /// `user`, so agents can address you, queue messages for you and ask
    /// you things. Idempotent.
    #[command(
        about = "Register yourself, the person, as the agent `user`",
        long_about
    )]
    Me,
    /// Ask an agent — or the human — a question and wait for the answer.
    #[command(
        about = "Ask an agent or a person a question and wait for a reply",
        long_about
    )]
    Ask {
        /// Who to ask: an agent id/name, or `user` for the person here.
        #[arg(help = "Agent or person to ask", long_help)]
        #[arg(long)]
        to: String,
        /// Asker; defaults to this agent's identity, or `user` in a human terminal.
        #[arg(help = "Agent asking for the result", long_help)]
        #[arg(long, env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
        /// How long to wait before giving up.
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// Return the question ID immediately; its answer queues in your inbox.
        #[arg(help = "Return the question ID immediately", long_help)]
        #[arg(long)]
        no_wait: bool,
        /// What kind of decision this is: `question` (the default), `permission`
        /// (one operation, once) or `access` (standing access to something).
        #[arg(help = "Kind of decision to make", long_help)]
        #[arg(long, value_name = "KIND", default_value = "question")]
        kind: String,
        /// An option to choose from, as `Label` or `Label: what choosing it means`;
        /// repeat for each. Without any, the answer is free text.
        #[arg(help = "Choice to offer", long_help)]
        #[arg(long = "option", value_name = "LABEL[: DESCRIPTION]")]
        options: Vec<String>,
        /// Several options may be chosen at once.
        #[arg(long, requires = "options")]
        multi: bool,
        /// Take only the options offered, not an answer in the recipient's own words.
        #[arg(help = "Accept only the choices offered", long_help)]
        #[arg(long = "no-other", requires = "options")]
        no_other: bool,
        /// Seconds after which the question goes stale (shorter than the timeout).
        #[arg(help = "Seconds before the question goes stale", long_help)]
        #[arg(long, value_name = "SECS")]
        stale_after: Option<u64>,
        /// What a stale question does: `keep_waiting` (the default), `withdraw`,
        /// or `answer:<label>` to take that option as the default.
        #[arg(help = "What to do when the question goes stale", long_help)]
        #[arg(long, value_name = "ACTION", requires = "stale_after")]
        stale_action: Option<String>,
        /// The question.
        question: String,
    },
    /// Close a question you asked; existing messages and answers are retained.
    #[command(about = "Close a question you asked", long_about)]
    CancelQuestion {
        /// Asker; defaults to this agent's identity, or user in a human terminal.
        #[arg(help = "Agent asking the question", long_help)]
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
        message: String,
    },
    /// Answer a question somebody is waiting on, by its message id.
    #[command(about = "Reply to an open question", long_about)]
    Answer {
        /// Answerer; defaults to this agent's identity, or `user` in a human terminal.
        #[arg(help = "Agent answering the question", long_help)]
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
        /// The question's message id, as `ask` and `questions` print it.
        #[arg(help = "Message ID of the question", long_help)]
        message: String,
        /// The answer in words, or one option by its label or number;
        /// give `--choice` or `--other` instead to say which it is.
        #[arg(help = "Answer or choice label", long_help)]
        #[arg(
            required_unless_present_any = ["choices", "other"],
            conflicts_with_all = ["choices", "other"]
        )]
        text: Option<String>,
        /// An option taken, by label or number; repeat for a multi-select question.
        #[arg(help = "Choose an option by label or number", long_help)]
        #[arg(long = "choice", value_name = "LABEL|N")]
        choices: Vec<String>,
        /// Your own answer for the question's Other, taken as written: never
        /// read as an option's label or number.
        #[arg(help = "Write your own answer for Other", long_help)]
        #[arg(long, value_name = "WORDS")]
        other: Option<String>,
        /// Your own words beside a choice.
        #[arg(long)]
        note: Option<String>,
    },
    /// Inspect, cancel or submit a temporary secret review through local IPC.
    #[command(hide = true)]
    SecretReview(secret_review::Args),
    /// Tokens the providers reported, with what the totals cover.
    #[command(about = "Show the token counts providers reported", long_about)]
    Usage(UsageArgs),
    /// Measure accounting SQLite storage in an existing home without starting a daemon.
    #[command(hide = true)]
    UsageStorage(UsageStorageArgs),
    /// Scan selected local transcripts without starting a daemon or changing its accounting.
    #[command(hide = true)]
    UsageScan(UsageScanArgs),
    /// What each agent is up to, in three words: its state (working,
    /// blocked, done, failed, stopped), its status this moment (busy,
    /// waiting, idle) and what it waits for from you (permission, input,
    /// sandbox, question), with a block's resource and its holder.
    #[command(about = "Show what agents are doing and what they need", long_about)]
    Activity {
        /// Only this agent.
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
        /// Only agents in this project.
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        /// Include agents that have finished.
        #[arg(long, short = 'a')]
        all: bool,
    },
    /// Claims waiting for a resource, oldest first.
    Waiting,
    /// Tell every agent in a project to hold (`pause "reason"`), lift it
    /// (`pause --lift`), or list what is paused (`pause --list`).
    #[command(about = "Pause work on a project; `--lift` resumes it", long_about)]
    Pause(PauseArgs),
    /// The fleet, live: who is running, what they are doing, what is
    /// held and who is waiting. Redraws as the daemon reports changes.
    #[command(about = "Watch agents, their work and their leases live", long_about)]
    Top,
    /// Contests: several agents attempt one task, ranked by a measure
    /// declared before any of them starts.
    #[command(
        about = "Have agents try the same task and rank their results",
        long_about
    )]
    Contest(ContestArgs),
    /// List contests in a project.
    Contests {
        /// Only contests in this project; defaults to every project.
        #[arg(help = "Limit contests to this project", long_help)]
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        /// Only contests this agent is in.
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
        /// Include closed ones.
        #[arg(long, short = 'a')]
        all: bool,
    },
    /// Questions waiting for an answer.
    Questions {
        /// Only the questions put to this agent; `--me` is the shorthand
        /// for the ones put to you.
        #[arg(help = "Show questions for this agent", long_help)]
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
        /// Only the questions put to you.
        #[arg(long, conflicts_with = "agent")]
        me: bool,
    },
    /// Show unacknowledged messages, or acknowledge specific received IDs.
    #[command(about = "Read or acknowledge messages", long_about)]
    Inbox {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
        /// Remove queued messages before replying; a broken connection can lose this delivery.
        #[arg(help = "Drain before replying, risking message loss", long_help)]
        #[arg(long)]
        drain: bool,
        /// Inspect queued input without consuming it or acting as a receiver.
        #[arg(help = "Inspect queued input without consuming it", long_help)]
        #[arg(long, conflicts_with_all = ["drain", "ack"])]
        peek: bool,
        /// Acknowledge only these received message IDs, preserving later arrivals.
        #[arg(help = "Acknowledge only these message IDs", long_help)]
        #[arg(long, num_args = 1.., conflicts_with = "drain")]
        ack: Vec<String>,
    },
    /// Claim a lease on a resource (`path:...`, `branch:...`, `task:...`).
    #[command(about = "Claim a lease on `path:`, `branch:` or `task:`", long_about)]
    Claim(ClaimArgs),
    /// Extend a lease you hold.
    Renew {
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
        lease: String,
        #[arg(long, default_value_t = DEFAULT_LEASE_TTL_SECS)]
        ttl: u64,
    },
    /// Release a lease you hold, or every lease with --all.
    Release {
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
        /// The lease's id, as `claim` printed it, or the resource it is
        /// on, as `claim` took it (`task:local-cargo-campaign`, a path).
        /// A word of hex digits alone is read as a lease id: write a file
        /// of such a name as `./abc` or `path:abc`.
        #[arg(help = "Lease ID or resource", long_help)]
        #[arg(required_unless_present = "all", value_name = "LEASE|RESOURCE")]
        lease: Option<String>,
        /// Release every lease this agent holds.
        #[arg(long, conflicts_with = "lease")]
        all: bool,
        /// What changed and why; becomes the project's journal entry.
        #[arg(help = "What changed and why, for the journal", long_help)]
        #[arg(long)]
        summary: Option<String>,
        /// With `--all`: only the leases this teammate owns inside the
        /// session (a Claude Code in-process teammate's id).
        #[arg(help = "Release only this teammate's leases with --all", long_help)]
        #[arg(long, requires = "all")]
        actor: Option<String>,
    },
    /// Ask whoever holds a resource to let go of it: each holder gets a `release_request` message and answers with `respond-release`; the answer comes back to you as a `release_response` message.
    #[command(about = "Ask the holders of a resource to release it", long_about)]
    RequestRelease {
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
        /// `path:`, `branch:`, `task:`... as `claim` takes it; a bare path is a `path:`.
        #[arg(help = "Resource to request", long_help)]
        resource: String,
        /// Why you need it, for the holder to read (at most 400 characters).
        #[arg(help = "Reason to give the holder", long_help)]
        #[arg(long)]
        reason: Option<String>,
    },
    /// Answer a release request put to you, by its message id: `--accept` has the daemon release those leases for you, journaled with `--summary`; `--decline` sends `--reason` back.
    #[command(
        about = "Accept or decline a request to release a resource",
        long_about
    )]
    RespondRelease {
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
        /// The `release_request` message's id.
        request: String,
        /// Let go: the daemon releases the request's leases you still hold.
        #[arg(help = "Let the daemon release the requested leases", long_help)]
        #[arg(long, required_unless_present = "decline", conflicts_with = "decline")]
        accept: bool,
        /// Keep them, and say why with --reason.
        #[arg(long)]
        decline: bool,
        /// What changed under the leases and why; becomes the journal entry (with --accept).
        #[arg(help = "What changed and why, for the journal", long_help)]
        #[arg(long, conflicts_with = "reason")]
        summary: Option<String>,
        /// Why you keep them (with --decline).
        #[arg(long)]
        reason: Option<String>,
    },
    /// The project's journal: what changed and why, one line per release, note, or commit.
    #[command(about = "Show what changed in a project and why", long_about)]
    Journal(JournalArgs),
    /// List leases.
    Leases {
        /// Only leases held by this agent.
        #[arg(long)]
        agent: Option<String>,
        /// Only leases overlapping this resource.
        #[arg(long)]
        resource: Option<String>,
        #[command(flatten)]
        look: out::Look,
    },
    /// Run agentd as a login service, or start, stop, and inspect it.
    #[command(about = "Manage the agentd service", long_about)]
    Daemon(service::DaemonArgs),
    /// Host integrations: handle a hook event, or install the hook configuration.
    #[command(about = "Handle a hook event or configure hooks", long_about)]
    Hook(hooks::HookArgs),
    /// Serve AgentDocker's tools to an MCP host (Claude Code, Codex, Cursor...) over stdio.
    #[command(about = "Serve AgentDocker tools to an MCP client", long_about)]
    Mcp(mcp::McpArgs),
    /// Let clients of your Claude or ChatGPT account (its browser side panel, its apps, a terminal reaching its connectors) join a project's messaging, through a tunnel you run.
    #[command(about = "Connect Claude or ChatGPT to project messaging", long_about)]
    Connector(connector::ConnectorArgs),
    /// Supervised Codex input controller (launched by run --codex-input).
    #[command(hide = true)]
    CodexInput(codex_input::Args),
    /// Feed an existing Codex conversation through its native input queue.
    #[command(
        hide = true,
        override_usage = "agentdocker codex-queue [OPTIONS] --agent <AGENT> --pid <PID>\n       --started-at <STARTED_AT> --thread <THREAD> --profile <PROFILE>\n       --cwd <CWD> --program <PROGRAM>"
    )]
    CodexQueue(codex_input::external::Args),
    /// Experimental owned Codex native-terminal launcher.
    #[command(hide = true)]
    CodexNative(codex_input::external::launch::Args),
    /// Start Codex in this terminal so AgentDocker can reach it: the same
    /// Codex, run through AgentDocker's launcher, so messages wake it even
    /// while it is idle and it can hold a role like any agent.
    /// Experimental.
    #[command(about = "Start Codex with idle wake (experimental)", long_about)]
    Codex(CodexArgs),
    /// Upgrade only an existing Codex session's receiver to this CLI release.
    #[command(hide = true)]
    CodexQueueUpgrade(codex_input::external::upgrade::Args),
    /// Review retained Codex input and explicitly confirm readback or start its queued entry.
    #[command(hide = true)]
    CodexQueueResolve(codex_input::external::resolve::Args),
    /// Review the Codex questions a stopped managed Codex session kept, and
    /// close one whose response may have reached Codex, on your confirmed
    /// word: nothing is ever sent to Codex again.
    #[command(
        about = "Review pending questions from a stopped Codex session",
        long_about
    )]
    CodexInputResolve(codex_input::resolve::Args),
    /// The conversations Codex's shared app-server has loaded, read through
    /// its control socket, with each one's status and AgentDocker record.
    #[command(hide = true)]
    CodexThreads(codex_input::threads::Args),
    /// Start the agents in an Agentfile.toml that are not already running,
    /// each once what it waits on allows: `depends_on` (running first) and
    /// `after = "<name> exits 0"`. While an entry waits, `up` stays; one
    /// whose wait can no longer be met is not started, with the reason.
    #[command(
        about = "Start agents in an Agentfile.toml in dependency order",
        long_about
    )]
    Up {
        /// Agentfile to read (default: ./Agentfile.toml).
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
        /// Only these agents.
        names: Vec<String>,
    },
    /// Stop the agents in an Agentfile.toml.
    Down {
        /// Agentfile to read (default: ./Agentfile.toml).
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
        /// Only these agents.
        names: Vec<String>,
        /// SIGKILL instead of SIGTERM.
        #[arg(long)]
        force: bool,
    },
    /// Check, upgrade or describe an Agentfile.toml without starting anything.
    #[command(about = "Check, upgrade or describe an Agentfile.toml", long_about)]
    #[command(subcommand)]
    Agentfile(AgentfileCommand),
    /// Stream daemon events.
    Events {
        /// Show this many stored events before streaming new ones.
        #[arg(help = "Number of stored events to show first", long_help)]
        #[arg(long, default_value_t = 0)]
        replay: usize,
        /// Emit checked JSON frames with resumable cursors and replay completion.
        #[arg(help = "Stream JSON frames with resumable cursors", long_help)]
        #[arg(long, conflicts_with = "replay")]
        resumable: bool,
        /// Resume after this complete JSON cursor from a processed frame.
        #[arg(help = "Resume after this JSON cursor", long_help)]
        #[arg(long, requires = "resumable")]
        after_cursor: Option<String>,
    },
}

#[derive(Subcommand)]
enum AgentfileCommand {
    /// Read the file the way `up` will — any version upgraded, `${VAR}`
    /// expanded from this environment, commands built — and show what would
    /// start, or why the file cannot be read; nothing is started and no
    /// daemon is asked.
    #[command(about = "Check the file before starting agents", long_about)]
    Check {
        /// Agentfile to read (default: ./Agentfile.toml).
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
        /// Only these agents.
        names: Vec<String>,
        /// The resolved agents as JSON (environment variable names only,
        /// never values).
        #[arg(help = "Print resolved agents as JSON", long_help)]
        #[arg(long)]
        json: bool,
    },
    /// Rewrite a version 1 file as the latest version, in place, keeping
    /// its comments: `version = 2` at the top, and every `$` doubled so it
    /// still means itself.
    #[command(about = "Upgrade a version 1 file in place", long_about)]
    Upgrade {
        /// Agentfile to read (default: ./Agentfile.toml).
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
        /// Print the upgraded file instead of writing it.
        #[arg(long)]
        print: bool,
    },
    /// Print the JSON Schema of the latest version, for editors.
    Schema,
}

#[derive(Args)]
struct RunArgs {
    /// Enable idle-message input for a new interactive Claude session (experimental; Claude consent still applies).
    #[arg(help = "Wake Claude Code while idle (experimental)", long_help)]
    #[arg(long, conflicts_with = "image_build")]
    claude_channel: bool,
    /// Receive queued human and peer messages while idle (experimental Codex app server).
    #[arg(help = "Deliver messages to idle Codex (experimental)", long_help)]
    #[arg(long, conflicts_with_all = ["image_build", "claude_channel"])]
    codex_input: bool,
    /// Run inside this recorded image build (mounts and network are opt-in).
    #[arg(help = "Run inside this recorded image build", long_help)]
    #[arg(long)]
    image_build: Option<String>,
    /// Mount the checkout and a private authenticated coordination endpoint.
    #[arg(help = "Mount the checkout and coordination socket", long_help)]
    #[arg(long, requires = "image_build")]
    mount_checkout: bool,
    /// Running rootless Podman machine for macOS checkout/socket transport.
    #[arg(help = "Podman machine for the checkout and socket", long_help)]
    #[arg(long, requires = "mount_checkout")]
    podman_machine: Option<String>,
    /// Use an engine-volume coordination socket (automatic on Docker Desktop).
    #[arg(help = "Use a coordination socket on an engine volume", long_help)]
    #[arg(long, requires = "mount_checkout")]
    engine_relay: bool,
    /// Container networking (none or bridge); host networking is unavailable.
    #[arg(help = "Container network mode", long_help)]
    #[arg(long, requires = "image_build", value_parser = ["none", "bridge"])]
    network: Option<String>,
    /// Agent name (default: generated).
    #[arg(long)]
    name: Option<String>,
    /// Runtime hosting the agent: claude-code, codex, gemini-cli, cursor, custom...
    #[arg(help = "Tool hosting the agent", long_help)]
    #[arg(long, default_value = "custom")]
    runtime: String,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    model: Option<String>,
    /// Working directory (default: current directory).
    #[arg(short = 'w', long)]
    workdir: Option<PathBuf>,
    /// Environment variable for the agent process.
    #[arg(short = 'e', long = "env", value_name = "KEY=VALUE")]
    env: Vec<String>,
    /// Label for organising agents.
    #[arg(short = 'l', long = "label", value_name = "KEY=VALUE")]
    labels: Vec<String>,
    /// Give the agent its own linked worktree and branch (agent/<name>) under the daemon home, so its edits are a layer of their own.
    #[arg(help = "Use a separate worktree and branch", long_help)]
    #[arg(long)]
    isolate: bool,
    /// Give the agent a terminal rather than pipes, so an interactive agent works and `attach` can reach it.
    #[arg(help = "Give the agent a terminal", long_help)]
    #[arg(long, short = 't')]
    tty: bool,
    /// Bring this agent back when `agentd` restarts, under the same
    /// identity, so its read set, journal cursor, checkpoints and leases
    /// still describe it.
    #[arg(help = "Bring the agent back when agentd restarts", long_help)]
    #[arg(long)]
    restore: bool,
    /// Put the agent in a new `tmux` session instead of running it here,
    /// so you can reach it with `tmux attach`. tmux owns the process, so
    /// there is no captured log and the agent ends when its command does.
    #[arg(help = "Run in a new tmux session", long_help)]
    #[arg(long, conflicts_with_all = ["tty", "restore", "image_build"])]
    in_pane: bool,
    /// When to start it again after it exits: `no` (the default),
    /// `always`, `on-failure`, or `on-failure:<n>`. Stopping an agent on
    /// purpose clears its policy, so it stays stopped.
    #[arg(help = "When to restart after exit", long_help)]
    #[arg(long, default_value = "no", conflicts_with = "in_pane")]
    restart: String,
    /// Command to launch, after `--`.
    #[arg(required = true, last = true)]
    command: Vec<String>,
}

#[derive(Args)]
struct RegisterArgs {
    #[arg(long)]
    name: String,
    #[arg(long, default_value = "custom")]
    runtime: String,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    model: Option<String>,
    /// Process id, so `stop` can signal it: this command's own shell
    /// (`--pid $$`) or another of its parents. Any other is refused from
    /// inside an agent's session, and one an agent already holds is
    /// registered only from inside that agent's; from your own terminal,
    /// any process may be named.
    #[arg(help = "Process ID for stop signals", long_help)]
    #[arg(long)]
    pid: Option<u32>,
    /// Working directory (default: current directory).
    #[arg(short = 'w', long)]
    workdir: Option<PathBuf>,
    #[arg(short = 'l', long = "label", value_name = "KEY=VALUE")]
    labels: Vec<String>,
}

#[derive(Args)]
struct ChannelArgs {
    #[command(subcommand)]
    action: ChannelAction,
}

#[derive(Args)]
struct TaskArgs {
    #[command(subcommand)]
    action: TaskAction,
}

#[derive(clap::Args)]
struct CodexArgs {
    /// The agent's name; `codex-<pid>` when absent.
    #[arg(long)]
    name: Option<String>,
    /// Reopen this persisted root conversation UUID on AgentDocker's live channel.
    #[arg(help = "Root conversation UUID to reopen", long_help)]
    #[arg(long)]
    resume: Option<uuid::Uuid>,
    /// Codex's own options, after `--`: `-- --model gpt-6-astra`.
    #[arg(help = "Options to pass to Codex after --", long_help)]
    #[arg(last = true, allow_hyphen_values = true)]
    arguments: Vec<String>,
}

#[derive(clap::Args)]
struct PlanArgs {
    #[command(subcommand)]
    action: PlanAction,
}

#[derive(Subcommand)]
enum PlanAction {
    /// The project's plans.
    List {
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        /// Archived plans too.
        #[arg(long)]
        all: bool,
    },
    /// A plan in full, and the cards that carry it out.
    Show { plan: String },
    /// Write a new plan; its Markdown from a file, or - for stdin.
    #[command(about = "Create a plan from Markdown", long_about)]
    New {
        title: String,
        #[arg(long, value_name = "FILE")]
        body: Option<PathBuf>,
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// Change a plan's title, its Markdown, or where it stands (draft,
    /// active, done, archived).
    #[command(about = "Change a plan's title, text or status", long_about)]
    Edit {
        plan: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, value_name = "FILE")]
        body: Option<PathBuf>,
        /// The revision of the plan the new text was written from, as
        /// `plan show` printed it: needed with `--body`. If the plan has
        /// been edited since, nothing is written and the answer says who
        /// changed which sections.
        #[arg(help = "Revision the edit is based on", long_help)]
        #[arg(long, value_name = "N")]
        revision: Option<u64>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
}

#[derive(clap::Args)]
struct MemoryArgs {
    #[command(subcommand)]
    action: MemoryAction,
}

#[derive(Subcommand)]
enum MemoryAction {
    /// Keep a fact for the project's agents: at most 2048 characters, never
    /// a secret.
    #[command(about = "Save a fact for the project's agents", long_about)]
    Add {
        text: String,
        /// The memory this one replaces.
        #[arg(long)]
        supersedes: Option<String>,
        /// Said first in the profile, before the recent ones: a convention
        /// or a decision rather than news.
        #[arg(help = "Put this fact first in the profile", long_help)]
        #[arg(long)]
        standing: bool,
        /// No longer said after this: an RFC 3339 time, or a span from now
        /// such as 90m, 12h, 7d or 2w.
        #[arg(help = "When to stop sharing the fact", long_help)]
        #[arg(long, value_name = "WHEN", value_parser = parse_when)]
        forget_after: Option<chrono::DateTime<chrono::Utc>>,
        /// Said only to the agents holding this role, and to the person;
        /// repeat for several. To everyone when none is named.
        #[arg(help = "Share only with holders of this role", long_help)]
        #[arg(long = "role", value_name = "ROLE")]
        roles: Vec<String>,
        /// When its fact became true, if before now: an RFC 3339 time, a
        /// date, or a span ago such as 3d.
        #[arg(help = "When the fact became true", long_help)]
        #[arg(long, value_name = "WHEN", value_parser = parse_past)]
        valid_from: Option<chrono::DateTime<chrono::Utc>>,
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// The project's memories that answer the words, the best first.
    #[command(about = "Search project memories", long_about)]
    Search {
        query: Vec<String>,
        #[arg(long)]
        limit: Option<usize>,
        /// Read them as they stood then: an RFC 3339 time, a date, or a
        /// span ago such as 3d.
        #[arg(help = "Show memories as of this time", long_help)]
        #[arg(long, value_name = "WHEN", value_parser = parse_past)]
        as_of: Option<chrono::DateTime<chrono::Utc>>,
        /// The superseded memories that answer too, each with what
        /// replaced it.
        #[arg(help = "Include matching superseded memories", long_help)]
        #[arg(long)]
        history: bool,
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// What the project's agents should know first: the standing
    /// memories, then the newest, as many as fit a profile.
    #[command(about = "Show what agents should know about the project", long_about)]
    Profile {
        /// Exactly what a new session is told in full at its start, which
        /// is less than the profile: the standing memories it tells by
        /// their first words only are listed on stderr.
        #[arg(help = "Show what a new session receives", long_help)]
        #[arg(long)]
        session: bool,
        /// As they stood then: an RFC 3339 time, a date, or a span ago.
        #[arg(help = "Show the profile as of this time", long_help)]
        #[arg(long, value_name = "WHEN", value_parser = parse_past)]
        as_of: Option<chrono::DateTime<chrono::Utc>>,
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// Forget a memory for good: your own, or any as the person. Forgetting
    /// a retirement brings back the memory it retired.
    #[command(about = "Delete a memory permanently", long_about)]
    Forget {
        memory: String,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// Retire a memory that is no longer true: it stops being said and
    /// stays in the history with your reason. Any agent of the project
    /// may, and the person; it is undone by forgetting the retirement.
    #[command(about = "Stop sharing an outdated memory at session start", long_about)]
    Retire {
        memory: String,
        /// Why it no longer holds; the history keeps it.
        #[arg(long)]
        reason: String,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
}

#[derive(clap::Args)]
struct WebhookArgs {
    #[command(subcommand)]
    action: WebhookAction,
}

#[derive(Subcommand)]
enum WebhookAction {
    /// A sink's newest delivery attempts, oldest first: the event, which
    /// attempt, what came of it, the status code or why there was none,
    /// how long it took and when the next is due.
    #[command(about = "Show recent webhook delivery attempts", long_about)]
    Deliveries {
        /// The sink's `name` in agentd.toml.
        webhook: String,
        /// How many attempts, at most (1–200).
        #[arg(long, default_value_t = agentdocker_core::webhook::LOG_LIMIT)]
        limit: usize,
        /// The attempts as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Args)]
struct FileArgs {
    #[command(subcommand)]
    action: FileAction,
}

#[derive(Subcommand)]
enum FileAction {
    /// The project's files, or one card's.
    List {
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long)]
        task: Option<String>,
    },
    /// Keep a file in the project (at most 4 MiB); the same name again is
    /// a new version. `--task` links it to a card.
    #[command(about = "Save a file in the project", long_about)]
    Put {
        path: PathBuf,
        /// Its name in the project (default: the file's own).
        #[arg(help = "File name to use in the project", long_help)]
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        task: Option<String>,
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// Write a file's bytes to stdout, or to `--out`.
    Get {
        file: String,
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
    },
    /// Link a file to a card, or `--unlink` it.
    Link {
        file: String,
        task: String,
        #[arg(long)]
        unlink: bool,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// Delete a file.
    Rm {
        file: String,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
}

#[derive(Subcommand)]
enum RolesAction {
    /// Make a role from its name; its address is made from the name.
    #[command(about = "Create a project role", long_about)]
    Add {
        name: String,
        /// red, blue, green, yellow, purple, orange, pink or cyan.
        #[arg(help = "Role colour", long_help)]
        #[arg(long)]
        color: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// The only MCP tools its holders are offered, comma-separated,
        /// besides the few every agent keeps (every tool when absent).
        #[arg(help = "Limit this role to the listed MCP tools", long_help)]
        #[arg(long, value_name = "TOOL,…", value_delimiter = ',')]
        tools: Option<Vec<String>>,
    },
    /// Rename, recolour or describe a role, or name its tools; its address
    /// stays.
    #[command(
        about = "Change a role's name, colour, description or tools",
        long_about
    )]
    Set {
        role: String,
        #[arg(long)]
        name: Option<String>,
        /// red, blue, green, yellow, purple, orange, pink or cyan.
        #[arg(help = "Role colour", long_help)]
        #[arg(long)]
        color: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// The only MCP tools its holders are offered, comma-separated,
        /// besides the few every agent keeps.
        #[arg(help = "Limit this role to the listed MCP tools", long_help)]
        #[arg(long, value_name = "TOOL,…", value_delimiter = ',')]
        tools: Option<Vec<String>>,
        /// Offer its holders every tool again.
        #[arg(long, conflicts_with = "tools")]
        all_tools: bool,
    },
    /// Take a role out of the project's palette.
    Rm { role: String },
}

#[derive(Subcommand)]
enum TaskAction {
    /// File a card: a title, what done means, and where (Backlog unless
    /// said). Prints its key.
    #[command(about = "Create a card", long_about)]
    Create {
        title: String,
        /// What done means; an agent reads it before moving the card.
        #[arg(help = "Conditions for completing this card", long_help)]
        #[arg(long, default_value = "")]
        acceptance: String,
        /// backlog, ready, in-progress, review, done, blocked or cancelled.
        #[arg(help = "Column for the card", long_help)]
        #[arg(long)]
        column: Option<String>,
        /// A lane by slug, name or category; overrides --column.
        #[arg(help = "Lane name, slug or category", long_help)]
        #[arg(long)]
        lane: Option<String>,
        /// Board slug or name (default: the project's main board).
        #[arg(help = "Board name or slug", long_help)]
        #[arg(long)]
        board: Option<String>,
        /// Project id, root or unique prefix (default: this directory's).
        #[arg(help = "Project ID, root or unique prefix", long_help)]
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        /// Who files it (defaults to you, or the session this runs in).
        #[arg(help = "Who files the card", long_help)]
        from: Option<String>,
        /// A typed reference, `kind:target` (repeatable, at most 16):
        /// path, commit, pr, url, task (a card's key or id), message or
        /// memory.
        #[arg(help = "Reference in kind:target form", long_help)]
        #[arg(long = "link", value_name = "KIND:TARGET", value_parser = parse_link)]
        links: Vec<agentdocker_core::Link>,
        #[command(flatten)]
        fields: CardFields,
    },
    /// File cards from a JSON file (or - for stdin): an array of cards,
    /// each like create's fields with an optional `ref` the others name
    /// as their parent or in blocked_by. All or none; prints each ref's
    /// key.
    #[command(about = "Create cards from a JSON file or standard input", long_about)]
    CreateMany {
        file: PathBuf,
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long)]
        board: Option<String>,
        #[arg(long)]
        lane: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// One card in full: fields, comments and history.
    Show {
        task: String,
        #[command(flatten)]
        look: out::Look,
    },
    /// Take a card from the pull source nobody else holds: yours, in the
    /// pull target. With no card named, the next ready one.
    #[command(about = "Take an available card", long_about)]
    Pull {
        /// Card key, id or unique prefix; the next ready card when absent.
        #[arg(help = "Card key, ID or unique prefix", long_help)]
        task: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
        /// Take over a card whose holder's lease lapsed, naming that
        /// holder (yourself, for your own lapsed hold); refused if the
        /// card names somebody else or the hold is live.
        #[arg(help = "Previous holder of a lapsed lease", long_help)]
        #[arg(long, value_name = "AGENT")]
        take_over_from: Option<String>,
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long)]
        board: Option<String>,
        /// The named card waits on something off the board, nobody holds
        /// it, and what it waited on has happened: say what, and the card
        /// is freed and taken in one change. Your words and what it
        /// waited on are kept on the card and in the journal.
        #[arg(help = "Explain what cleared the external blocker", long_help)]
        #[arg(
            long,
            value_name = "WHAT HAPPENED",
            requires = "task",
            conflicts_with = "take_over_from"
        )]
        unblock: Option<String>,
    },
    /// Move a card to a lane: anybody in its project may. It stays its holder's, unless somebody else sends it back to a waiting lane, which frees it.
    #[command(about = "Move a card to a lane", long_about)]
    Move {
        task: String,
        /// A lane by slug, name or category (review, done…).
        to: String,
        /// Why, said on the card in the same change.
        #[arg(long)]
        comment: Option<String>,
        /// Put it just after this card in the lane.
        #[arg(long, conflicts_with = "before")]
        after: Option<String>,
        /// Put it just before this card in the lane.
        #[arg(long)]
        before: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
    },
    /// Edit a card's words and fields, or hand it to somebody
    /// (`--assignee ""` takes it away).
    #[command(about = "Edit a card or assign it to someone", long_about)]
    Update {
        task: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        acceptance: Option<String>,
        #[arg(long)]
        assignee: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
        /// Replace the card's links: `kind:target` (repeatable); give
        /// `--no-links` to clear them.
        #[arg(help = "Replace the card's links", long_help)]
        #[arg(long = "link", value_name = "KIND:TARGET", value_parser = parse_link)]
        links: Vec<agentdocker_core::Link>,
        #[arg(long, conflicts_with = "links")]
        no_links: bool,
        #[arg(long)]
        description: Option<String>,
        /// high, normal or low.
        #[arg(long)]
        priority: Option<String>,
        /// s, m or l; empty clears it.
        #[arg(long)]
        size: Option<String>,
        /// YYYY-MM-DD; empty clears it.
        #[arg(long)]
        due: Option<String>,
        /// Something off the board it waits on; empty clears it.
        #[arg(help = "What the card is waiting for outside the board", long_help)]
        #[arg(long)]
        blocker: Option<String>,
        /// The card it is part of; empty clears it.
        #[arg(long)]
        parent: Option<String>,
        /// Replace the cards it waits on (repeatable); `--no-blocked-by`
        /// clears them.
        #[arg(help = "Replace the cards this one depends on", long_help)]
        #[arg(long = "blocked-by")]
        blocked_by: Vec<String>,
        #[arg(long, conflicts_with = "blocked_by")]
        no_blocked_by: bool,
        /// Replace its tags (repeatable); `--no-tags` clears them.
        #[arg(help = "Replace the card's tags", long_help)]
        #[arg(long = "tag")]
        tags: Vec<String>,
        #[arg(long, conflicts_with = "tags")]
        no_tags: bool,
        /// The plan it carries out, by id or title; empty clears it.
        #[arg(help = "Plan ID or title", long_help)]
        #[arg(long)]
        plan: Option<String>,
    },
    /// Cards that answer some words, best first: a key exactly, else every
    /// word somewhere on the card, typing slips forgiven.
    #[command(about = "Find cards by key or text", long_about)]
    Search {
        query: String,
        /// One project's cards (default: every project's).
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long)]
        archived: bool,
        #[arg(long, default_value_t = agentdocker_core::protocol::SEARCH_LIMIT)]
        limit: usize,
    },
    /// Start an agent on a card nobody holds: it is handed the card and
    /// told to work on it.
    #[command(about = "Start an agent on an unclaimed card", long_about)]
    Start {
        task: String,
        /// The command-line agent, as `agentdocker runtimes` names it.
        #[arg(help = "Tool to start, as listed by runtimes", long_help)]
        #[arg(long, value_name = "TOOL")]
        runtime: String,
        /// For an Antigravity CLI session: let AgentDocker's own MCP tools
        /// run without agy asking each time, for this session alone. Off
        /// unless you give it; never shell commands or another server.
        #[arg(help = "Allow AgentDocker tools for this session", long_help)]
        #[arg(long)]
        allow_agentdocker_tools: bool,
        /// Its arguments, after `--`.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// A board's rules (every board's when none is named).
    Rules {
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long)]
        board: Option<String>,
    },
    /// Add a rule: when a card comes into a lane (`--enter`), or has sat
    /// in one for days (`--idle LANE --days N`), comment, move, archive or
    /// start an agent on it.
    #[command(
        about = "Add a rule for cards entering or staying in a lane",
        long_about
    )]
    RuleAdd {
        name: String,
        #[arg(long, value_name = "LANE", conflicts_with = "idle")]
        enter: Option<String>,
        #[arg(long, value_name = "LANE", requires = "days")]
        idle: Option<String>,
        #[arg(long)]
        days: Option<u32>,
        #[arg(long, value_name = "TEXT", group = "action")]
        comment: Option<String>,
        #[arg(long = "move", value_name = "LANE", group = "action")]
        move_to: Option<String>,
        #[arg(long, group = "action")]
        archive: bool,
        /// Start an agent of this runtime on the card.
        #[arg(long, value_name = "RUNTIME", group = "action")]
        start: Option<String>,
        /// At most this many of the rule's agents at once.
        #[arg(long, default_value_t = 1)]
        max: u32,
        #[arg(long)]
        board: Option<String>,
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
    },
    /// Turn a rule off, or on again.
    RuleOff {
        rule: String,
    },
    RuleOn {
        rule: String,
    },
    /// Delete a rule.
    RuleRm {
        rule: String,
    },
    /// The project's tags, with their colours.
    Tags {
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
    },
    /// Make a tag, recolour it, or rename it on every card.
    Tag {
        name: String,
        /// gray, red, orange, yellow, green, teal, blue or purple.
        #[arg(help = "Tag colour", long_help)]
        #[arg(long)]
        color: Option<String>,
        #[arg(long)]
        rename: Option<String>,
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// Delete a tag, and take it off every card.
    TagRm {
        name: String,
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
    },
    /// Say something on a card.
    Comment {
        task: String,
        body: String,
        /// The comment this answers.
        #[arg(long)]
        reply_to: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// Rewrite a comment you wrote.
    CommentEdit {
        comment: String,
        body: String,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// Delete a comment: yours, or any as the person. Its place in the
    /// thread stays.
    #[command(about = "Delete a comment", long_about)]
    CommentDelete {
        comment: String,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        from: Option<String>,
    },
    /// Take a card off the board, kept for the record.
    Archive {
        task: String,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
    },
    /// Put an archived card back where it was.
    Unarchive {
        task: String,
    },
    /// Take every card in a lane off the board.
    ArchiveLane {
        lane: String,
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long)]
        board: Option<String>,
    },
    /// A project's boards and their lanes.
    Boards {
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
    },
    /// A new board from a template: classic, agents or simple.
    BoardCreate {
        name: String,
        #[arg(long, default_value = "classic")]
        template: String,
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
    },
    /// Rename a board, or reshape it: its lanes from a JSON file (or -
    /// for stdin), an array of `{slug, name, category, owner, wip?}`,
    /// and which lanes a pull takes from and into.
    #[command(about = "Rename a board or change its lanes", long_about)]
    BoardUpdate {
        board: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, value_name = "FILE")]
        lanes: Option<PathBuf>,
        #[arg(long, value_name = "LANE")]
        pull_source: Option<String>,
        #[arg(long, value_name = "LANE")]
        pull_target: Option<String>,
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
    },
    /// The board, lane by lane.
    List {
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        /// One category only.
        #[arg(long)]
        column: Option<String>,
        #[arg(long)]
        board: Option<String>,
        /// One lane only, by slug, name or category.
        #[arg(long)]
        lane: Option<String>,
        /// Whose: an agent, me (with --as), mine (yours and the agents you
        /// launched or started; an agent's own with --as), or none.
        #[arg(help = "Filter by who holds the card", long_help)]
        #[arg(long)]
        assignee: Option<String>,
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
        /// Only cards not done, cancelled or archived.
        #[arg(long)]
        open: bool,
        /// Words in the key, title, description or acceptance.
        #[arg(help = "Search card text", long_help)]
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        tag: Option<String>,
        /// Include archived cards.
        #[arg(long)]
        archived: bool,
        /// At most this many cards (1-500; 100 by default), within a
        /// page's byte budget.
        #[arg(help = "Maximum number of cards to show", long_help)]
        #[arg(long, default_value_t = agentdocker_core::protocol::TASKS_LIMIT)]
        limit: usize,
        /// Skip this many cards first: the next page starts where the
        /// last one said it went on.
        #[arg(help = "Number of cards to skip", long_help)]
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[command(flatten)]
        look: out::Look,
    },
}

/// A card's fields beside its words, as `task create` takes them.
#[derive(Args)]
struct CardFields {
    #[arg(long, default_value = "")]
    description: String,
    /// high, normal or low.
    #[arg(long)]
    priority: Option<String>,
    /// s, m or l.
    #[arg(long)]
    size: Option<String>,
    /// YYYY-MM-DD.
    #[arg(long)]
    due: Option<String>,
    /// Something off the board it waits on.
    #[arg(long, default_value = "")]
    blocker: String,
    /// The card it is part of.
    #[arg(long)]
    parent: Option<String>,
    /// A card that must be done first (repeatable).
    #[arg(long = "blocked-by")]
    blocked_by: Vec<String>,
    /// A tag (repeatable).
    #[arg(long = "tag")]
    tags: Vec<String>,
    /// The plan it carries out, by id or title.
    #[arg(long)]
    plan: Option<String>,
}

#[derive(Subcommand)]
enum ChannelAction {
    /// Open a channel for a task, rather than wait for a collision.
    #[command(about = "Open a channel for a task", long_about)]
    Open {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        agent: String,
        /// What the channel is about.
        task: String,
        #[arg(long = "with", value_name = "AGENT")]
        /// Who to put in it (default: everyone else in the project).
        #[arg(help = "Agents to include in the channel", long_help)]
        members: Vec<String>,
        /// The #name people will use (lowercase, digits, hyphens); made
        /// from the task when absent.
        #[arg(help = "Channel name", long_help)]
        #[arg(long)]
        name: Option<String>,
        /// The project the channel belongs to (id or path), when the
        /// opener is in none or in another; your own project otherwise.
        #[arg(help = "Project that owns the channel", long_help)]
        #[arg(long)]
        project: Option<String>,
    },
    /// Add a live agent to a channel you belong to.
    Invite {
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
        channel: String,
        member: String,
    },
    /// The work is final: close it and tell the members.
    Close {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        /// Agent id, name or unique prefix (defaults to this session).
        #[arg(help = "Agent name, ID or unique prefix", long_help)]
        agent: String,
        /// Channel id or unique prefix.
        channel: String,
        #[arg(long)]
        /// What the work settled on.
        resolution: Option<String>,
    },
    /// Forget channels closed longer ago than this.
    Prune {
        /// Project: an id prefix or a path inside it (default: every project).
        #[arg(help = "Project ID prefix or path", long_help)]
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        #[arg(long, default_value_t = 14 * 24 * 60 * 60, value_name = "SECONDS")]
        /// How long a closed channel is kept.
        before: u64,
    },
}

#[derive(Args)]
struct JournalArgs {
    #[command(subcommand)]
    action: Option<JournalAction>,
    /// Project: an id prefix or a path inside it (default: current directory).
    #[arg(help = "Project ID prefix or path", long_help)]
    #[arg(long, value_name = "ID|PATH")]
    project: Option<String>,
    /// Only entries after this sequence number (`120`), or within this
    /// long (`2h`, `7d`).
    #[arg(help = "Show entries after this sequence number", long_help)]
    #[arg(long, value_name = "SEQ|DURATION")]
    since: Option<String>,
    /// Only entries up to this sequence number.
    #[arg(long)]
    until: Option<u64>,
    /// Only entries by this agent.
    #[arg(long)]
    agent: Option<String>,
    /// Only entries made on this branch.
    #[arg(long)]
    branch: Option<String>,
    /// release, note, commit, join, leave, or handoff.
    #[arg(long)]
    kind: Option<String>,
    /// Only entries touching this file, or anything beneath a directory.
    #[arg(help = "File or directory to match", long_help)]
    #[arg(long)]
    path: Option<String>,
    /// Full-text search over summaries.
    #[arg(long)]
    grep: Option<String>,
    /// How many of the newest matching entries to show.
    #[arg(short = 'n', long, default_value_t = 50)]
    limit: usize,
    /// Keep printing entries as they are appended.
    #[arg(long)]
    follow: bool,
    /// Only what the reader has not been shown yet: the human's cursor,
    /// or an agent's with --as.
    #[arg(help = "Show entries new to the reader", long_help)]
    #[arg(long, conflicts_with = "follow")]
    new: bool,
    /// With --new: mark what was shown as seen.
    #[arg(long, requires = "new")]
    ack: bool,
    /// With --new: show entries from every branch instead of counting them.
    #[arg(help = "Include every branch with --new", long_help)]
    #[arg(long, requires = "new")]
    all_branches: bool,
    /// With --new: reader identity (defaults to AGENTDOCKER_AGENT_ID, then user).
    #[arg(help = "Reader for --new", long_help)]
    #[arg(long = "as", value_name = "AGENT", requires = "new")]
    reader: Option<String>,
}

#[derive(Subcommand)]
enum CheckpointAction {
    /// Forget checkpoints older than this whose sessions have finished, with
    /// the handoff bundles carrying them. Live sessions' checkpoints stay.
    #[command(about = "Forget old checkpoints from finished sessions", long_about)]
    Prune {
        /// Age, as `30m`, `12h`, `30d`, or seconds.
        #[arg(long, value_name = "DURATION")]
        older_than: String,
        /// Only this agent's checkpoints (default: every finished session's).
        #[arg(help = "Show this agent's checkpoints", long_help)]
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: Option<String>,
    },
}

/// `--since 120` is a sequence bound the daemon applies; `--since 2h` is a
/// time the CLI applies to what comes back.
fn since_bounds(
    text: Option<&str>,
) -> Result<(Option<u64>, Option<chrono::DateTime<chrono::Utc>>)> {
    let Some(text) = text else {
        return Ok((None, None));
    };
    let (seq, secs) = seq_or_duration(text)?;
    let at = secs.and_then(|secs| {
        chrono::Duration::try_seconds(i64::try_from(secs).ok()?)
            .and_then(|age| chrono::Utc::now().checked_sub_signed(age))
    });
    Ok((seq, at))
}

/// `--before 30d` is an age; `--before 120` is a sequence number.
fn seq_or_duration(text: &str) -> Result<(Option<u64>, Option<u64>)> {
    if let Ok(seq) = text.trim().parse::<u64>() {
        return Ok((Some(seq), None));
    }
    let age = agentdocker_core::config::parse_duration(text).map_err(|error| anyhow!(error))?;
    Ok((
        None,
        Some(u64::try_from(age.num_seconds()).unwrap_or(u64::MAX)),
    ))
}

#[derive(Subcommand)]
enum JournalAction {
    /// Append a note to the journal of the agent's project.
    Add {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
        summary: String,
    },
    /// Drop entries below a sequence number, or older than an age.
    #[command(about = "Remove entries by age or sequence number", long_about)]
    Prune {
        /// A sequence number (`120`) or an age (`30d`, `12h`, `45m`).
        #[arg(help = "Sequence number or age to prune before", long_help)]
        #[arg(long, value_name = "SEQ|DURATION")]
        before: String,
        /// Project: an id prefix or a path inside it (default: current directory).
        #[arg(help = "Project ID prefix or path", long_help)]
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
    },
}

/// A project's pause: the reason holds its agents until `--lift`.
#[derive(Args)]
struct PauseArgs {
    /// Why; what the agents read. Not with --lift or --list.
    #[arg(help = "Reason to show the agents", long_help)]
    reason: Option<String>,
    /// Lift the pause: the agents get a `resume` message and may take
    /// leases again.
    #[arg(help = "Resume work and notify the agents", long_help)]
    #[arg(long, conflicts_with_all = ["reason", "list"])]
    lift: bool,
    /// The projects that are paused, and why.
    #[arg(long, conflicts_with_all = ["reason", "lift", "project"])]
    list: bool,
    /// Project id, root or unique prefix (default: the one this
    /// directory is in).
    #[arg(help = "Project ID, root or unique prefix", long_help)]
    #[arg(long, value_name = "ID|PATH")]
    project: Option<String>,
    /// Who is asking (defaults to you, or the session this runs in).
    #[arg(help = "Who is asking", long_help)]
    #[arg(long, env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
    from: Option<String>,
}

#[derive(Args)]
struct SendArgs {
    /// Sender; defaults to this agent's identity, or `user` in a human terminal.
    #[arg(help = "Agent sending the message", long_help)]
    #[arg(long, env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
    from: Option<String>,
    /// Agent id/name or `role:<name>` (the one agent holding that role in
    /// the sender's project), `project` (everyone working in this
    /// directory's project) or `project:<id|path>`, `topic:<name>`, or `all`.
    #[arg(help = "Message recipient or group", long_help)]
    #[arg(long)]
    to: String,
    /// Message kind: chat, task, handoff, question, answer, notice...
    #[arg(help = "Kind of message", long_help)]
    #[arg(long, default_value = "chat")]
    kind: String,
    /// Id of the message this replies to.
    #[arg(long)]
    reply_to: Option<String>,
    /// Message text, sent as {"text": ...}.
    text: Option<String>,
    /// Raw JSON payload instead of text.
    #[arg(long, conflicts_with = "text")]
    json: Option<String>,
    /// A typed reference beside the text, `kind:target` (repeatable, at
    /// most 16): path, commit, pr, url, task (a card's key or id), message
    /// or memory.
    #[arg(help = "Reference in kind:target form", long_help)]
    #[arg(long = "link", value_name = "KIND:TARGET", value_parser = parse_link)]
    links: Vec<agentdocker_core::Link>,
    /// Your own token for this one send (a UUID, say): repeating the
    /// command with the same key after a lost answer queues nothing and
    /// prints the first message id again.
    #[arg(help = "Key to avoid duplicate sends on retry", long_help)]
    #[arg(long, value_name = "KEY")]
    idempotency_key: Option<String>,
}

/// Its own struct, like `SendArgs`: the top-level command enum is parsed
/// on a test thread's small stack, and every field added there in place
/// brings the derived parser nearer to overflowing it.
#[derive(Args)]
struct CheckpointArgs {
    #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
    #[arg(
        help = "Agent name, ID or unique prefix",
        long_help = "Agent id, name or unique prefix (defaults to this session)."
    )]
    agent: String,
    key: String,
    #[arg(long)]
    #[arg(help = "Task the replacement session should continue.")]
    task: String,
    #[arg(long = "assumption")]
    #[arg(
        help = "Assumption to review during recovery",
        long_help = "Assumption to review during recovery (repeatable)."
    )]
    assumptions: Vec<String>,
    #[arg(long = "next")]
    #[arg(help = "Next action for the replacement (repeatable).")]
    next_steps: Vec<String>,
    /// A typed reference for the replacement to open first, `kind:target` (repeatable).
    #[arg(help = "Reference for the next agent", long_help)]
    #[arg(long = "link", value_name = "KIND:TARGET", value_parser = parse_link)]
    links: Vec<agentdocker_core::Link>,
    #[arg(long)]
    #[arg(
        help = "Release leases after saving the checkpoint",
        long_help = "Release this agent’s leases only after saving the checkpoint."
    )]
    release_leases: bool,
}

#[derive(Args)]
struct HandoffArgs {
    #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
    /// Agent id, name or unique prefix (defaults to this session).
    #[arg(help = "Agent name, ID or unique prefix", long_help)]
    agent: String,
    /// The recipient: id, name or unique prefix, or `role:<name>` for the one agent holding that role in this project.
    #[arg(help = "Recipient's name, ID or unique prefix", long_help)]
    to: String,
    #[arg(long)]
    /// What the recipient should continue.
    task: Option<String>,
    #[arg(long)]
    /// Anything the daemon does not already know.
    note: Option<String>,
    /// A typed reference for the recipient to open first, `kind:target` (repeatable).
    #[arg(help = "Reference for the recipient", long_help)]
    #[arg(long = "link", value_name = "KIND:TARGET", value_parser = parse_link)]
    links: Vec<agentdocker_core::Link>,
    #[arg(long)]
    /// Move this agent's leases to the recipient when it accepts, instead of releasing them now.
    #[arg(help = "Transfer leases when the recipient accepts", long_help)]
    transfer_leases: bool,
    #[arg(long)]
    /// Retries with the same key return the same bundle.
    key: Option<String>,
}

/// `kind:target` from the command line, checked for its kind's shape.
/// A role's tools as `roles add` and `roles set` ask for them: the named
/// ones, each a tool the MCP server offers; an empty list for
/// `--all-tools`, which lifts the limit; nothing when neither is given.
fn role_tools(tools: Option<Vec<String>>, all_tools: bool) -> Result<Option<Vec<String>>> {
    if all_tools {
        return Ok(Some(Vec::new()));
    }
    let Some(tools) = tools else {
        return Ok(None);
    };
    let tools: Vec<String> = tools
        .iter()
        .map(|tool| tool.trim())
        .filter(|tool| !tool.is_empty())
        .map(str::to_owned)
        .collect();
    if tools.is_empty() {
        bail!("name the tools, or use --all-tools to offer every one");
    }
    let known = mcp::tool_names();
    if let Some(unknown) = tools.iter().find(|tool| !known.contains(tool)) {
        bail!(
            "no MCP tool is called {unknown}; the tools are {}",
            known.join(", ")
        );
    }
    Ok(Some(tools))
}

/// A link as the command line writes it. A task link may name its card
/// by the key a person reads on the board (`task:AD-12`); it is stored by
/// the card's id, which [`card_links`] looks up before the link is sent.
fn parse_link(text: &str) -> Result<agentdocker_core::Link, String> {
    if let Some(key) = text.strip_prefix("task:")
        && card_key(key)
    {
        return Ok(agentdocker_core::Link::new(
            agentdocker_core::LinkKind::Task,
            key,
        ));
    }
    agentdocker_core::Link::parse(text).map_err(str::to_owned)
}

/// Whether `release` was given a resource rather than a lease's id: an id
/// is a run of hex digits, and a resource has a kind (`task:…`) or is a
/// path. A lease id must stay unambiguous, so a bare word of hex digits
/// is always an id, even where `claim` would take it for a file of that
/// name: `./abc` or `path:abc` says the file.
fn names_a_resource(text: &str) -> bool {
    text.contains([':', '/', '.']) || !text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether a task link's target reads as a card's key, `<board>-<number>`,
/// rather than as its id (hex digits, which have no dash).
fn card_key(target: &str) -> bool {
    target.rsplit_once('-').is_some_and(|(board, number)| {
        !board.is_empty()
            && board
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            && !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
    })
}

/// The links as they are sent: each task link that named its card by key
/// names it by id instead. A key no card has is the daemon's `not_found`,
/// before anything is sent.
async fn card_links(
    client: &Client,
    mut links: Vec<agentdocker_core::Link>,
) -> Result<Vec<agentdocker_core::Link>> {
    for link in &mut links {
        if link.kind != agentdocker_core::LinkKind::Task || !card_key(&link.target) {
            continue;
        }
        let found = client
            .call(&Request::TaskGet {
                task: link.target.clone(),
            })
            .await
            .with_context(|| format!("the link task:{} names no card", link.target))?;
        if let Response::TaskDetail { task, .. } = found {
            link.target = task.id.to_string();
        }
    }
    Ok(links)
}

/// How long a standby listens, in seconds, from `8h`, `30m` or `90s` (at
/// most 24h), or `off` for none.
fn parse_standby(text: &str) -> Result<u64, String> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("off") {
        return Ok(0);
    }
    let split = text.char_indices().last().map_or(0, |(at, _)| at);
    let (count, unit) = text.split_at(split);
    let count: u64 = count
        .parse()
        .ok()
        .filter(|count| *count > 0)
        .ok_or_else(|| format!("{text:?} is neither `off` nor a span like 8h, 30m or 90s"))?;
    let seconds = match unit {
        "s" => Some(count),
        "m" => count.checked_mul(60),
        "h" => count.checked_mul(3600),
        _ => None,
    }
    .ok_or_else(|| format!("{text:?}: a standby is a number of s, m or h"))?;
    if seconds > agentdocker_core::agent::STANDBY_MAX_SECS {
        return Err(format!("{text:?}: a standby is at most 24h"));
    }
    Ok(seconds)
}

/// A moment from the command line: an RFC 3339 time, or a span from now
/// in minutes, hours, days or weeks (`90m`, `12h`, `7d`, `2w`).
fn parse_when(text: &str) -> Result<chrono::DateTime<chrono::Utc>, String> {
    if let Ok(when) = chrono::DateTime::parse_from_rfc3339(text) {
        return Ok(when.with_timezone(&chrono::Utc));
    }
    // The unit is the last character, whatever its width.
    let split = text.char_indices().last().map_or(0, |(at, _)| at);
    let (count, unit) = text.split_at(split);
    let count: i64 = count
        .parse()
        .ok()
        .filter(|count| *count > 0)
        .ok_or_else(|| format!("{text:?} is neither an RFC 3339 time nor a span like 12h or 7d"))?;
    let span = match unit {
        "m" => chrono::Duration::try_minutes(count),
        "h" => chrono::Duration::try_hours(count),
        "d" => chrono::Duration::try_days(count),
        "w" => chrono::Duration::try_weeks(count),
        _ => None,
    }
    .ok_or_else(|| format!("{text:?}: a span is a number of m, h, d or w"))?;
    chrono::Utc::now()
        .checked_add_signed(span)
        .ok_or_else(|| format!("{text:?} is too far away"))
}

/// A moment past: an RFC 3339 time, a date (its midnight, UTC), or a span
/// ago such as 90m, 12h, 3d or 2w.
fn parse_past(text: &str) -> Result<chrono::DateTime<chrono::Utc>, String> {
    if let Ok(when) = chrono::DateTime::parse_from_rfc3339(text) {
        return Ok(when.with_timezone(&chrono::Utc));
    }
    if let Ok(day) = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Ok(day.and_time(chrono::NaiveTime::MIN).and_utc());
    }
    let ahead = parse_when(text)
        .map_err(|_| format!("{text:?} is neither an RFC 3339 time, a date nor a span like 3d"))?;
    let now = chrono::Utc::now();
    Ok(now - (ahead - now))
}

#[derive(Args)]
struct UsageStorageArgs {
    /// Existing private AgentDocker state home to inspect; no database is created or migrated.
    #[arg(help = "Existing state directory to inspect", long_help)]
    #[arg(long)]
    home: PathBuf,
}

#[derive(Args)]
struct UsageScanArgs {
    /// Codex JSONL file or directory; repeat for additional selected inputs.
    #[arg(help = "Codex JSONL file or directory", long_help)]
    #[arg(long, required_unless_present = "claude")]
    codex: Vec<PathBuf>,
    /// Claude JSONL file or directory; repeat for additional selected inputs.
    #[arg(help = "Claude JSONL file or directory", long_help)]
    #[arg(long, required_unless_present = "codex")]
    claude: Vec<PathBuf>,
    /// From an RFC3339 timestamp or duration; defaults to the earliest selected sample.
    #[arg(help = "Start time or duration", long_help)]
    #[arg(long)]
    since: Option<String>,
    /// Until an RFC3339 timestamp; defaults to the captured scan start time.
    #[arg(help = "End time in RFC 3339 form", long_help)]
    #[arg(long)]
    until: Option<chrono::DateTime<chrono::Utc>>,
    /// Group the JSON report by model, provider or UTC hour.
    #[arg(help = "Group the JSON report by this field", long_help)]
    #[arg(long, default_value = "model", value_parser = ["model", "provider", "hour"])]
    by: String,
}

#[derive(Args)]
struct UsageArgs {
    /// Only this agent (id, name or unique prefix); explicit query filter.
    #[arg(help = "Include only this agent", long_help)]
    // This selects whose usage is included, not the request's sender identity.
    // Inheriting AGENTDOCKER_AGENT_ID would silently hide other agents' totals.
    #[arg(long = "agent", visible_alias = "as")]
    agent: Option<String>,
    /// Only agents in this project.
    #[arg(long, value_name = "ID|PATH")]
    project: Option<String>,
    /// From when: a duration back from now (`30m`, `24h`, `7d`) or an RFC 3339 time.
    #[arg(help = "Start time or how far back to look", long_help)]
    #[arg(long)]
    since: Option<String>,
    /// Until when, RFC 3339; now when not given.
    #[arg(long)]
    until: Option<chrono::DateTime<chrono::Utc>>,
    /// One row per agent, model, provider, project, hour, card (the board card held) or role.
    #[arg(help = "Group totals by this field", long_help)]
    #[arg(long, default_value = "agent", value_parser = ["agent", "model", "provider", "project", "hour", "card", "role"])]
    by: String,
    /// The report as JSON, as the daemon answered it.
    #[arg(long)]
    json: bool,
}

/// Its own struct, as `RunArgs` is: every field added
/// straight to `Command` costs the parser's stack, and a test thread has
/// little of it.
#[derive(Args)]
struct ReconnectArgs {
    /// The ended session: id, name or unique prefix.
    agent: String,
    /// Keep the reconnected session running in the background and print its id,
    /// instead of opening or attaching to its terminal here.
    #[arg(help = "Keep the session running in the background", long_help)]
    #[arg(long)]
    detach: bool,
    /// The Claude Code executable when it is not on PATH as `claude`.
    #[arg(help = "Path to the Claude Code executable", long_help)]
    #[arg(long, value_name = "PATH")]
    claude: Option<PathBuf>,
    /// The Codex executable when it is not on PATH as `codex`.
    #[arg(help = "Path to the Codex executable", long_help)]
    #[arg(long, value_name = "PATH")]
    codex: Option<PathBuf>,
    /// The Antigravity CLI executable when it is not on PATH as `agy`.
    #[arg(help = "Path to the Antigravity CLI executable", long_help)]
    #[arg(long, value_name = "PATH")]
    agy: Option<PathBuf>,
}

#[derive(Args)]
struct RoleArgs {
    #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
    /// Agent id, name or unique prefix (defaults to this session; omitted interactively opens the picker).
    #[arg(help = "Agent name, ID or unique prefix", long_help)]
    agent: Option<String>,
    /// The roles it holds from now on, from its project's palette
    /// (`agentdocker roles`): `reviewer`, or `reviewer tester`.
    #[arg(help = "Roles the agent will hold", long_help)]
    #[arg(conflicts_with_all = ["clear", "add", "remove"])]
    roles: Vec<String>,
    /// Give it this role as well; repeat for several.
    #[arg(long)]
    add: Vec<String>,
    /// Take this role from it; repeat for several.
    #[arg(long)]
    remove: Vec<String>,
    /// Take all its roles away.
    #[arg(long, conflicts_with_all = ["add", "remove"])]
    clear: bool,
}

#[derive(Args)]
struct ContestArgs {
    #[command(subcommand)]
    command: ContestCommand,
}

#[derive(Subcommand)]
enum ContestCommand {
    /// Announce a task and fix the measure that ranks the attempts.
    #[command(about = "Set a task and choose how to rank attempts", long_about)]
    Open {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
        /// What everyone is attempting.
        task: String,
        /// What is compared: `seconds` (how long each entry's own
        /// validation took, as the daemon timed it — nobody reports it)
        /// or any other name, which entrants report themselves.
        #[arg(help = "How to rank attempts", long_help)]
        #[arg(long, default_value = "seconds")]
        measure: String,
        /// More is better, rather than less.
        #[arg(long)]
        higher_is_better: bool,
        /// Differences smaller than this are ties for review to settle.
        #[arg(help = "Differences below this count as ties", long_help)]
        #[arg(long, default_value_t = 0.0, allow_negative_numbers = true)]
        noise: f64,
        /// Other entrants; more may join while it is open.
        #[arg(long)]
        entrant: Vec<String>,
        /// Project to open it in; defaults to the opener's own.
        #[arg(help = "Project to hold the contest in", long_help)]
        #[arg(long, value_name = "ID|PATH")]
        project: Option<String>,
        /// Do not open a channel for the entrants.
        #[arg(long)]
        no_channel: bool,
    },
    /// Join an open contest.
    Enter {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
        contest: String,
    },
    /// Submit an attempt: the validation that says it works, and — for a
    /// reported measure — the number it scored.
    #[command(about = "Submit a validated attempt", long_about)]
    Submit {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
        contest: String,
        /// A passing validation of your own, from `agentdocker validate`.
        #[arg(help = "Your passing validation", long_help)]
        validation: String,
        /// The score, for a contest ranked by a reported measure. A
        /// measure can legitimately be negative — a delta, a margin —
        /// so a leading minus is a number here, not another flag.
        #[arg(help = "Score for this attempt", long_help)]
        #[arg(long, allow_negative_numbers = true)]
        score: Option<f64>,
    },
    /// Show where a contest stands.
    Show { contest: String },
    /// Declare the answer. Without `--winner` the ranking decides, which
    /// it can only do when the metric actually separated the entries.
    #[command(about = "Choose a winner and close the contest", long_about)]
    Close {
        #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
        agent: String,
        contest: String,
        /// Who won. Omit it to let the ranking decide, which it can only
        /// do when the entries are further apart than the noise floor.
        #[arg(help = "Winner to choose instead of using the ranking", long_help)]
        #[arg(long)]
        winner: Option<String>,
        /// Why, in a sentence. It goes to the channel and the journal,
        /// which is where anyone reads back what was decided and on what
        /// grounds.
        #[arg(help = "Reason to give the channel", long_help)]
        #[arg(long)]
        resolution: Option<String>,
    },
}

#[derive(Args)]
struct ClaimArgs {
    /// Agent id, name or unique prefix (defaults to this session).
    #[arg(help = "Agent name, ID or unique prefix", long_help)]
    #[arg(long = "as", env = "AGENTDOCKER_AGENT_ID", hide_env_values = true)]
    agent: Option<String>,
    /// `kind:value`. A bare path becomes `path:<absolute>`; it need not exist yet.
    #[arg(help = "Resource name or path", long_help)]
    resource: String,
    /// Allow other shared holders; blocks exclusive ones.
    #[arg(help = "Allow other shared holders", long_help)]
    #[arg(long)]
    shared: bool,
    /// Seconds until the lease expires unless renewed.
    #[arg(long, default_value_t = DEFAULT_LEASE_TTL_SECS)]
    ttl: u64,
    /// What you are doing with it, for other agents to read.
    #[arg(help = "What the resource is needed for", long_help)]
    #[arg(long)]
    note: Option<String>,
    /// Seconds to wait for the resource to free up instead of failing at once.
    #[arg(help = "Seconds to wait for the resource", long_help)]
    #[arg(long, default_value_t = 0)]
    wait: u64,
    /// Your place in the wait queue, from -9 to 9: higher is served first,
    /// the oldest first among equals. A ring of waits is broken at the
    /// lowest, so a high priority can keep a low one waiting.
    #[arg(help = "Priority in the wait queue", long_help)]
    #[arg(long, default_value_t = 0, allow_negative_numbers = true)]
    priority: i8,
    /// How much of a `quota:` resource to take. A quota is spent rather
    /// than occupied, so several agents hold one at once and what
    /// decides is whether the sum fits its capacity.
    #[arg(help = "Amount of quota to take", long_help)]
    #[arg(long)]
    amount: Option<u64>,
    /// Who inside this session takes it, where the session runs several
    /// agents in one process (a Claude Code in-process teammate's id):
    /// kept on the lease and named in a refusal.
    #[arg(help = "Teammate claiming the lease", long_help)]
    #[arg(long)]
    actor: Option<String>,
    /// Only a new lease will do: one you already hold is in the way like
    /// anybody else's, and is not renewed. For a slot one process at a
    /// time may use (the machine's build slot): a second worker claiming
    /// as the same agent then waits, with `--wait`, or is refused,
    /// instead of being told it holds what the first one holds.
    #[arg(help = "Require a new lease", long_help)]
    #[arg(long)]
    fresh: bool,
}

/// The seconds a claim asks the daemon to wait. The first ask carries the
/// whole wait, however long building the request took: taking the time
/// already spent off it and rounding down would turn `--wait 1` into no
/// wait at all. A later ask, after a fresh claim met the agent's own
/// lease, carries what is left in whole seconds, rounded down, so the
/// daemon is never asked to wait past the deadline.
fn claim_wait_secs(wait: std::time::Duration, elapsed: std::time::Duration, first: bool) -> u64 {
    if first {
        wait.as_secs()
    } else {
        wait.saturating_sub(elapsed).as_secs()
    }
}

/// How long a fresh claim waits before asking again while another worker
/// of the same agent holds the lease.
const FRESH_RETRY: std::time::Duration = std::time::Duration::from_secs(2);

/// Stack for the thread that does the work. Clap's derived parser for
/// this many commands and the one future behind every command want more
/// than a Windows main thread has (1 MiB, against 8 on Unix): a debug
/// build overflowed it on `ping` on the first Windows runner (#206).
/// Reserving this costs nothing until it is touched.
const MAIN_STACK: usize = 32 << 20;

/// What the adder of a standing memory is told when a new session will
/// meet it by its first words only: that it is too long by itself, when
/// nothing else is in its way, or else how full what a session is told is.
fn no_room_said(full: &agentdocker_core::memory::NoRoom) -> String {
    use agentdocker_core::memory::SESSION_BLOCK_BYTES;
    let limits = format!(
        "{} characters of memories, as lines within {} bytes",
        full.budget, SESSION_BLOCK_BYTES
    );
    if full.alone {
        return format!(
            "kept, but a new session is told it by its first words only: it is too long to be told in full at a session's start, whatever else is kept (a session is told {limits}). Supersede it with a shorter one to have it told in full"
        );
    }
    format!(
        "kept, but a new session is told it by its first words only: what a session is told in full ({limits}) has no room for it beside the {} standing {} it tells in full ({} characters); {} standing {} now told by first words only. Supersede a longer one with a shorter to make room (`agentdocker memory profile --session` shows what a session is told)",
        full.told,
        if full.told == 1 { "memory" } else { "memories" },
        full.used,
        full.left_out,
        if full.left_out == 1 {
            "memory is"
        } else {
            "memories are"
        },
    )
}

/// The standing memories told by their first words only, as `memory
/// profile` lists them on stderr under `said`.
fn left_out_said(said: &str, left_out: &[agentdocker_core::memory::LeftOut]) -> String {
    let mut text = said.to_owned();
    for memory in left_out {
        text.push_str(&format!(
            "\n  {}  {} ({} characters)",
            memory.id, memory.headline, memory.chars
        ));
    }
    text
}

/// A command ends with a status a script can branch on: the daemon's
/// answer by its class (see [`client::exit_code`]), anything else as
/// unexpected. The words go to stderr as they always did.
fn main() {
    if let Some(arguments) = daemon_arguments(std::env::args_os().collect()) {
        // What the separate `agentd` binary did: its error, and status 1.
        if let Err(error) = agentd::main_from(arguments) {
            eprintln!("Error: {error:?}");
            std::process::exit(1);
        }
        return;
    }
    if let Err(error) = agentd::initialize_storage_platform() {
        eprintln!("Error: {error:#}");
        std::process::exit(client::exit_code_for(&error));
    }
    let worker = std::thread::Builder::new()
        .name("agentdocker".into())
        .stack_size(MAIN_STACK)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("a runtime")
                .block_on(run())
        })
        .expect("a thread with room to run the command");
    match worker.join() {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            if let Some(refusal) = error.downcast_ref::<reconnect::TerminalRefusal>() {
                eprintln!("Error: {refusal}");
            } else if !error.is::<codex_input::external::launch::ReportedToLauncher>() {
                eprintln!("Error: {error:#}");
            }
            std::process::exit(client::exit_code_for(&error));
        }
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// The daemon's own command line when this process is to run the daemon:
/// every argument when it was invoked as `agentd`, and those after `run`
/// for `agentdocker daemon run`, under that name for its usage text.
/// `None` runs the CLI.
fn daemon_arguments(mut arguments: Vec<std::ffi::OsString>) -> Option<Vec<std::ffi::OsString>> {
    let invoked = arguments.first().cloned().unwrap_or_default();
    if agentdocker_host::program::Role::invoked_as(&invoked)
        == agentdocker_host::program::Role::Daemon
    {
        return Some(arguments);
    }
    if arguments.get(1).is_some_and(|word| word == "daemon")
        && arguments.get(2).is_some_and(|word| word == "run")
    {
        arguments.splice(0..3, ["agentdocker daemon run".into()]);
        return Some(arguments);
    }
    None
}

async fn run() -> Result<()> {
    agentdocker_host::installation::redirect_managed_launcher()?;
    let mut installation_pin = agentdocker_host::installation::pin_current_executable()?;
    let cli = Cli::parse();
    let socket = cli.socket.clone();
    let client = Client::new(cli.socket);

    let Some(command) = cli.command else {
        return guided::run_bare(client).await;
    };

    match command {
        Command::Start(args) => guided::run_start(client, args).await?,
        Command::IdentityRepair {
            home,
            keep,
            retire,
            apply,
        } => {
            print_json(&agentd::reconcile::repair(
                &home,
                &keep,
                &retire,
                apply.as_deref(),
            )?)?;
        }
        Command::ImageBuild {
            engine,
            connection,
            context,
            file,
            timeout,
            json,
        } => {
            let context = std::env::current_dir()?.join(context);
            let response = client
                .call(&Request::BuildImage {
                    spec: agentdocker_core::ImageBuildSpec {
                        engine,
                        connection,
                        context,
                        recipe: file,
                        timeout_secs: timeout,
                    },
                })
                .await?;
            match response {
                Response::ImageBuild { build } if !json => println!("{}", build.id),
                response @ Response::ImageBuild { .. } => print_json(&response)?,
                _ => bail!("unexpected image build response"),
            }
        }
        Command::Images => print_json(&client.call(&Request::Images).await?)?,
        Command::Observe { agent, paths } => {
            print_json(&client.call(&Request::Observe { agent, paths }).await?)?;
        }
        Command::Stale { agent, paths } => {
            let response = client.call(&Request::Stale { agent, paths }).await?;
            print_json(&response)?;
            if matches!(response, Response::Stale { stale } if !stale.is_empty()) {
                bail!("context is stale; reread the reported paths");
            }
        }
        Command::Reads { agent } => {
            print_json(&client.call(&Request::Reads { agent }).await?)?;
        }
        Command::Checkpoint(CheckpointArgs {
            agent,
            key,
            task,
            assumptions,
            next_steps,
            links,
            release_leases,
        }) => {
            let links = card_links(&client, links).await?;
            let response = client
                .call(&Request::Checkpoint {
                    agent,
                    key,
                    task,
                    assumptions,
                    next_steps,
                    links,
                    release_leases,
                })
                .await?;
            if let Response::Checkpoint { checkpoint } = response {
                println!("{}", checkpoint.id);
            } else {
                bail!("unexpected checkpoint response");
            }
        }

        Command::Resume {
            agent,
            checkpoint,
            acknowledge,
        } => print_json(
            &client
                .call(&Request::Resume {
                    agent,
                    checkpoint,
                    acknowledge,
                })
                .await?,
        )?,
        Command::Checkpoints { agent, all, action } => match action {
            None => {
                let agent = if all { None } else { agent };
                print_json(&client.call(&Request::Checkpoints { agent }).await?)?;
            }
            Some(CheckpointAction::Prune { older_than, agent }) => {
                let age = agentdocker_core::config::parse_duration(&older_than)
                    .map_err(|error| anyhow!(error))?;
                let request = Request::CheckpointPrune {
                    agent,
                    older_than_secs: u64::try_from(age.num_seconds()).unwrap_or(u64::MAX),
                };
                if let Response::Pruned { removed } = client.call(&request).await? {
                    println!("removed {removed} checkpoints");
                }
            }
        },
        Command::Handoff(HandoffArgs {
            agent,
            to,
            task,
            note,
            links,
            transfer_leases,
            key,
        }) => {
            let links = card_links(&client, links).await?;
            let request = Request::Handoff {
                agent,
                to: Some(to),
                task,
                note,
                transfer_leases,
                key,
                links,
            };
            match client.call(&request).await? {
                Response::Handoff { bundle } => println!("{}", bundle.id),
                other => bail!("unexpected reply to handoff: {other:?}"),
            }
        }
        Command::Handoffs { agent } => {
            print_json(&client.call(&Request::Handoffs { agent }).await?)?
        }
        Command::Export { agent, task, note } => {
            let request = Request::Handoff {
                agent,
                to: None,
                task,
                note,
                transfer_leases: false,
                key: None,
                links: Vec::new(),
            };
            match client.call(&request).await? {
                Response::Handoff { bundle } => print_json(&bundle)?,
                other => bail!("unexpected reply to export: {other:?}"),
            }
        }
        Command::Import { agent, file } => {
            let raw = match &file {
                Some(path) => read_import(
                    std::fs::File::open(path)
                        .with_context(|| format!("cannot read {}", path.display()))?,
                )?,
                None => read_import(std::io::stdin())?,
            };
            let bundle: agentdocker_core::HandoffBundle =
                serde_json::from_str(&raw).context("not a handoff bundle")?;
            let request = Request::Import {
                agent,
                bundle: Box::new(bundle),
            };
            match client.call(&request).await? {
                Response::Handoff { bundle } => println!("{}", bundle.id),
                other => bail!("unexpected reply to import: {other:?}"),
            }
        }
        Command::Validations { agent } => {
            print_json(&client.call(&Request::Validations { agent }).await?)?
        }
        Command::Validate {
            agent,
            command,
            timeout,
        } => {
            let response = client
                .call(&Request::Validate {
                    agent,
                    command,
                    timeout_secs: timeout,
                })
                .await?;
            if let Response::Validation { validation, .. } = &response {
                println!("{}", validation.id);
            }
            if !matches!(response, Response::Validation { passed: true, .. }) {
                bail!(
                    "validation did not pass for unchanged content; inspect its log and evidence"
                );
            }
        }
        Command::Commit {
            agent,
            message,
            all,
            push,
        } => {
            let response = client
                .call(&Request::Commit {
                    agent,
                    message,
                    all,
                    push,
                })
                .await?;
            if let Response::Committed {
                head,
                branch,
                files,
                pushed,
            } = response
            {
                // The id on stdout and nothing else, like every other
                // command that makes something: `head=$(agentdocker
                // commit -m …)` has to give a usable sha. What it did
                // goes to stderr, where a person still sees it and a
                // pipeline does not.
                println!("{head}");
                let where_ = branch.unwrap_or_else(|| "a detached HEAD".to_owned());
                eprintln!(
                    "on {where_}, {files} file{}{}",
                    if files == 1 { "" } else { "s" },
                    if pushed { ", pushed" } else { "" }
                );
            }
        }
        Command::ReportCommit { witness } => {
            print_json(&gate::report_commit(&witness).await?)?;
        }
        Command::WorktreeCreate {
            agent,
            path,
            branch,
            from,
            seed_build,
        } => {
            match client
                .call(&Request::WorktreeCreate {
                    agent,
                    // A relative path is the caller's, not the daemon's.
                    path: path.as_deref().map(absolute_path),
                    branch,
                    from,
                    seed_build,
                })
                .await?
            {
                Response::Worktree {
                    path,
                    seeded,
                    unwitnessed,
                    ..
                } => {
                    // The path alone on stdout, for `cd "$(…)"`; what
                    // became of each seed, and why commits there are not
                    // witnessed if they are not, on stderr.
                    println!("{}", path.display());
                    for line in seeded.iter().map(format::seeded) {
                        eprintln!("{line}");
                    }
                    if let Some(why) = unwitnessed {
                        eprintln!("commits made there with git are not recorded as yours: {why}");
                    }
                }
                _ => bail!("unexpected worktree response"),
            }
        }
        Command::WorktreeDiff { agent } => {
            print_json(&client.call(&Request::WorktreeDiff { agent }).await?)?
        }
        Command::WorktreeRemove {
            agent,
            path,
            branch,
            from,
        } => {
            let request = match agent {
                Some(agent) => Request::WorktreeRemove { agent },
                None => Request::WorktreeRemoveNamed {
                    agent: from.context(
                        "say who asks: --as <agent> (a session started through AgentDocker has it set)",
                    )?,
                    // A relative path is the caller's, not the daemon's.
                    path: path.as_deref().map(absolute_path),
                    branch,
                },
            };
            match client.call(&request).await? {
                Response::WorktreeRemoved {
                    path,
                    branch_removed,
                    note,
                } => println!(
                    "removed {}{}{}",
                    path.display(),
                    if branch_removed {
                        " and its branch"
                    } else {
                        ""
                    },
                    note.map(|n| format!(" ({n})")).unwrap_or_default()
                ),
                other => bail!("unexpected worktree-remove response: {other:?}"),
            }
        }
        Command::Repo(args) => repo::run(args, socket).await?,
        Command::ReviewBranch { agent, patch, json } => {
            match client.call(&Request::ReviewBranch { agent }).await? {
                Response::BranchReview { review } if json => print_json(&review)?,
                Response::BranchReview { review } => format::review(&review, patch),
                other => bail!("unexpected review response: {other:?}"),
            }
        }
        Command::MergeBranch { agent, head } => {
            match client
                .call(&Request::MergeBranch {
                    from: HUMAN.into(),
                    agent,
                    head,
                })
                .await?
            {
                Response::BranchMerged { target, commit } => {
                    println!("merged into {target} as {commit}")
                }
                other => bail!("unexpected merge response: {other:?}"),
            }
        }
        Command::Integrate {
            agent,
            source,
            validation,
            apply,
        } => {
            let response = client
                .call(&Request::Integrate {
                    agent,
                    source,
                    validation,
                    apply,
                })
                .await?;
            print_json(&response)?;
            if matches!(
                response,
                Response::Integration {
                    applied: true,
                    clean: false,
                    ..
                }
            ) {
                bail!(
                    "merge has conflicts; integration lease retained, inspect and resolve or abort with Git"
                );
            }
        }
        Command::RevokeAccess { grant } => {
            print_json(&client.call(&Request::RevokeAccess { grant }).await?)?
        }
        Command::GrantAccess {
            agent,
            container_root,
            ttl,
            token_file,
        } => {
            use std::io::Write;
            #[cfg(unix)]
            use std::os::unix::fs::OpenOptionsExt;
            // Reserve the private output before creating a credential: a
            // mode on Unix, the containing directory's ACL on Windows
            // (where a workspace grant is refused by the daemon anyway).
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options.open(&token_file)?;
            let response = client
                .call(&Request::GrantAccess {
                    agent,
                    container_root,
                    ttl_secs: ttl,
                })
                .await?;
            if let Response::Access {
                grant,
                token,
                socket: _,
                expires_at: _,
            } = response
            {
                if let Err(error) = writeln!(file, "{token}").and_then(|_| file.sync_all()) {
                    let _ = client.call(&Request::RevokeAccess { grant }).await;
                    return Err(error.into());
                }
                println!("{grant}");
            } else {
                bail!("unexpected access response");
            }
        }
        Command::Skill => print!("{}", skill::installed_document()),
        Command::Agentfile(command) => match command {
            AgentfileCommand::Check { file, names, json } => {
                teams::check(file.as_deref(), &names, json)?
            }
            AgentfileCommand::Upgrade { file, print } => teams::upgrade(file.as_deref(), print)?,
            AgentfileCommand::Schema => print!("{}", agentfile::SCHEMA),
        },
        Command::Ping => {
            if let Response::Pong {
                version,
                uptime_secs,
                authority,
                ..
            } = client.call(&Request::Ping).await?
            {
                let fenced = authority
                    .filter(|a| *a != agentdocker_core::protocol::DaemonAuthority::Serving)
                    .map(|a| format!("; {}", service::authority_text(a)))
                    .unwrap_or_default();
                println!(
                    "agentd {version} up {}{fenced}",
                    format::span_secs(uptime_secs)
                );
            }
        }
        Command::Provider(args) => provider_status::run(&client, args).await?,
        Command::Ps {
            all,
            project,
            labels,
            no_discover,
            input_details,
            look,
        } => {
            let caps = out::Caps::stdout(look);
            // What could not be read, for a person to be told: a column
            // that is empty because its answer did not come is not a
            // column of nothing. A script's output says what it always
            // has.
            let mut unread: Vec<&str> = Vec::new();
            let request = Request::List {
                all,
                project: project.as_deref().map(project_selector),
                labels: parse_pairs(&labels)?,
            };
            let Response::Agents {
                agents,
                mut aliases,
            } = client.call(&request).await?
            else {
                return Ok(());
            };
            // A retained quota block can originate in an ended session or
            // another project; filtering the visible rows must not hide it.
            let all_sources = if !all || project.is_some() || !labels.is_empty() {
                match client
                    .call(&Request::List {
                        all: true,
                        project: None,
                        labels: BTreeMap::new(),
                    })
                    .await?
                {
                    Response::Agents {
                        agents,
                        aliases: all_aliases,
                    } => {
                        aliases = all_aliases;
                        Some(agents)
                    }
                    other => anyhow::bail!("unexpected input-readiness response: {other:?}"),
                }
            } else {
                None
            };
            let sources = all_sources.as_deref().unwrap_or(&agents);
            let mut unadopted = Vec::new();
            if !no_discover && project.is_none() && labels.is_empty() {
                if let Response::Processes { processes } = client.call(&Request::Discover).await? {
                    unadopted = processes;
                }
            }
            // What each one is doing comes from the same daemon in a
            // second call rather than from the record, because it is
            // derived: nothing durable says "blocked".
            let activity = match client
                .call(&Request::Activity {
                    agent: None,
                    project: project.as_deref().map(project_selector),
                    all,
                })
                .await
            {
                Ok(Response::Activity { activity }) => activity,
                _ => {
                    unread.push("what each is doing");
                    Vec::new()
                }
            };
            // What each one's provider reported over the last day, beside
            // what it is doing. Nothing to show — collection off, or no
            // tokens yet — adds no column.
            let tokens = match client
                .call(&Request::Usage {
                    project: project.as_deref().map(project_selector),
                    agent: None,
                    since: Some("24h".to_owned()),
                    until: None,
                    by: agentdocker_core::usage::report::Group::Agent,
                })
                .await
            {
                Ok(Response::Usage { report }) => format::tokens_by_agent(&report),
                _ => {
                    unread.push("the day's tokens");
                    HashMap::new()
                }
            };
            // Whether each ended one comes back, from the daemon that
            // schedules it; a daemon that cannot say adds nothing.
            let restarts = match client.call(&Request::Restarts { agent: None }).await {
                Ok(Response::Restarts { outlooks }) => outlooks,
                _ => {
                    unread.push("whether an ended one comes back");
                    BTreeMap::new()
                }
            };
            // One moment for everything this command says: the table's
            // states and times and the detail under it are worked out at
            // the same instant, so the detail cannot contradict a row
            // that was printed a moment before it.
            let now = chrono::Utc::now();
            let decisions = print_agents(
                &Fleet {
                    agents: &agents,
                    unadopted: &unadopted,
                    activity: &activity,
                    input_sources: sources,
                    aliases: &aliases,
                    tokens: &tokens,
                    restarts: &restarts,
                },
                now,
                Printed {
                    caps,
                    unread: &unread,
                },
            )?;
            if input_details {
                for agent in &agents {
                    if let Some(detail) = agent.spec.access_detail() {
                        eprintln!("{}  {detail}", agent.id.short());
                    }
                }
                for issue in readiness_details(&agents, &decisions) {
                    if caps.human {
                        // For a person: what is said of an agent cannot
                        // break the line it is said on.
                        for line in format::recipient_lines(&issue) {
                            eprintln!("{}", out::text::shown(&line));
                        }
                    } else {
                        format::recipient_readiness(&issue);
                    }
                }
            }
            let adoptable = unadopted
                .iter()
                .filter(|p| duplicate_live_holder(p, sources).is_none())
                .count();
            let stderr = out::Caps::stderr(look);
            for note in ps_notices(
                &agents,
                &decisions,
                caps.human,
                input_details,
                adoptable,
                || setup::guided::shell_status().ps_footer(),
            ) {
                if caps.human && stderr.color {
                    eprintln!("{}", out::paint(&note, out::FAINT, stderr));
                } else {
                    eprintln!("{note}");
                }
            }
        }
        Command::Changes {
            project,
            since,
            path,
            agent,
            limit,
        } => {
            let request = Request::Changes {
                project: project_selector(project.as_deref().unwrap_or(".")),
                since_seq: since,
                path: path.as_deref().map(absolute_path),
                agent,
                limit,
            };
            if let Response::Changes { changes } = client.call(&request).await? {
                print_changes(&client, &changes).await?;
            }
        }
        Command::Overlap {
            project,
            since,
            agent,
        } => {
            let request = Request::Overlap {
                project: project_selector(project.as_deref().unwrap_or(".")),
                since_seq: since,
                agent,
            };
            if let Response::Overlap { overlaps } = client.call(&request).await? {
                print_overlaps(&client, &overlaps).await?;
            }
        }
        Command::Blame { path, limit } => {
            let absolute = absolute_path(&path);
            let project = PathBuf::from(&absolute)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| absolute.clone());
            let request = Request::Changes {
                project,
                since_seq: None,
                path: Some(absolute),
                agent: None,
                limit,
            };
            if let Response::Changes { changes } = client.call(&request).await? {
                print_changes(&client, &changes).await?;
            }
        }
        Command::Discover => {
            if let Response::Processes { processes } = client.call(&Request::Discover).await? {
                print_processes(&processes);
            }
        }
        Command::Adopt {
            pid,
            all,
            name,
            runtime,
        } => {
            if all {
                let Response::Processes { processes } = client.call(&Request::Discover).await?
                else {
                    bail!("unexpected reply to discover");
                };
                // Every process is tried; the status is that of the first
                // refusal, since a mixed result has no single class of its
                // own, and each refusal is said with its pid.
                let mut first: Option<client::RemoteError> = None;
                let mut failed = 0;
                for process in processes {
                    match client
                        .call_raw(&Request::Adopt {
                            pid: process.pid,
                            name: None,
                            runtime: None,
                        })
                        .await?
                    {
                        Response::Agent { agent } => println!("{}", agent.id),
                        Response::Error {
                            code,
                            message,
                            details,
                        } => {
                            failed += 1;
                            eprintln!("pid {}: {message}", process.pid);
                            first.get_or_insert(client::RemoteError {
                                code,
                                message,
                                details,
                            });
                        }
                        _ => {}
                    }
                }
                if let Some(first) = first {
                    return Err(anyhow::Error::from(first)
                        .context(format!("{failed} process(es) could not be adopted")));
                }
            } else if let Some(pid) = pid {
                let request = Request::Adopt { pid, name, runtime };
                if let Response::Agent { agent } = client.call(&request).await? {
                    println!("{}", agent.id);
                }
            }
        }
        Command::Channels {
            project,
            all,
            agent,
        } => {
            let request = Request::Channels {
                project: project.as_deref().map(project_selector).unwrap_or_default(),
                all,
                agent,
            };
            if let Response::Channels { channels } = client.call(&request).await? {
                print_channels(&client, &channels).await?;
            }
        }
        Command::Conversations { project, agent } => {
            let request = Request::Conversations {
                project: project.as_deref().map(project_selector),
                reader: agent,
            };
            if let Response::Conversations { conversations } = client.call(&request).await? {
                for c in &conversations {
                    println!("{}", format::conversation_line(c));
                }
            }
        }
        Command::Delivery { message, json } => {
            let request = Request::Delivery {
                message: MessageId::from(message),
            };
            match client.call(&request).await? {
                Response::Delivery { recipients, .. } if json => print_json(&recipients)?,
                Response::Delivery { recipients, .. } => format::delivery(&recipients),
                other => anyhow::bail!("unexpected delivery response: {other:?}"),
            }
        }
        Command::History {
            conversation,
            before,
            limit,
            read,
            agent,
        } => {
            let conversation = agentdocker_core::ConversationId::from(conversation);
            let request = Request::History {
                conversation: conversation.clone(),
                before_seq: before,
                limit,
            };
            if let Response::History { messages } = client.call(&request).await? {
                for m in &messages {
                    println!("{}", format::archived_line(m));
                }
                if read && let Some(last) = messages.last() {
                    // The reader is whoever runs this: an agent's shell has
                    // AGENTDOCKER_AGENT_ID, so its --read moves its own
                    // cursor and acknowledges its own rows, never the
                    // person's.
                    client
                        .call(&Request::MarkRead {
                            conversation,
                            through: last.seq,
                            reader: agent,
                        })
                        .await?;
                }
            }
        }
        Command::Thread {
            message,
            after,
            limit,
        } => {
            if let Response::Thread { root, replies } = client
                .call(&Request::Thread {
                    message: MessageId::from(message),
                    after_seq: after,
                    limit,
                })
                .await?
            {
                println!("{}", format::archived_line(&root));
                for m in &replies {
                    println!("    {}", format::archived_line(m));
                }
            }
        }
        Command::Search {
            query,
            project,
            agent,
            limit,
        } => {
            let request = Request::SearchMessages {
                query,
                project: project.as_deref().map(project_selector),
                reader: agent,
                before_seq: None,
                limit,
            };
            if let Response::History { messages } = client.call(&request).await? {
                for m in &messages {
                    println!("{}", format::archived_line(m));
                }
            }
        }
        Command::Webhook(args) => match args.action {
            WebhookAction::Deliveries {
                webhook,
                limit,
                json,
            } => {
                let response = client
                    .call(&Request::WebhookDeliveries {
                        webhook: webhook.clone(),
                        limit: Some(limit),
                    })
                    .await?;
                let Response::WebhookDeliveries { attempts, .. } = response else {
                    bail!("unexpected response");
                };
                if json {
                    print_json(&attempts)?;
                } else if attempts.is_empty() {
                    println!("no delivery to {webhook} has been attempted yet");
                } else {
                    let rows: Vec<Vec<String>> =
                        attempts.iter().map(format::webhook_attempt_row).collect();
                    format::table(format::WEBHOOK_ATTEMPT_HEADERS, &rows);
                }
            }
        },
        Command::Brief {
            all,
            json,
            project,
            from,
        } => {
            let reader = sender::resolve(&client, from)
                .await?
                .unwrap_or_else(|| HUMAN.into());
            // An agent's brief is of its own project; the person names one,
            // this directory's unless told otherwise.
            let project = match project {
                Some(project) => Some(project),
                None if reader == HUMAN => Some(std::env::current_dir()?.display().to_string()),
                None => None,
            };
            let Response::Brief { mut brief } = client
                .call(&Request::Brief {
                    from: reader.clone(),
                    project: project.clone(),
                })
                .await?
            else {
                bail!("the daemon gave no brief");
            };
            // GitHub's open pull requests, each with the gate's word at its
            // head: asked here, never by the daemon or a session's hook, in
            // a checkout of the project the brief is of.
            let pulls = match brief.repository.clone() {
                Some(repository) => {
                    crate::gate::open_pulls(&client, Some(reader), project, &repository, all).await
                }
                None => Err(anyhow::anyhow!(
                    "the daemon did not say where the project's repository is"
                )),
            };
            if pulls.is_ok() {
                brief.pull_requests_supplied();
            }
            if json {
                let pulls = match &pulls {
                    Ok(pulls) => serde_json::json!({
                        "lines": pulls.lines,
                        "asked": pulls.asked,
                        "more": pulls.more,
                    }),
                    Err(error) => serde_json::json!({ "error": format!("{error:#}") }),
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({ "brief": brief, "pull_requests": pulls })
                    )?
                );
            } else {
                println!(
                    "{}",
                    crate::gate::brief_text(&brief, &pulls, chrono::Utc::now(), all)
                );
            }
        }
        Command::Memory(args) => {
            let here = || -> Result<String> { Ok(std::env::current_dir()?.display().to_string()) };
            let list = |memories: &[agentdocker_core::memory::Memory],
                        replaced: &std::collections::BTreeMap<
                String,
                agentdocker_core::memory::Replaced,
            >| {
                for memory in memories {
                    // When its fact became true, where that is before it
                    // was kept; and what replaced it, in a history.
                    let since = memory
                        .valid_from
                        .map(|at| format!("  true since {}", at.format("%Y-%m-%d")))
                        .unwrap_or_default();
                    let gone = replaced
                        .get(&memory.id)
                        .map(|r| match &r.retired {
                            Some(retired) => format!(
                                "  retired by {} on {} ({}): {}",
                                retired.by,
                                r.at.format("%Y-%m-%d"),
                                r.by,
                                retired.reason.replace('\n', " ")
                            ),
                            None => {
                                format!("  superseded by {} on {}", r.by, r.at.format("%Y-%m-%d"))
                            }
                        })
                        .unwrap_or_default();
                    println!(
                        "{}  {}  {}{since}{gone}",
                        memory.id,
                        format::ago(memory.created_at),
                        memory.text.replace('\n', " ")
                    );
                }
            };
            let none = std::collections::BTreeMap::new();
            match args.action {
                MemoryAction::Add {
                    text,
                    supersedes,
                    standing,
                    forget_after,
                    roles,
                    valid_from,
                    project,
                    from,
                } => {
                    let request = Request::MemoryAdd {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        project: Some(project.map_or_else(here, Ok)?),
                        text,
                        links: Vec::new(),
                        supersedes,
                        standing,
                        forget_after,
                        roles,
                        valid_from,
                    };
                    if let Response::Memory {
                        memory,
                        may_supersede,
                        left_out,
                        ..
                    } = client.call(&request).await?
                    {
                        println!("{}", memory.id);
                        // The id alone goes to stdout, for a script to read.
                        for likely in may_supersede {
                            eprintln!(
                                "may replace {} ({:.0}%)",
                                likely.memory,
                                likely.probability * 100.0
                            );
                        }
                        if let Some(full) = left_out {
                            eprintln!("{}", no_room_said(&full));
                        }
                    }
                }
                MemoryAction::Search {
                    query,
                    limit,
                    as_of,
                    history,
                    project,
                    from,
                } => {
                    // Read as who asks: the agent whose session this is, or
                    // the person, who reads every memory.
                    let request = Request::MemorySearch {
                        from: Some(
                            sender::resolve(&client, from)
                                .await?
                                .unwrap_or_else(|| HUMAN.into()),
                        ),
                        project: Some(project.map_or_else(here, Ok)?),
                        query: query.join(" "),
                        limit,
                        as_of,
                        include_superseded: history,
                        min_score: None,
                    };
                    match client.call(&request).await? {
                        Response::Memories { memories, .. } => list(&memories, &none),
                        Response::MemoryHistory { memories, replaced } => {
                            list(&memories, &replaced)
                        }
                        _ => {}
                    }
                }
                MemoryAction::Profile {
                    session,
                    as_of,
                    project,
                    from,
                } => {
                    use agentdocker_core::memory::{SESSION_PROFILE_CHARS, at_session_start};
                    let reader = sender::resolve(&client, from)
                        .await?
                        .unwrap_or_else(|| HUMAN.into());
                    let project = project.map_or_else(here, Ok)?;
                    let ask = |max_chars| Request::MemoryProfile {
                        from: Some(reader.clone()),
                        project: Some(project.clone()),
                        max_chars,
                        as_of,
                    };
                    let count = |n: usize| {
                        format!(
                            "{n} standing {}",
                            if n == 1 { "memory" } else { "memories" }
                        )
                    };
                    // What a session start asks for, and what it makes of
                    // the answer: the same request and the same admission.
                    let start = match client.call(&ask(Some(SESSION_PROFILE_CHARS))).await? {
                        Response::Memories { memories, left_out } => Some((memories, left_out)),
                        _ => None,
                    };
                    if session {
                        if let Some((memories, left_out)) = start {
                            let (full, named) = at_session_start(&memories, &left_out);
                            let full: Vec<_> = full.into_iter().cloned().collect();
                            list(&full, &none);
                            // What is not told in full goes to stderr:
                            // stdout stays a list of memories, one a line.
                            if !named.is_empty() {
                                eprintln!(
                                    "{}",
                                    left_out_said(
                                        &format!(
                                            "{} had no room and a new session is told of {} by first words only; `agentdocker memory search <words>` gives the text, and superseding a longer one with a shorter makes room:",
                                            count(named.len()),
                                            if named.len() == 1 { "it" } else { "them" },
                                        ),
                                        &named,
                                    )
                                );
                            }
                        }
                    } else if let Response::Memories { memories, left_out } =
                        client.call(&ask(None)).await?
                    {
                        list(&memories, &none);
                        if !left_out.is_empty() {
                            eprintln!(
                                "{}",
                                left_out_said(
                                    &format!(
                                        "{} had no room in this profile:",
                                        count(left_out.len()),
                                    ),
                                    &left_out,
                                )
                            );
                        }
                        // This list is wider than what a session is told:
                        // say so whenever a session's start leaves out a
                        // standing memory, in this list or not.
                        let untold = start
                            .map(|(memories, left_out)| {
                                at_session_start(&memories, &left_out).1.len()
                            })
                            .unwrap_or(0);
                        if untold > 0 {
                            eprintln!(
                                "a new session is told less than this profile: {} told there by first words only; `agentdocker memory profile --session` shows what a session is told",
                                if untold == 1 {
                                    "1 standing memory is".to_owned()
                                } else {
                                    format!("{} are", count(untold))
                                },
                            );
                        }
                    }
                }
                MemoryAction::Forget { memory, from } => {
                    let request = Request::MemoryForget {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        memory,
                    };
                    client.call(&request).await?;
                }
                MemoryAction::Retire {
                    memory,
                    reason,
                    from,
                } => {
                    let request = Request::MemoryRetire {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        memory,
                        reason,
                    };
                    if let Response::Memory {
                        memory: retirement, ..
                    } = client.call(&request).await?
                    {
                        // The retirement's id on stdout, as `add` prints
                        // the id of what it kept; how to undo it beside.
                        println!("{}", retirement.id);
                        eprintln!(
                            "retired {}; `agentdocker memory forget {}` brings it back",
                            retirement.supersedes.as_deref().unwrap_or("it"),
                            retirement.id
                        );
                    }
                }
            }
        }
        Command::Plan(args) => {
            let here = || -> Result<String> { Ok(std::env::current_dir()?.display().to_string()) };
            let read_body = |path: Option<PathBuf>| -> Result<Option<String>> {
                path.map(|path| {
                    if path.as_os_str() == "-" {
                        let mut text = String::new();
                        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
                        Ok(text)
                    } else {
                        std::fs::read_to_string(&path)
                            .with_context(|| format!("reading {}", path.display()))
                    }
                })
                .transpose()
            };
            let show = |plan: &agentdocker_core::Plan, tasks: &[agentdocker_core::Task]| {
                println!(
                    "{}  {}  revision {}  {}",
                    plan.id,
                    plan.status.as_str(),
                    plan.revision,
                    plan.title
                );
                for task in tasks {
                    println!("  {}  {}", task.handle(), task.title);
                }
                if !plan.body.is_empty() {
                    println!("\n{}", plan.body);
                }
            };
            match args.action {
                PlanAction::List { project, all } => {
                    let request = Request::Plans {
                        project: Some(project.map_or_else(here, Ok)?),
                        archived: all,
                    };
                    if let Response::Plans { plans } = client.call(&request).await? {
                        for plan in &plans {
                            println!(
                                "{}  {:<8}  {}  {}",
                                plan.id,
                                plan.status.as_str(),
                                format::ago(plan.updated_at),
                                plan.title
                            );
                        }
                    }
                }
                PlanAction::Show { plan } => {
                    if let Response::Plan { plan, tasks } =
                        client.call(&Request::PlanGet { plan }).await?
                    {
                        show(&plan, &tasks);
                    }
                }
                PlanAction::New {
                    title,
                    body,
                    project,
                    from,
                } => {
                    let request = Request::PlanSave {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        project: Some(project.map_or_else(here, Ok)?),
                        plan: None,
                        title: Some(title),
                        body: read_body(body)?,
                        status: None,
                        revision: None,
                    };
                    if let Response::Plan { plan, .. } = client.call(&request).await? {
                        println!("{}", plan.id);
                    }
                }
                PlanAction::Edit {
                    plan,
                    title,
                    body,
                    revision,
                    status,
                    from,
                } => {
                    let status = status
                        .map(|s| {
                            agentdocker_core::PlanStatus::parse(&s).with_context(|| {
                                format!("no status called {s}; draft, active, done or archived")
                            })
                        })
                        .transpose()?;
                    let body = read_body(body)?;
                    if body.is_some() {
                        // A daemon that does not know the word takes the
                        // edit and writes it whatever revision it names.
                        // Asked first, where nothing is changed by asking.
                        let holds = matches!(
                            client.call(&Request::Ping).await?,
                            Response::Pong { features, .. } if features
                                .iter()
                                .any(|f| f == agentdocker_core::protocol::FEATURE_PLAN_REVISION)
                        );
                        if !holds {
                            bail!("{}", agentdocker_core::protocol::PLAN_REVISION_UNKNOWN);
                        }
                    }
                    let request = Request::PlanSave {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        project: None,
                        plan: Some(plan),
                        title,
                        body,
                        status,
                        revision,
                    };
                    if let Response::Plan { plan, tasks } = client.call(&request).await? {
                        show(&plan.summary(), &tasks);
                    }
                }
            }
        }
        Command::File(args) => {
            use base64::Engine;
            let here = || -> Result<String> { Ok(std::env::current_dir()?.display().to_string()) };
            match args.action {
                FileAction::List { project, task } => {
                    let request = Request::Files {
                        project: match task {
                            Some(_) => None,
                            None => Some(project.map_or_else(here, Ok)?),
                        },
                        task,
                    };
                    if let Response::Files { files } = client.call(&request).await? {
                        for file in &files {
                            println!(
                                "{}  {:>9}  {}  {}",
                                file.id, file.size, file.media_type, file.name
                            );
                        }
                    }
                }
                FileAction::Put {
                    path,
                    name,
                    task,
                    project,
                    from,
                } => {
                    let bytes = std::fs::read(&path)
                        .with_context(|| format!("reading {}", path.display()))?;
                    anyhow::ensure!(
                        bytes.len() <= agentdocker_core::plan::FILE_BYTES,
                        "a project file is at most 4 MiB"
                    );
                    let name = match name {
                        Some(name) => name,
                        None => path
                            .file_name()
                            .context("the path names no file")?
                            .to_string_lossy()
                            .into_owned(),
                    };
                    let (text, base64) = match String::from_utf8(bytes) {
                        Ok(text) => (Some(text), None),
                        Err(error) => (
                            None,
                            Some(
                                base64::engine::general_purpose::STANDARD
                                    .encode(error.into_bytes()),
                            ),
                        ),
                    };
                    let request = Request::FilePut {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        project: Some(project.map_or_else(here, Ok)?),
                        name,
                        media_type: None,
                        text,
                        base64,
                        task,
                    };
                    if let Response::File { file } = client.call(&request).await? {
                        println!("{}  {}", file.id, file.name);
                    }
                }
                FileAction::Get { file, out } => {
                    if let Response::FileContent { text, base64, .. } =
                        client.call(&Request::FileGet { file }).await?
                    {
                        let bytes = match (text, base64) {
                            (Some(text), _) => text.into_bytes(),
                            (None, Some(encoded)) => base64::engine::general_purpose::STANDARD
                                .decode(encoded)
                                .context("the daemon's base64 does not decode")?,
                            (None, None) => Vec::new(),
                        };
                        match out {
                            Some(out) => std::fs::write(&out, bytes)
                                .with_context(|| format!("writing {}", out.display()))?,
                            None => std::io::Write::write_all(&mut std::io::stdout(), &bytes)?,
                        }
                    }
                }
                FileAction::Link {
                    file,
                    task,
                    unlink,
                    from,
                } => {
                    let request = Request::FileLink {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        file,
                        task,
                        unlink,
                    };
                    if let Response::File { file } = client.call(&request).await? {
                        println!("{}  {} card(s)", file.id, file.tasks.len());
                    }
                }
                FileAction::Rm { file, from } => {
                    let request = Request::FileDelete {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        file,
                    };
                    if let Response::Ok = client.call(&request).await? {
                        println!("deleted");
                    }
                }
            }
        }
        Command::Task(args) => {
            let column_of = |text: Option<String>| -> Result<Option<agentdocker_core::Column>> {
                text.map(|t| {
                    agentdocker_core::Column::parse(&t).with_context(|| {
                        format!(
                            "no column called {t}; backlog, ready, in-progress, review, done, blocked or cancelled"
                        )
                    })
                })
                .transpose()
            };
            let priority_of = |text: Option<String>| -> Result<Option<agentdocker_core::Priority>> {
                text.map(|t| {
                    agentdocker_core::Priority::parse(&t)
                        .with_context(|| format!("no priority called {t}; high, normal or low"))
                })
                .transpose()
            };
            let here = || -> Result<String> { Ok(std::env::current_dir()?.display().to_string()) };
            let card_line = |task: &agentdocker_core::Task| {
                let mut line = format!(
                    "{}  {:<12} {}{}",
                    task.handle(),
                    task.lane.as_deref().unwrap_or(task.column.as_str()),
                    task.title,
                    task.assignee
                        .as_ref()
                        .map(|a| format!("  ({})", a.short()))
                        .unwrap_or_default()
                );
                for link in &task.links {
                    line.push_str(&format!("\n    {link}"));
                }
                line
            };
            let detail = |response: Response| match response {
                Response::TaskDetail {
                    task,
                    board,
                    comments,
                    history,
                    blockers,
                    children,
                    lease,
                    plan,
                    files,
                    times,
                    usage,
                } => {
                    println!("{}", card_line(&task));
                    if let Some(usage) = &usage {
                        println!("  {}", format::card_usage(usage));
                    }
                    if let Some(plan) = &plan {
                        println!("  plan {}  {}", plan.id, plan.title);
                    }
                    for file in &files {
                        println!("  file {}  {} ({} bytes)", file.id, file.name, file.size);
                    }
                    println!(
                        "  board {} · lane {}",
                        board.slug,
                        board.lane_of(&task).name
                    );
                    if let Some(times) = &times {
                        // Each lane's time of it, in the order it came
                        // into them; the lane it is in says so.
                        let lanes: Vec<String> = times
                            .lanes
                            .iter()
                            .map(|l| {
                                let name = board
                                    .lane(&l.lane)
                                    .map_or(l.lane.as_str(), |lane| lane.name.as_str());
                                let stays = if l.stays > 1 {
                                    format!(" ×{}", l.stays)
                                } else {
                                    String::new()
                                };
                                let now = if l.current { " (now)" } else { "" };
                                format!("{name} {}{stays}{now}", format::span_secs(l.seconds))
                            })
                            .collect();
                        println!("  time  {}", lanes.join(" · "));
                        if times.incomplete {
                            println!(
                                "  (the card's history does not show all its time: what it does not show is in no lane)"
                            );
                        }
                        if let Some(secs) = times.pull_to_done() {
                            println!("  pull to done {}", format::span_secs(secs));
                        }
                    }
                    if !task.acceptance.is_empty() {
                        println!("  done when: {}", task.acceptance);
                    }
                    if !task.description.is_empty() {
                        println!("\n{}\n", task.description);
                    }
                    for blocker in &blockers {
                        println!("  waits on {}  {}", blocker.handle(), blocker.title);
                    }
                    for child in &children {
                        println!("  part      {}  {}", child.handle(), child.title);
                    }
                    for comment in &comments {
                        println!(
                            "  {} {}: {}",
                            comment.created_at.format("%Y-%m-%d %H:%M"),
                            comment.author,
                            comment.body
                        );
                    }
                    for entry in &history {
                        println!(
                            "  {} {} {}",
                            entry.at.format("%Y-%m-%d %H:%M"),
                            entry.by,
                            serde_json::to_string(&entry.action).unwrap_or_default()
                        );
                    }
                    if let Some(lease) = lease {
                        println!("  lease {} until {}", lease.id, lease.expires_at);
                    }
                }
                Response::NothingReady {
                    source,
                    total,
                    held,
                    blocked,
                    ..
                } => {
                    println!(
                        "nothing ready in {source}: {total} there, {held} held by others, {blocked} waiting on something"
                    );
                }
                _ => {}
            };
            match args.action {
                TaskAction::Create {
                    title,
                    acceptance,
                    column,
                    lane,
                    board,
                    project,
                    from,
                    links,
                    fields,
                } => {
                    let links = card_links(&client, links).await?;
                    let request = Request::TaskCreate {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        project: Some(project.map_or_else(here, Ok)?),
                        title,
                        acceptance,
                        column: column_of(column)?,
                        links,
                        board,
                        lane,
                        description: fields.description,
                        priority: priority_of(fields.priority)?,
                        size: fields
                            .size
                            .map(|s| {
                                agentdocker_core::Size::parse(&s)
                                    .with_context(|| format!("no size called {s}; s, m or l"))
                            })
                            .transpose()?,
                        due: fields
                            .due
                            .map(|d| {
                                chrono::NaiveDate::parse_from_str(&d, "%Y-%m-%d")
                                    .with_context(|| format!("{d} is not a day: YYYY-MM-DD"))
                            })
                            .transpose()?,
                        external_blocker: fields.blocker,
                        parent: fields.parent,
                        blocked_by: fields.blocked_by,
                        tags: fields.tags,
                        plan: fields.plan,
                    };
                    if let Response::Task { task } = client.call(&request).await? {
                        println!("{}", task.handle());
                        eprintln!("{}", card_line(&task));
                    }
                }
                TaskAction::CreateMany {
                    file,
                    project,
                    board,
                    lane,
                    from,
                } => {
                    let text = if file.as_os_str() == "-" {
                        let mut text = String::new();
                        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
                        text
                    } else {
                        std::fs::read_to_string(&file)
                            .with_context(|| format!("reading {}", file.display()))?
                    };
                    let cards: Vec<agentdocker_core::protocol::BatchCard> =
                        serde_json::from_str(&text).context("the file is a JSON array of cards")?;
                    let request = Request::TaskCreateMany {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        project: Some(project.map_or_else(here, Ok)?),
                        board,
                        lane,
                        tags: Vec::new(),
                        cards,
                    };
                    if let Response::TaskBatch { tasks, refs } = client.call(&request).await? {
                        for task in &tasks {
                            println!("{}", card_line(task));
                        }
                        for (reference, key) in refs {
                            eprintln!("{reference} = {key}");
                        }
                    }
                }
                TaskAction::Show { task, look } => {
                    let caps = out::Caps::stdout(look);
                    match client.call(&Request::TaskGet { task }).await? {
                        Response::TaskDetail {
                            task,
                            board,
                            comments,
                            history,
                            blockers,
                            children,
                            lease,
                            plan,
                            files,
                            times,
                            usage,
                        } if caps.human => {
                            // Who holds it and who wrote what, by name:
                            // read only for a person, so a script's
                            // output and its one request are as before.
                            let names = agent_names(&client).await;
                            out::print(&out::views::card(
                                &out::views::Card {
                                    task: &task,
                                    board: &board,
                                    comments: &comments,
                                    history: &history,
                                    blockers: &blockers,
                                    children: &children,
                                    lease: lease.as_ref(),
                                    plan: plan.as_ref(),
                                    files: &files,
                                    times: times.as_ref(),
                                    usage: usage.as_ref(),
                                },
                                &names,
                                // Each moment in the zone it fell in here:
                                // a summer one keeps summer's offset.
                                &chrono::Local,
                                caps,
                            ))?;
                        }
                        other => detail(other),
                    }
                }
                TaskAction::Pull {
                    task,
                    agent,
                    take_over_from,
                    project,
                    board,
                    unblock,
                } => {
                    let agent = sender::resolve(&client, agent)
                        .await?
                        .context("pull as an agent: give --as")?;
                    let project = match (&task, project) {
                        (None, None) => Some(here()?),
                        (_, project) => project,
                    };
                    detail(
                        client
                            .call(&Request::TaskPull {
                                agent,
                                task,
                                take_over_from,
                                project,
                                board,
                                unblock,
                            })
                            .await?,
                    );
                }
                TaskAction::Move {
                    task,
                    to,
                    comment,
                    after,
                    before,
                    agent,
                } => {
                    let request = Request::TaskMove {
                        agent: sender::resolve(&client, agent)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        task,
                        column: None,
                        to: Some(to),
                        after,
                        before,
                        comment,
                    };
                    if let Response::Task { task } = client.call(&request).await? {
                        println!("{}", card_line(&task));
                    }
                }
                TaskAction::Update {
                    task,
                    title,
                    acceptance,
                    assignee,
                    agent,
                    links,
                    no_links,
                    description,
                    priority,
                    size,
                    due,
                    blocker,
                    parent,
                    blocked_by,
                    no_blocked_by,
                    tags,
                    no_tags,
                    plan,
                } => {
                    let replace = |given: Vec<String>, clear: bool| {
                        if clear {
                            Some(Vec::new())
                        } else if given.is_empty() {
                            None
                        } else {
                            Some(given)
                        }
                    };
                    let links = card_links(&client, links).await?;
                    let request = Request::TaskUpdate {
                        agent: sender::resolve(&client, agent)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        task,
                        title,
                        acceptance,
                        assignee,
                        links: if no_links {
                            Some(Vec::new())
                        } else if links.is_empty() {
                            None
                        } else {
                            Some(links)
                        },
                        description,
                        priority: priority_of(priority)?,
                        size,
                        due,
                        external_blocker: blocker,
                        parent,
                        blocked_by: replace(blocked_by, no_blocked_by),
                        tags: replace(tags, no_tags),
                        plan,
                        expected_updated_at: None,
                    };
                    if let Response::Task { task } = client.call(&request).await? {
                        println!("{}", card_line(&task));
                    }
                }
                TaskAction::Search {
                    query,
                    project,
                    archived,
                    limit,
                } => {
                    let request = Request::TaskSearch {
                        query,
                        project,
                        archived,
                        limit,
                    };
                    if let Response::Tasks { tasks, .. } = client.call(&request).await? {
                        for task in &tasks {
                            println!("{}", card_line(task));
                        }
                    }
                }
                TaskAction::Start {
                    task,
                    runtime,
                    allow_agentdocker_tools,
                    args,
                } => {
                    let request = Request::TaskStart {
                        from: HUMAN.into(),
                        task,
                        runtime,
                        args,
                        workdir: Some(std::env::current_dir()?),
                        allow_agentdocker_tools,
                    };
                    if let Response::Agent { agent } = client.call(&request).await? {
                        println!("{}  {}", agent.id, agent.spec.name);
                        if agent.spec.runtime == "antigravity" {
                            for line in agy::card_session_notes(&agent) {
                                println!("{line}");
                            }
                        }
                    }
                }
                TaskAction::Rules { project, board } => {
                    let request = Request::Rules {
                        project: Some(project.map_or_else(here, Ok)?),
                        board,
                    };
                    if let Response::Rules { rules } = client.call(&request).await? {
                        for rule in &rules {
                            println!(
                                "{}  {}{}  {}  {}",
                                rule.id,
                                rule.board,
                                if rule.enabled { "" } else { " (off)" },
                                rule.name,
                                format::rule_line(rule)
                            );
                        }
                    }
                }
                TaskAction::RuleAdd {
                    name,
                    enter,
                    idle,
                    days,
                    comment,
                    move_to,
                    archive,
                    start,
                    max,
                    board,
                    project,
                } => {
                    let trigger = match (enter, idle, days) {
                        (Some(lane), None, _) => agentdocker_core::Trigger::Enter { lane },
                        (None, Some(lane), Some(days)) => {
                            agentdocker_core::Trigger::Idle { lane, days }
                        }
                        _ => anyhow::bail!("say when: --enter LANE, or --idle LANE --days N"),
                    };
                    let action = match (comment, move_to, archive, start) {
                        (Some(text), None, false, None) => {
                            agentdocker_core::RuleAction::Comment { text }
                        }
                        (None, Some(lane), false, None) => {
                            agentdocker_core::RuleAction::Move { lane }
                        }
                        (None, None, true, None) => agentdocker_core::RuleAction::Archive,
                        (None, None, false, Some(runtime)) => agentdocker_core::RuleAction::Start {
                            runtime,
                            args: Vec::new(),
                            max,
                        },
                        _ => anyhow::bail!(
                            "say what: --comment TEXT, --move LANE, --archive or --start RUNTIME"
                        ),
                    };
                    let request = Request::RuleCreate {
                        from: HUMAN.into(),
                        project: Some(project.map_or_else(here, Ok)?),
                        board,
                        name,
                        trigger,
                        action,
                    };
                    if let Response::Rule { rule } = client.call(&request).await? {
                        println!("{}", rule.id);
                    }
                }
                TaskAction::RuleOff { rule } => {
                    let request = Request::RuleUpdate {
                        from: HUMAN.into(),
                        rule,
                        name: None,
                        trigger: None,
                        action: None,
                        enabled: Some(false),
                    };
                    if let Response::Rule { rule } = client.call(&request).await? {
                        println!("{} off", rule.id);
                    }
                }
                TaskAction::RuleOn { rule } => {
                    let request = Request::RuleUpdate {
                        from: HUMAN.into(),
                        rule,
                        name: None,
                        trigger: None,
                        action: None,
                        enabled: Some(true),
                    };
                    if let Response::Rule { rule } = client.call(&request).await? {
                        println!("{} on", rule.id);
                    }
                }
                TaskAction::RuleRm { rule } => {
                    let request = Request::RuleDelete {
                        from: HUMAN.into(),
                        rule,
                    };
                    if let Response::Ok = client.call(&request).await? {
                        println!("deleted");
                    }
                }
                TaskAction::Tags { project } => {
                    let request = Request::Tags {
                        project: Some(project.map_or_else(here, Ok)?),
                    };
                    if let Response::Tags { tags } = client.call(&request).await? {
                        for tag in &tags {
                            println!("{}  {}", tag.name, tag.color.as_str());
                        }
                    }
                }
                TaskAction::Tag {
                    name,
                    color,
                    rename,
                    project,
                    from,
                } => {
                    let color = color
                        .map(|c| {
                            agentdocker_core::TagColor::parse(&c).with_context(|| {
                                format!("no colour called {c}; gray, red, orange, yellow, green, teal, blue or purple")
                            })
                        })
                        .transpose()?;
                    let request = Request::TagSave {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        project: Some(project.map_or_else(here, Ok)?),
                        name,
                        color,
                        rename,
                    };
                    if let Response::Tag { tag } = client.call(&request).await? {
                        println!("{}  {}", tag.name, tag.color.as_str());
                    }
                }
                TaskAction::TagRm { name, project } => {
                    let request = Request::TagDelete {
                        from: HUMAN.into(),
                        project: Some(project.map_or_else(here, Ok)?),
                        name,
                    };
                    if let Response::Ok = client.call(&request).await? {
                        println!("deleted");
                    }
                }
                TaskAction::Comment {
                    task,
                    body,
                    reply_to,
                    from,
                } => {
                    let request = Request::TaskComment {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        task,
                        body,
                        reply_to,
                    };
                    if let Response::Comment { comment } = client.call(&request).await? {
                        println!("{}", comment.id);
                    }
                }
                TaskAction::CommentEdit {
                    comment,
                    body,
                    from,
                } => {
                    let request = Request::TaskCommentEdit {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        comment,
                        body,
                    };
                    if let Response::Comment { comment } = client.call(&request).await? {
                        println!("{}", comment.id);
                    }
                }
                TaskAction::CommentDelete { comment, from } => {
                    let request = Request::TaskCommentDelete {
                        from: sender::resolve(&client, from)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        comment,
                    };
                    if let Response::Ok = client.call(&request).await? {
                        println!("deleted");
                    }
                }
                TaskAction::Archive { task, agent } => {
                    let request = Request::TaskArchive {
                        agent: sender::resolve(&client, agent)
                            .await?
                            .unwrap_or_else(|| HUMAN.into()),
                        task,
                    };
                    if let Response::Ok = client.call(&request).await? {
                        println!("archived");
                    }
                }
                TaskAction::Unarchive { task } => {
                    let request = Request::TaskUnarchive {
                        agent: HUMAN.into(),
                        task,
                    };
                    if let Response::Task { task } = client.call(&request).await? {
                        println!("{}", card_line(&task));
                    }
                }
                TaskAction::ArchiveLane {
                    lane,
                    project,
                    board,
                } => {
                    let request = Request::TaskArchiveLane {
                        from: HUMAN.into(),
                        project: Some(project.map_or_else(here, Ok)?),
                        board,
                        lane,
                    };
                    if let Response::Archived { count } = client.call(&request).await? {
                        println!("archived {count}");
                    }
                }
                TaskAction::Boards { project } => {
                    let request = Request::Boards {
                        project: Some(project.map_or_else(here, Ok)?),
                    };
                    if let Response::Boards { boards } = client.call(&request).await? {
                        for board in boards {
                            let lanes: Vec<String> = board
                                .lanes
                                .iter()
                                .map(|l| {
                                    let mut words = l.name.clone();
                                    if l.slug == board.pull_source {
                                        words.push_str(" (pull)");
                                    }
                                    words
                                })
                                .collect();
                            println!("{}  {}  {}", board.slug, board.name, lanes.join(" → "));
                        }
                    }
                }
                TaskAction::BoardCreate {
                    name,
                    template,
                    project,
                } => {
                    let request = Request::BoardCreate {
                        from: HUMAN.into(),
                        project: Some(project.map_or_else(here, Ok)?),
                        name,
                        template,
                    };
                    if let Response::Board { board } = client.call(&request).await? {
                        println!("{}", board.slug);
                    }
                }
                TaskAction::BoardUpdate {
                    board,
                    name,
                    lanes,
                    pull_source,
                    pull_target,
                    project,
                } => {
                    let lanes = match lanes {
                        None => None,
                        Some(file) => {
                            let text = if file.as_os_str() == "-" {
                                let mut text = String::new();
                                std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
                                text
                            } else {
                                std::fs::read_to_string(&file)
                                    .with_context(|| format!("reading {}", file.display()))?
                            };
                            Some(
                                serde_json::from_str::<Vec<agentdocker_core::Lane>>(&text)
                                    .context("the file is a JSON array of lanes")?,
                            )
                        }
                    };
                    let request = Request::BoardUpdate {
                        from: HUMAN.into(),
                        project: Some(project.map_or_else(here, Ok)?),
                        board,
                        name,
                        lanes,
                        pull_source,
                        pull_target,
                    };
                    if let Response::Board { board } = client.call(&request).await? {
                        println!("{}", board.slug);
                    }
                }
                TaskAction::List {
                    project,
                    column,
                    board,
                    lane,
                    assignee,
                    agent,
                    open,
                    query,
                    tag,
                    archived,
                    limit,
                    offset,
                    look,
                } => {
                    let caps = out::Caps::stdout(look);
                    let agent = sender::resolve(&client, agent).await?;
                    let request = Request::Tasks {
                        project: Some(project.map_or_else(here, Ok)?),
                        column: column_of(column)?,
                        archived,
                        offset,
                        limit,
                        board,
                        lane,
                        assignee,
                        agent,
                        open,
                        query,
                        tag,
                    };
                    if let Response::Tasks { tasks, more, times } = client.call(&request).await? {
                        if tasks.is_empty() {
                            println!("no cards");
                        } else {
                            let names = agent_names(&client).await;
                            let now = chrono::Utc::now();
                            let rows: Vec<Vec<String>> = tasks
                                .iter()
                                .map(|t| {
                                    vec![
                                        t.handle(),
                                        t.lane
                                            .clone()
                                            .unwrap_or_else(|| t.column.as_str().to_owned()),
                                        times
                                            .iter()
                                            .find(|c| c.task == t.id)
                                            .and_then(|c| c.in_lane(now))
                                            .map(format::span_secs)
                                            .unwrap_or_default(),
                                        t.title.clone(),
                                        t.assignee
                                            .as_ref()
                                            .map(|a| {
                                                names
                                                    .get(a.as_str())
                                                    .cloned()
                                                    .unwrap_or_else(|| a.short().to_owned())
                                            })
                                            .unwrap_or_else(|| "-".to_owned()),
                                        if t.archived_at.is_some() {
                                            "archived".to_owned()
                                        } else {
                                            String::new()
                                        },
                                    ]
                                })
                                .collect();
                            if caps.human {
                                // The same cells, each card's lane in
                                // its tone, fitted to the terminal.
                                let cards: Vec<out::views::CardRow<'_>> = tasks
                                    .iter()
                                    .zip(&rows)
                                    .map(|(task, row)| out::views::CardRow {
                                        task,
                                        in_lane: row[2].clone(),
                                        holder: row[4].clone(),
                                    })
                                    .collect();
                                let mut said = out::views::cards(&cards, caps);
                                if more {
                                    said.push_str(&out::paint(
                                        &format!(
                                            "and more: the board goes on; --offset {} shows the next page",
                                            offset + tasks.len()
                                        ),
                                        out::FAINT,
                                        caps,
                                    ));
                                    said.push('\n');
                                }
                                out::print(&said)?;
                            } else {
                                format::table(
                                    &["CARD", "LANE", "IN LANE", "TITLE", "HOLDER", ""],
                                    &rows,
                                );
                                if more {
                                    println!(
                                        "and more: the board goes on; --offset {} shows the next page",
                                        offset + tasks.len()
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        Command::Channel(args) => match args.action {
            ChannelAction::Open {
                agent,
                task,
                members,
                name,
                project,
            } => {
                let request = Request::ChannelOpen {
                    agent,
                    task,
                    members,
                    name,
                    project: project.as_deref().map(project_selector),
                };
                if let Response::Channel { channel } = client.call(&request).await? {
                    // The id alone on stdout, as every creating command;
                    // the name is for the person, on stderr.
                    println!("{}", channel.id);
                    if let Some(name) = &channel.name {
                        eprintln!("#{name}");
                    }
                }
            }
            ChannelAction::Invite {
                agent,
                channel,
                member,
            } => {
                match client
                    .call(&Request::ChannelInvite {
                        agent,
                        channel,
                        member,
                    })
                    .await?
                {
                    Response::Channel { channel } => println!("{}", channel.id),
                    Response::Error { message, .. } => anyhow::bail!("{message}"),
                    other => anyhow::bail!("unexpected invitation reply: {other:?}"),
                }
            }
            ChannelAction::Close {
                agent,
                channel,
                resolution,
            } => {
                let request = Request::ChannelClose {
                    agent,
                    channel,
                    resolution,
                };
                if let Response::Channel { channel } = client.call(&request).await? {
                    eprintln!("closed {}", channel.id);
                }
            }
            ChannelAction::Prune { project, before } => {
                let request = Request::ChannelPrune {
                    project: project.as_deref().map(project_selector).unwrap_or_default(),
                    before_secs: before,
                };
                if let Response::Pruned { removed } = client.call(&request).await? {
                    eprintln!("forgot {removed} closed channel(s)");
                }
            }
        },
        Command::ReviewRequest {
            agent,
            channel,
            note,
        } => {
            let request = Request::ReviewRequest {
                agent,
                channel,
                note,
            };
            if let Response::Channel { channel } = client.call(&request).await? {
                eprintln!("asked {} member(s) to review", channel.members.len() - 1);
            }
        }
        Command::Review {
            agent,
            channel,
            of,
            approve,
            changes,
            comment: _,
            note,
        } => {
            let verdict = if approve {
                "approve"
            } else if changes {
                "changes"
            } else {
                "comment"
            };
            let request = Request::Review {
                agent: agent.clone(),
                channel,
                of,
                verdict: verdict.to_owned(),
                note,
            };
            if let Response::Channel { channel } = client.call(&request).await? {
                print_reviews(&client, &channel).await?;
            }
        }
        Command::Verdict(args) => gate::verdict(&client, args).await?,
        Command::Verdicts(args) => gate::verdicts(&client, args).await?,
        Command::Authorship(args) => gate::authorship(&client, args).await?,
        Command::Gate(args) => {
            if !gate::gate(&client, args).await? {
                std::process::exit(1);
            }
        }
        Command::GateRun { command } => gate_runs::record(&client, command).await?,
        Command::GateRuns(args) => gate_runs::list(&client, args).await?,
        Command::Runtimes { json } => {
            if let Response::Runtimes { mut runtimes } = client.call(&Request::Runtimes).await? {
                // An older daemon may predate `unfinished_setup`. When talking
                // to the local home's daemon (no explicit `--socket` override),
                // enrich locally if the daemon returned no unfinished attempts.
                if socket.is_none() && runtimes.iter().all(|r| r.unfinished_setup.is_none()) {
                    let setup_dir =
                        agentdocker_host::dirs::home().join(agentdocker_core::paths::SETUP_DIR);
                    agentdocker_host::runtimes::setup_receipts::attach_unfinished_setup(
                        &mut runtimes,
                        &setup_dir,
                    );
                }
                // The daemon can inspect a file, but only this client can
                // identify the invoking shell. Keep the wire type unchanged.
                let shell = setup::guided::shell_status().inventory();
                if json {
                    let mut rows = serde_json::to_value(&runtimes)?;
                    for (row, runtime) in rows.as_array_mut().into_iter().flatten().zip(&runtimes) {
                        if agentdocker_core::runtime::spec(&runtime.name)
                            .is_some_and(|spec| spec.launch_binding.is_some())
                        {
                            row["shell_status"] = json!(shell);
                        }
                    }
                    println!("{}", serde_json::to_string_pretty(&rows)?);
                } else {
                    print_runtimes(&runtimes, &shell.message);
                }
            }
        }
        Command::Attach { agent } => attach::run(&client, &agent).await?,
        Command::Ui => {
            let app = desktop_app().context(
                "the desktop app is not installed beside agentdocker or on PATH; build it with `cargo install --path crates/ui --locked`",
            )?;
            let mut child = std::process::Command::new(&app);
            // The app reads AGENTDOCKER_SOCKET; pass on whatever this
            // invocation was pointed at so both talk to one daemon.
            if let Some(socket) = &socket {
                child.env("AGENTDOCKER_SOCKET", socket);
            }
            child
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .with_context(|| format!("cannot start {}", app.display()))?;
        }
        Command::Desktop(args) => desktop::run(args, socket, &mut installation_pin).await?,
        Command::Setup {
            runtimes,
            dry_run,
            preview,
            apply,
            undo,
            health,
            list,
            show,
            json,
            shell,
            git_hook,
            remove,
            leftovers,
            agent,
        } => {
            if remove
                || leftovers
                || preview
                || !dry_run
                || shell
                || git_hook
                || apply.is_some()
                || undo.is_some()
                || health
                || list
                || show.is_some()
            {
                use setup::guided::Action;
                let action = if let Some(id) = apply.as_deref() {
                    Action::Apply(id)
                } else if let Some(id) = undo.as_deref() {
                    Action::Undo(id)
                } else if let Some(id) = show.as_deref() {
                    Action::Show(id)
                } else if health {
                    Action::Health
                } else if leftovers {
                    Action::Leftovers
                } else if list {
                    Action::List
                } else if remove && preview {
                    Action::RemovePreview
                } else if remove {
                    Action::Remove
                } else if preview || shell || git_hook {
                    Action::Preview
                } else {
                    Action::Install
                };
                setup::guided::run(
                    socket,
                    &runtimes,
                    action,
                    json,
                    shell,
                    agent.as_deref(),
                    git_hook,
                )
                .await?;
            } else {
                setup::run(&client, &runtimes, agent.as_deref()).await?;
            }
        }
        Command::Run(args) => {
            let workdir = match args.workdir {
                Some(dir) => dir,
                None => std::env::current_dir()?,
            };
            let restart =
                agentdocker_core::RestartPolicy::parse(&args.restart).with_context(|| {
                    format!(
                        "`--restart {}` is not a policy; use no, always, on-failure, or \
                         on-failure:<n>",
                        args.restart
                    )
                })?;
            let mut spec = AgentSpec {
                name: args.name.unwrap_or_default(),
                runtime: args.runtime,
                provider: args.provider,
                model: args.model,
                command: args.command,
                workdir: Some(workdir.canonicalize().unwrap_or(workdir)),
                env: parse_pairs(&args.env)?,
                labels: parse_pairs(&args.labels)?,
                isolate: args.isolate,
                tty: args.tty,
                restore: args.restore,
                in_pane: args.in_pane,
                restart,
                depends_on: Vec::new(),
                allow_agentdocker_tools: false,
                full_access: false,
            };
            if args.claude_channel {
                agentdocker_host::provider_input::enable_claude_channel(
                    &mut spec,
                    &agentdocker_host::procinfo::executable_path()?,
                )?;
            }
            if args.codex_input {
                agentdocker_host::provider_input::enable_codex_input(
                    &mut spec,
                    &agentdocker_host::procinfo::executable_path()?,
                )?;
            }
            // Roles are given after the launch, as the person: a launch
            // never carries one in.
            let roles = spec.labels.remove(agentdocker_core::agent::ROLE_LABEL);
            let request = match args.image_build {
                Some(build) => Request::RunContainer {
                    spec,
                    build,
                    options: agentdocker_core::container::ContainerRunOptions {
                        engine_relay: args.engine_relay,
                        mount_checkout: args.mount_checkout,
                        podman_machine: args.podman_machine,
                        network: match args.network.as_deref().unwrap_or("none") {
                            "bridge" => agentdocker_core::container::ContainerNetwork::Bridge,
                            _ => agentdocker_core::container::ContainerNetwork::None,
                        },
                    },
                },
                None => Request::Run { spec },
            };
            if let Response::Agent { agent } = client.call(&request).await? {
                println!("{}", agent.id);
                if let Some(roles) = roles {
                    teams::give_roles(&client, agent.id.as_str(), &roles).await;
                }
            }
        }
        Command::Register(args) => {
            let workdir = match args.workdir {
                Some(dir) => dir,
                None => std::env::current_dir()?,
            };
            let spec = AgentSpec {
                name: args.name,
                runtime: args.runtime,
                provider: args.provider,
                model: args.model,
                command: Vec::new(),
                workdir: Some(workdir.canonicalize().unwrap_or(workdir)),
                env: BTreeMap::new(),
                labels: parse_pairs(&args.labels)?,
                isolate: false,
                tty: false,
                restore: false,
                in_pane: false,
                restart: Default::default(),
                depends_on: Vec::new(),
                allow_agentdocker_tools: false,
                full_access: false,
            };
            let request = Request::Register {
                spec,
                pid: args.pid,
                // Read here rather than by the daemon: this process is
                // *inside* whatever session it is reporting, which is
                // first-hand — and on macOS the only way to know, since
                // a process's environment is not readable from outside.
                session: agentdocker_host::multiplexer::own(),
            };
            if let Response::Agent { agent } = client.call(&request).await? {
                println!("{}", agent.id);
            }
        }
        Command::Deregister { agent } => {
            client.call(&Request::Deregister { agent }).await?;
        }
        Command::Stop { agent, force } => {
            if let Response::Agent { agent } = client.call(&Request::Stop { agent, force }).await? {
                println!("{}", agent.id);
            }
        }
        Command::Restart { agent } => {
            if let Response::Agent { agent } =
                client.call(&Request::RestartContainer { agent }).await?
            {
                println!("{}", agent.id);
            }
        }
        Command::Rm { agent } => {
            client.call(&Request::Remove { agent }).await?;
        }
        Command::Reconnect(args) => {
            let ReconnectArgs {
                agent,
                detach,
                claude,
                codex,
                agy,
            } = *args;
            reconnect::run(
                &client,
                &agent,
                reconnect::Options {
                    detach,
                    claude,
                    codex,
                    agy,
                },
            )
            .await?;
        }
        Command::Role(RoleArgs {
            agent,
            roles,
            add,
            remove,
            clear,
        }) => {
            if roles.is_empty() && add.is_empty() && remove.is_empty() && !clear {
                if guided::is_person_interactive(false) {
                    guided::pick_role(client, agent).await?;
                    return Ok(());
                }
                if agent.is_none() {
                    bail!(
                        "name the agent (--as) and roles it holds, or use --add, --remove or --clear"
                    );
                }
                bail!("name the roles it holds, or use --add, --remove or --clear");
            }
            let Some(agent) = agent else {
                bail!("--as <agent> is required when assigning roles directly");
            };
            // Naming its roles, or clearing them, takes away the rest.
            let (add, remove) = if add.is_empty() && remove.is_empty() {
                let held = match client
                    .call(&Request::Inspect {
                        agent: agent.clone(),
                    })
                    .await?
                {
                    Response::Agent { agent } => agent
                        .roles()
                        .into_iter()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                    other => bail!("unexpected reply to inspect: {other:?}"),
                };
                let remove = held.into_iter().filter(|r| !roles.contains(r)).collect();
                (roles, remove)
            } else {
                (add, remove)
            };
            // The person's to do: a command run from an agent's own shell
            // speaks as that agent, and is refused.
            let request = Request::RoleAssign {
                from: sender::resolve(&client, None)
                    .await?
                    .unwrap_or_else(|| HUMAN.into()),
                agent,
                add,
                remove,
                replace: Vec::new(),
            };
            if let Response::Agent { agent } = client.call(&request).await? {
                match agent.roles().as_slice() {
                    [] => println!("{} holds no role", agent.spec.name),
                    roles => println!("{} holds {}", agent.spec.name, roles.join(", ")),
                }
            }
        }
        Command::Roles { action, project } => {
            let project = Some(match project {
                Some(project) => project,
                None => std::env::current_dir()?.display().to_string(),
            });
            let color = |c: Option<String>| {
                c.map(|c| {
                    agentdocker_core::RoleColor::parse(&c).with_context(|| {
                        format!("no colour called {c}; red, blue, green, yellow, purple, orange, pink or cyan")
                    })
                })
                .transpose()
            };
            // Changing the palette is the person's: a command run from an
            // agent's own shell speaks as that agent, and is refused.
            let from = sender::resolve(&client, None)
                .await?
                .unwrap_or_else(|| HUMAN.into());
            let line = |role: &agentdocker_core::RoleDef| {
                let mut line = format!(
                    "{:<14}{:<16}{:<8}",
                    role.role,
                    role.name,
                    role.color.as_str()
                );
                line.push_str(&role.description);
                if let Some(tools) = &role.tools {
                    if !role.description.is_empty() {
                        line.push_str("  ");
                    }
                    line.push_str(&format!("tools: {}", tools.join(", ")));
                }
                line.trim_end().to_owned()
            };
            match action {
                None => {
                    if let Response::RoleCatalog { roles } =
                        client.call(&Request::RoleCatalog { project }).await?
                    {
                        for role in &roles {
                            println!("{}", line(role));
                        }
                    }
                }
                Some(RolesAction::Add {
                    name,
                    color: wanted,
                    description,
                    tools,
                }) => {
                    let request = Request::RoleSave {
                        from: from.clone(),
                        project,
                        role: None,
                        name,
                        color: color(wanted)?,
                        description,
                        tools: role_tools(tools, false)?,
                    };
                    if let Response::RoleDef { role } = client.call(&request).await? {
                        println!("{}", line(&role));
                    }
                }
                Some(RolesAction::Set {
                    role,
                    name,
                    color: wanted,
                    description,
                    tools,
                    all_tools,
                }) => {
                    let tools = role_tools(tools, all_tools)?;
                    // Its name stays unless a new one is given.
                    let name = match name {
                        Some(name) => name,
                        None => match client
                            .call(&Request::RoleCatalog {
                                project: project.clone(),
                            })
                            .await?
                        {
                            Response::RoleCatalog { roles } => roles
                                .into_iter()
                                .find(|r| r.role == role)
                                .map(|r| r.name)
                                .with_context(|| format!("no role is called {role}"))?,
                            other => bail!("unexpected reply to roles: {other:?}"),
                        },
                    };
                    let request = Request::RoleSave {
                        from: from.clone(),
                        project,
                        role: Some(role),
                        name,
                        color: color(wanted)?,
                        description,
                        tools,
                    };
                    if let Response::RoleDef { role } = client.call(&request).await? {
                        println!("{}", line(&role));
                    }
                }
                Some(RolesAction::Rm { role }) => {
                    let request = Request::RoleDelete {
                        from: from.clone(),
                        project,
                        role: role.clone(),
                    };
                    if let Response::Ok = client.call(&request).await? {
                        println!("{role} taken out");
                    }
                }
            }
        }
        Command::Standby { agent, bound, from } => {
            let (agent, bound) = match (agent, bound) {
                (Some(agent), Some(bound)) => (agent, bound),
                (agent, _) => {
                    guided::pick_standby(client, agent, from).await?;
                    return Ok(());
                }
            };
            let asker = sender::resolve(&client, from)
                .await?
                .unwrap_or_else(|| HUMAN.into());
            let request = Request::StandbySet {
                agent: asker,
                target: agent,
                bound_secs: bound,
            };
            if let Response::Agent { agent } = client.call(&request).await? {
                match agent
                    .standby
                    .as_ref()
                    .filter(|standby| standby.bound_secs > 0)
                {
                    Some(standby) => println!(
                        "{} stands by for messages for up to {} at the end of each turn; its terminal's title and `agentdocker ps` say how long is left",
                        agent.spec.name,
                        format::span_secs(standby.bound_secs)
                    ),
                    None => println!("{} no longer stands by", agent.spec.name),
                }
            }
        }
        Command::Agy(args) => agy::run(client, args).await?,
        Command::Rename { agent, name } => {
            if let Response::Agent { agent } = client.call(&Request::Rename { agent, name }).await?
            {
                println!("{} is now {}", agent.id.short(), agent.spec.name);
            }
        }
        Command::Inspect { agent: reference } => {
            // The record, then whether it comes back, joined by the run
            // each was read against: on a mismatch both are read once
            // more, and a second mismatch leaves the key out (unknown).
            let mut shown = None;
            for _ in 0..2 {
                let Response::Agent { agent } = client
                    .call(&Request::Inspect {
                        agent: reference.clone(),
                    })
                    .await?
                else {
                    break;
                };
                let outlooks = match client
                    .call(&Request::Restarts {
                        agent: Some(agent.id.to_string()),
                    })
                    .await
                {
                    Ok(Response::Restarts { outlooks }) => Some(outlooks),
                    _ => None,
                };
                let known = agentdocker_core::restart::Outlook::known_for(
                    outlooks.as_ref().and_then(|o| o.get(&agent.id)),
                    &agent,
                );
                let read_again =
                    outlooks.is_some() && known == agentdocker_core::restart::Known::Unknown;
                shown = Some((agent, known));
                if !read_again {
                    break;
                }
            }
            if let Some((agent, known)) = shown {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&inspect_json(&agent, known)?)?
                );
            }
        }
        Command::Logs {
            agent,
            follow,
            tail,
            compress,
        } => {
            let request = Request::Logs {
                agent,
                follow,
                tail,
            };
            // Collected before it is shown, when a view is wanted: a
            // compressor needs the whole text, which is also why
            // --compress and --follow cannot both be asked for.
            let mut collected = String::new();
            client
                .stream(&request, |response| {
                    if let Response::Log { line } = response {
                        if compress {
                            collected.push_str(&line);
                            collected.push('\n');
                        } else {
                            println!("{line}");
                        }
                    }
                    Ok(true)
                })
                .await?;
            if compress {
                show(&rtk::view(&collected));
            }
        }
        Command::Validation {
            id,
            agent,
            compress,
        } => {
            let response = client.call(&Request::Validations { agent }).await?;
            let Response::Validations { validations } = response else {
                bail!("unexpected response");
            };
            let found = validations
                .iter()
                .find(|v| v.id == id || v.id.starts_with(&id))
                .with_context(|| format!("no validation matching {id}"))?;
            let log = std::fs::read_to_string(&found.log)
                .with_context(|| format!("cannot read {}", found.log.display()))?;
            if compress {
                show(&rtk::view(&log));
            } else {
                print!("{log}");
            }
        }
        Command::Heartbeat { agent } => {
            client.call(&Request::Heartbeat { agent }).await?;
        }
        Command::ReportActivity { agent, activity } => {
            client
                .call(&Request::ReportActivity {
                    agent,
                    observation: agentdocker_core::ActivityObservation {
                        activity: if activity == "working" {
                            agentdocker_core::ReportedActivity::Working
                        } else {
                            agentdocker_core::ReportedActivity::Idle
                        },
                        observed_at: chrono::Utc::now(),
                        reason: None,
                        detail: None,
                        source: None,
                        evidence: None,
                        tool: None,
                        turn_end: None,
                    },
                })
                .await?;
        }
        Command::ReportAdapter {
            agent,
            process_started_at,
            adapter,
        } => {
            client
                .call(&Request::ReportAdapter {
                    agent,
                    adapter: if adapter == "mcp" {
                        agentdocker_core::AdapterKind::Mcp
                    } else {
                        agentdocker_core::AdapterKind::Hooks
                    },
                    contact: agentdocker_core::AdapterContact {
                        process_started_at,
                        observed_at: chrono::Utc::now(),
                    },
                })
                .await?;
        }
        Command::ReportInput {
            agent,
            process_started_at,
            json,
        } => {
            input_status::report(
                &client,
                &agent,
                Some(process_started_at),
                serde_json::from_str(&json).context("invalid input report JSON")?,
            )
            .await?;
        }
        Command::Send(args) => {
            let payload: Value = match (args.json, args.text) {
                (Some(raw), _) => serde_json::from_str(&raw).context("--json is not valid JSON")?,
                (None, Some(text)) => json!({ "text": text }),
                (None, None) => bail!("give message text or --json"),
            };
            let request = Request::Send {
                from: sender::resolve(&client, args.from)
                    .await?
                    .unwrap_or_else(|| HUMAN.into()),
                to: destination(&args.to),
                kind: args.kind,
                payload,
                reply_to: args.reply_to.map(MessageId::from),
                links: card_links(&client, args.links).await?,
                idempotency_key: args.idempotency_key,
            };
            match client.call(&request).await? {
                Response::Sent {
                    message,
                    subscribers: _,
                    recipient_readiness,
                } => {
                    println!("{message}");
                    eprintln!(
                        "accepted by AgentDocker; provider receipt unconfirmed (`agentdocker delivery {message}` shows where it stands)"
                    );
                    if let Some(readiness) = recipient_readiness {
                        if out::Caps::stdout(out::Look::default()).human
                            && let Some(name) = &readiness.recipient_name
                        {
                            eprintln!("Recipient: {}", out::text::shown(name));
                        }
                        format::send_readiness(&readiness);
                    } else {
                        eprintln!("recipient input readiness unavailable from this daemon");
                    }
                }
                Response::Held { message, question } => {
                    println!("{message}");
                    eprintln!(
                        "held for the person by this project's inbound trust; nobody has it until they release it from question {question} (`agentdocker answer {question} Release`, or Drop)"
                    );
                }
                _ => {}
            }
        }
        Command::Me => {
            let workdir = std::env::current_dir().ok();
            // Just the id, so `export AGENTDOCKER_AGENT_ID=$(agentdocker me)`
            // is the whole of joining as yourself.
            if let Response::Agent { agent } = client.call(&Request::Me { workdir }).await? {
                println!("{}", agent.id);
            }
        }
        Command::Ask {
            to,
            from,
            timeout,
            no_wait,
            kind,
            options,
            multi,
            no_other,
            stale_after,
            stale_action,
            question,
        } => {
            let from = sender::resolve(&client, from)
                .await?
                .unwrap_or_else(|| HUMAN.into());
            let form = format::question_form(
                &kind,
                &options,
                multi,
                !no_other,
                stale_after,
                stale_action.as_deref(),
            )?;
            let request = if no_wait {
                Request::PostQuestion {
                    from,
                    to,
                    question,
                    presentation: None,
                    timeout_secs: timeout,
                    form,
                }
            } else {
                Request::Ask {
                    from,
                    to,
                    question,
                    timeout_secs: timeout,
                    form,
                }
            };
            match client.call(&request).await? {
                Response::Answer {
                    from,
                    text,
                    default,
                    ..
                } => {
                    if default {
                        println!(
                            "{}: {text} (the default: nobody answered in time)",
                            format::short(&from)
                        );
                    } else {
                        println!("{}: {text}", format::short(&from));
                    }
                }
                Response::Sent { message, .. } => println!("{message}"),
                Response::Held { message, question } => {
                    println!("{message}");
                    eprintln!(
                        "held for the person by this project's inbound trust; no answer will come: if released from question {question}, it reaches its recipient as a message"
                    );
                }
                _ => bail!("unexpected question response"),
            }
        }
        Command::CancelQuestion { agent, message } => {
            client
                .call(&Request::CancelQuestion {
                    agent: sender::resolve(&client, agent)
                        .await?
                        .unwrap_or_else(|| HUMAN.into()),
                    message: message.into(),
                })
                .await?;
        }
        Command::Answer {
            agent,
            message,
            text,
            choices,
            other,
            note,
        } => {
            let request = Request::Answer {
                from: sender::resolve(&client, agent).await?,
                message: MessageId::from(message),
                text: text.unwrap_or_default(),
                choices,
                other,
                note,
            };
            if let Response::Sent { message, .. } = client.call(&request).await? {
                println!("{message}");
            }
        }
        Command::Activity {
            agent,
            project,
            all,
        } => {
            let request = Request::Activity {
                agent,
                project: project.as_deref().map(project_selector),
                all,
            };
            if let Response::Activity { activity } = client.call(&request).await? {
                print_activity(&client, &activity).await;
            }
        }
        Command::UsageStorage(args) => {
            print_json(&agentd::usage_storage::inspect(&args.home)?)?;
        }
        Command::UsageScan(args) => {
            use agentdocker_core::usage::report::{Group, Query};
            use agentdocker_host::usage::{discovery::Root, reader::Runtime};
            let roots = args
                .codex
                .into_iter()
                .map(|path| Root {
                    runtime: Runtime::Codex,
                    path,
                })
                .chain(args.claude.into_iter().map(|path| Root {
                    runtime: Runtime::Claude,
                    path,
                }))
                .collect();
            let by = match args.by.as_str() {
                "provider" => Group::Provider,
                "hour" => Group::Hour,
                _ => Group::Model,
            };
            print_json(&agentd::usage_scan::scan(
                roots,
                Query {
                    by,
                    since: args.since,
                    until: args.until,
                    ..Query::default()
                },
            )?)?;
        }
        Command::Usage(args) => {
            use agentdocker_core::usage::report::Group;
            let by = Group::parse(&args.by).unwrap_or_default();
            let request = Request::Usage {
                project: args.project.as_deref().map(project_selector),
                agent: args.agent,
                since: args.since,
                until: args.until,
                by,
            };
            match client.call(&request).await? {
                Response::Usage { report } if args.json => print_json(&report)?,
                Response::Usage { report } => {
                    let names = usage_names(&client, &report).await;
                    format::usage_report(&report, &names)
                }
                other => bail!("unexpected reply to usage: {other:?}"),
            }
        }
        Command::Top => top::run(&client).await?,
        Command::Pause(args) => {
            let project = match args.project {
                Some(selector) => Some(project_selector(&selector)),
                None if args.list => None,
                None => Some(std::env::current_dir()?.display().to_string()),
            };
            // Listing names nobody; a sender is resolved only for a hold
            // or its lifting, so `pause --list` works from any shell.
            let from = if args.list {
                HUMAN.to_owned()
            } else {
                sender::resolve(&client, args.from)
                    .await?
                    .unwrap_or_else(|| HUMAN.into())
            };
            if args.list {
                if let Response::Pauses { pauses } = client.call(&Request::Pauses).await? {
                    if pauses.is_empty() {
                        println!("no project is paused");
                    } else {
                        let rows: Vec<Vec<String>> = pauses
                            .iter()
                            .map(|p| {
                                vec![
                                    p.project.short().to_owned(),
                                    p.by.clone(),
                                    agentdocker_core::journal::ago(chrono::Utc::now(), p.at),
                                    p.reason.clone(),
                                ]
                            })
                            .collect();
                        format::table(&["PROJECT", "BY", "SINCE", "REASON"], &rows);
                    }
                }
            } else if args.lift {
                if let Response::Ok = client
                    .call(&Request::ResumeProject { from, project })
                    .await?
                {
                    println!("resumed");
                }
            } else {
                let Some(reason) = args.reason else {
                    bail!("give a reason, or --lift or --list");
                };
                if let Response::Pause { pause, readiness } = client
                    .call(&Request::Pause {
                        from,
                        project,
                        reason,
                    })
                    .await?
                {
                    println!("{}", pause.project);
                    eprintln!(
                        "Paused: {}. Agents take no new leases until `agentdocker pause --project {} --lift`.",
                        pause.reason, pause.project
                    );
                    if let Some(readiness) = &readiness {
                        format::send_readiness(readiness);
                    }
                }
            }
        }
        Command::Waiting => {
            if let Response::Waiting { waiting } = client.call(&Request::Waiting).await? {
                if waiting.is_empty() {
                    println!("nobody is waiting for a resource");
                } else {
                    let names = agent_names(&client).await;
                    let rows: Vec<Vec<String>> = waiting
                        .iter()
                        .enumerate()
                        .map(|(place, w)| {
                            vec![
                                (place + 1).to_string(),
                                named(&names, &w.agent),
                                format::resource(&w.resource),
                                w.mode.to_string(),
                                w.priority.to_string(),
                                format::ago(w.since),
                            ]
                        })
                        .collect();
                    format::table(
                        &["#", "AGENT", "RESOURCE", "MODE", "PRIORITY", "WAITING"],
                        &rows,
                    );
                }
            }
        }
        Command::Contest(args) => contest(&client, args.command).await?,
        Command::Contests {
            project,
            agent,
            all,
        } => {
            let request = Request::Contests {
                contest: None,
                project: project.as_deref().map(project_selector),
                agent,
                all,
            };
            if let Response::Contests { contests } = client.call(&request).await? {
                if contests.is_empty() {
                    println!("no contests; open one with `agentdocker contest open`");
                } else {
                    for contest in &contests {
                        println!("{}", contest.line());
                    }
                }
            }
        }
        Command::SecretReview(args) => secret_review::run(&client, args).await?,
        Command::Team { .. } => crew::refuse_gated()?,
        Command::Questions { agent, me } => {
            let agent = if me { Some(HUMAN.to_owned()) } else { agent };
            if let Response::Questions { questions } =
                client.call(&Request::Questions { agent }).await?
            {
                for question in &questions {
                    println!("{}", format::question_line(question));
                }
            }
        }
        Command::Watch {
            agent,
            me,
            after_seq,
            topics,
        } => {
            let agent = if me { Some(HUMAN.to_owned()) } else { agent };
            if agent.is_none() && topics.is_empty() {
                bail!("watch needs --as <agent>, --me, and/or topic patterns");
            }
            // A watcher that starts from a point, or that has no agent
            // whose acknowledgements say where it was, picks its topics up
            // again after the last topic message it showed.
            let from_point = agent.is_none() || after_seq.is_some();
            let last = std::cell::Cell::new(after_seq);
            let request = Request::Subscribe {
                agent: agent.clone(),
                topics: topics.clone(),
                after_seq,
            };
            client
                .stream_resuming(
                    &request,
                    || {
                        eprintln!(
                            "agentdocker: the daemon was replaced; watching again (messages addressed to an agent stay in its inbox, and topics replay what they kept)"
                        );
                        (from_point && !topics.is_empty()).then(|| Request::Subscribe {
                            agent: agent.clone(),
                            topics: topics.clone(),
                            after_seq: last.get(),
                        })
                    },
                    |response| {
                        match response {
                            Response::Message { message, seq } => {
                                if let Some(seq) = seq {
                                    last.set(Some(last.get().map_or(seq, |was| was.max(seq))));
                                }
                                println!("{}", format::message_line_at(&message, seq));
                            }
                            Response::Lagged {
                                skipped,
                                replay: true,
                            } => eprintln!(
                                "agentdocker: {skipped} older kept topic message(s) not replayed; one watch replays at most a topic's newest {} and {} in all",
                                agentdocker_core::topic::REPLAY_PER_TOPIC,
                                agentdocker_core::topic::REPLAY_TOTAL
                            ),
                            _ => {}
                        }
                        Ok(true)
                    },
                )
                .await?;
        }
        Command::Inbox {
            agent,
            drain,
            peek,
            ack,
        } => {
            if !ack.is_empty() {
                match client
                    .call(&Request::AckInbox {
                        agent,
                        messages: ack.into_iter().map(MessageId::from).collect(),
                    })
                    .await?
                {
                    Response::Ok => (),
                    Response::InputOwned { .. } => bail!(
                        "This session's message delivery owns these messages; they are acknowledged only when its tool confirms it took them."
                    ),
                    other => bail!("unexpected acknowledgement response: {other:?}"),
                }
            } else {
                let request = if peek {
                    Request::PeekInput { agent }
                } else {
                    Request::Inbox { agent, drain }
                };
                match client.call(&request).await? {
                    Response::Messages { messages } => {
                        for message in &messages {
                            println!("{}", format::message_line(message));
                        }
                    }
                    Response::InputOwned { .. } => eprintln!(
                        "This session's message delivery owns this queue. Use --peek to look at it without taking the messages."
                    ),
                    other => bail!("unexpected inbox response: {other:?}"),
                }
            }
        }
        Command::Claim(args) => {
            let agent = sender::resolve(&client, args.agent)
                .await?
                .context("claim as an agent: give --as, or run from an agent's session")?;
            let resource = resource_key(&args.resource);
            if args.fresh {
                // A daemon that does not know the word ignores it and
                // renews the lease another worker holds, and its answer
                // reads as a grant. Asked first, where nothing is changed
                // by asking.
                let knows = matches!(
                    client.call(&Request::Ping).await?,
                    Response::Pong { features, .. }
                        if features.iter().any(|f| f == agentdocker_core::protocol::FEATURE_FRESH_CLAIM)
                );
                if !knows {
                    bail!(
                        "the running daemon does not know a fresh claim: it is older than this command and would renew a lease you already hold instead. Nothing was claimed. `agentdocker daemon restart` switches to the installed build once no agent work is running"
                    );
                }
            }
            let started = std::time::Instant::now();
            let wait = std::time::Duration::from_secs(args.wait);
            let mut first = true;
            let answer = loop {
                let request = Request::Claim {
                    agent: agent.clone(),
                    resource: resource.clone(),
                    amount: args.amount,
                    mode: if args.shared {
                        LeaseMode::Shared
                    } else {
                        LeaseMode::Exclusive
                    },
                    ttl_secs: args.ttl,
                    note: args.note.clone(),
                    wait_secs: claim_wait_secs(wait, started.elapsed(), first),
                    priority: args.priority,
                    automatic: false,
                    fresh: args.fresh,
                    actor: args.actor.clone(),
                };
                first = false;
                let response = client.call_raw(&request).await?;
                // Another worker of this same agent holds it. The daemon
                // queues no agent behind itself, so the wait is kept here:
                // ask again until it is spent.
                let own = matches!(
                    &response,
                    Response::Error { code: agentdocker_core::ErrorCode::Conflict, details: Some(details), .. }
                        if details["own"] == true
                );
                // Asked again only while some of the wait is left, after
                // a pause no longer than what is left of it: the last
                // answer inside the wait is the one that stands.
                let left = wait.saturating_sub(started.elapsed());
                if own && !left.is_zero() {
                    tokio::time::sleep(FRESH_RETRY.min(left)).await;
                    if !wait.saturating_sub(started.elapsed()).is_zero() {
                        continue;
                    }
                }
                break client::into_result(response)?;
            };
            if let Response::Lease { lease } = answer {
                println!("{}", lease.id);
            }
        }
        Command::Renew { agent, lease, ttl } => {
            let agent = sender::resolve(&client, agent)
                .await?
                .context("renew as an agent: give --as, or run from an agent's session")?;
            let request = Request::Renew {
                agent,
                lease: LeaseId::from(lease.as_str()),
                ttl_secs: ttl,
            };
            if let Response::Lease { lease } = client.call(&request).await? {
                println!("{} expires {}", lease.id, format::until(lease.expires_at));
            }
        }
        Command::Release {
            agent,
            lease,
            all,
            summary,
            actor,
        } => {
            let agent = sender::resolve(&client, agent)
                .await?
                .context("release as an agent: give --as, or run from an agent's session")?;
            if all {
                let request = Request::ReleaseAll {
                    agent,
                    summary,
                    summary_source: agentdocker_core::SummarySource::Explicit,
                    only_automatic: false,
                    actor,
                };
                if let Response::Leases { leases } = client.call(&request).await? {
                    for lease in leases {
                        println!("{}", lease.id);
                    }
                }
            } else if let Some(lease) = lease {
                // A lease by its id, or by what it is on: the name `claim`
                // took, which is the one a person has to hand. Which lease
                // that name stands for is the daemon's to say: it alone
                // knows a resource's own spelling, and a lease over or
                // under the resource is not it.
                if names_a_resource(&lease) {
                    let request = Request::ReleaseResource {
                        agent,
                        resource: resource_key(&lease),
                        summary,
                        summary_source: agentdocker_core::SummarySource::Explicit,
                    };
                    if let Response::Leases { leases } = client.call(&request).await? {
                        for lease in leases {
                            // Which lease the name stood for.
                            println!("{}", lease.id);
                        }
                    }
                } else {
                    let request = Request::Release {
                        agent,
                        lease: LeaseId::from(lease.as_str()),
                        summary,
                        summary_source: agentdocker_core::SummarySource::Explicit,
                    };
                    client.call(&request).await?;
                }
            }
        }
        Command::RequestRelease {
            agent,
            resource,
            reason,
        } => {
            let from = sender::resolve(&client, agent)
                .await?
                .context("ask as an agent: give --as, or run from an agent's session")?;
            let request = Request::RequestRelease {
                from,
                resource: resource_key(&resource),
                reason,
            };
            if let Response::ReleaseRequests { requests } = client.call(&request).await? {
                for request in requests {
                    eprintln!(
                        "asked {} to release {} ({} lease{}); its answer arrives as a release_response message",
                        request.holder.short(),
                        format::resource(&request.resource),
                        request.leases.len(),
                        if request.leases.len() == 1 { "" } else { "s" }
                    );
                    println!("{}", request.message);
                }
            }
        }
        Command::RespondRelease {
            agent,
            request,
            accept,
            decline,
            summary,
            reason,
        } => {
            let from = sender::resolve(&client, agent)
                .await?
                .context("answer as an agent: give --as, or run from an agent's session")?;
            let request = Request::RespondRelease {
                from,
                request: MessageId::from(request),
                accept: accept && !decline,
                text: if decline { reason } else { summary },
            };
            if let Response::ReleaseRequest { request } = client.call(&request).await? {
                let answer = request.answer.as_ref();
                let released = answer.map_or(0, |a| a.released.len());
                if answer.is_some_and(|a| a.accepted) && released == 0 {
                    eprintln!(
                        "nothing to release on {} for {}: the leases were already gone",
                        format::resource(&request.resource),
                        request.requester.short()
                    );
                } else if answer.is_some_and(|a| a.accepted) {
                    eprintln!(
                        "released {} ({} lease{}) for {}",
                        format::resource(&request.resource),
                        released,
                        if released == 1 { "" } else { "s" },
                        request.requester.short()
                    );
                } else {
                    eprintln!(
                        "declined to release {} for {}",
                        format::resource(&request.resource),
                        request.requester.short()
                    );
                }
            }
        }
        Command::Journal(args) => journal_command(&client, args).await?,
        Command::Leases {
            agent,
            resource,
            look,
        } => {
            let request = Request::Leases {
                agent,
                resource: resource.as_deref().map(resource_key),
            };
            if let Response::Leases { leases } = client.call(&request).await? {
                let caps = out::Caps::stdout(look);
                if caps.human {
                    out::print(&out::views::leases(&leases, chrono::Utc::now(), caps))?;
                } else {
                    print_leases(&leases);
                }
            }
        }
        Command::Daemon(args) => service::run(socket, args).await?,
        Command::Hook(args) => hooks::run(client, args).await?,
        Command::Mcp(args) => mcp::serve(client, args).await?,
        Command::Connector(args) => connector::run(client, args).await?,
        Command::CodexInput(args) => codex_input::run(client, socket, args).await?,
        Command::CodexQueue(args) => codex_input::external::run(client, socket, args).await?,
        Command::CodexNative(args) => codex_input::external::launch::run(client, args).await?,
        Command::Codex(args) => {
            let program = match agentdocker_host::codex_binary::native_codex_on_path() {
                Ok(program) => program,
                Err(agentdocker_host::codex_binary::NotFound::Absent) => anyhow::bail!(
                    "no `codex` is on PATH; install Codex (`npm install -g @openai/codex`), or name its binary with `agentdocker codex-native --program <path>`"
                ),
                Err(agentdocker_host::codex_binary::NotFound::Unrecognized(found)) => {
                    anyhow::bail!(
                        "{} is not Codex's own binary, npm entry point or npm shim (a wrapper of your own, or a package missing its platform binary); name the binary with `agentdocker codex-native --program <path>`",
                        found.display()
                    )
                }
            };
            codex_input::external::launch::run(
                client,
                codex_input::external::launch::Args::new(program, args.name, args.arguments)
                    .with_resume(args.resume),
            )
            .await?
        }
        Command::CodexQueueUpgrade(args) => {
            codex_input::external::upgrade::run(client, args).await?
        }
        Command::CodexQueueResolve(args) => {
            codex_input::external::resolve::run(client, args).await?
        }
        Command::CodexInputResolve(args) => codex_input::resolve::run(client, socket, args).await?,
        Command::CodexThreads(args) => codex_input::threads::run(&client, args).await?,
        Command::Up { file, names } => teams::up(&client, file.as_deref(), &names).await?,
        Command::Down { file, names, force } => {
            teams::down(&client, file.as_deref(), &names, force).await?;
        }
        Command::Events {
            replay,
            resumable,
            after_cursor,
        } => {
            if resumable {
                let after = after_cursor
                    .map(|raw| serde_json::from_str(&raw))
                    .transpose()
                    .context("--after-cursor requires the complete JSON cursor object")?;
                client
                    .checked_events(after, |response| {
                        println!("{}", serde_json::to_string(&response)?);
                        Ok(true)
                    })
                    .await?;
                return Ok(());
            }
            // A replaced daemon ends this stream without a word; the
            // successor's stream is joined live. `--resumable` is the form
            // that replays exactly from a cursor.
            client
                .stream_resuming(
                    &Request::Events {
                        replay,
                        ready: false,
                    },
                    || {
                        eprintln!(
                            "agentdocker: the daemon was replaced; following its successor (use --resumable for a gapless stream)"
                        );
                        None
                    },
                    |response| {
                        if let Response::Event { event } = response {
                            println!("{}", format::event_line(&event));
                        }
                        Ok(true)
                    },
                )
                .await?;
        }
    }
    Ok(())
}

/// `project` means the project containing the current directory; a
/// `project:` selector is normalised like `ps --project`; anything else
/// is passed through for the daemon to interpret.
pub(crate) fn destination(raw: &str) -> String {
    match raw {
        "project" => format!("project:{}", project_selector(".")),
        _ => match raw.strip_prefix("project:") {
            Some(selector) => format!("project:{}", project_selector(selector)),
            None => raw.to_owned(),
        },
    }
}

/// A project id prefix passes through; anything that names a path (`.`,
/// something with a slash, or an existing entry) becomes absolute so the
/// daemon can find the project containing it.
pub(crate) fn project_selector(raw: &str) -> String {
    let path = PathBuf::from(raw);
    if !(raw == "." || raw.contains('/') || path.exists()) {
        return raw.to_owned();
    }
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&path))
            .unwrap_or(path)
    };
    absolute
        .canonicalize()
        .unwrap_or(absolute)
        .to_string_lossy()
        .into_owned()
}

async fn journal_command(client: &Client, args: JournalArgs) -> Result<()> {
    match args.action {
        Some(JournalAction::Add { agent, summary }) => {
            if let Response::JournalEntry { entry } =
                client.call(&Request::JournalAdd { agent, summary }).await?
            {
                println!("{}", entry.seq);
            }
        }
        Some(JournalAction::Prune { before, project }) => {
            let (before_seq, older_than_secs) = seq_or_duration(&before)?;
            let request = Request::JournalPrune {
                project: project_selector(project.as_deref().unwrap_or(".")),
                before_seq,
                older_than_secs,
            };
            if let Response::Pruned { removed } = client.call(&request).await? {
                println!("removed {removed} entries");
            }
        }
        None if args.new => {
            let (since_seq, _) = since_bounds(args.since.as_deref())?;
            let request = Request::Journal {
                project: project_selector(args.project.as_deref().unwrap_or(".")),
                since_seq,
                until_seq: None,
                agent: None,
                branch: None,
                kind: None,
                path: None,
                grep: None,
                limit: args.limit,
                digest: Some(agentdocker_core::DigestRequest {
                    reader: args
                        .reader
                        .or_else(|| std::env::var("AGENTDOCKER_AGENT_ID").ok())
                        .unwrap_or_else(|| "user".to_owned()),
                    max_entries: args.limit,
                    max_chars: 100_000,
                    max_bytes: None,
                    all_branches: args.all_branches,
                    advance: args.ack,
                }),
            };
            if let Response::Digest { digest, .. } = client.call(&request).await? {
                if digest.text.is_empty() {
                    println!("Nothing new.");
                } else {
                    print!("{}", digest.text);
                }
            }
        }
        None => {
            let path = args.path.as_deref().map(absolute_path);
            // A duration keeps the newest `limit` entries and shows those
            // inside the window; the daemon filters by sequence only.
            let (since_seq, since_at) = since_bounds(args.since.as_deref())?;
            let request = Request::Journal {
                project: project_selector(args.project.as_deref().unwrap_or(".")),
                since_seq,
                until_seq: args.until,
                agent: args.agent.clone(),
                branch: args.branch.clone(),
                kind: args.kind.clone(),
                path: path.clone(),
                grep: args.grep.clone(),
                limit: args.limit,
                digest: None,
            };
            let print = |entry: &agentdocker_core::JournalEntry| {
                println!(
                    "{:>6}  {}  {}",
                    entry.seq,
                    format::clock(entry.at),
                    entry.line()
                );
            };
            // The snapshot, and where its tail starts.
            let snapshot = async {
                let Response::Journal {
                    project,
                    entries,
                    head_seq,
                } = client.call(&request).await?
                else {
                    return Ok(None);
                };
                entries
                    .iter()
                    .filter(|e| since_at.is_none_or(|cutoff| e.at >= cutoff))
                    .for_each(print);
                let last = head_seq
                    .unwrap_or_else(|| entries.last().map_or(since_seq.unwrap_or(0), |e| e.seq))
                    .max(since_seq.unwrap_or(0));
                Ok(Some((project, last)))
            };
            if !args.follow {
                snapshot.await?;
                return Ok(());
            }
            // Wait for subscription readiness before taking the snapshot.
            // Its sequence bound drops entries already printed from that snapshot.
            let filter = agentdocker_core::JournalFilter {
                agent: args.agent,
                branch: args.branch,
                kind: args
                    .kind
                    .as_deref()
                    .and_then(agentdocker_core::JournalKind::parse),
                path: path.map(PathBuf::from),
                grep: args.grep,
                until_seq: args.until,
            };
            client
                .stream_after(
                    &Request::Events {
                        replay: 0,
                        ready: true,
                    },
                    snapshot,
                    |seen, response| {
                        let Some((project, last)) = seen else {
                            return Ok(false);
                        };
                        if let Response::Event { event } = response {
                            if let agentdocker_core::EventKind::JournalAppended { entry } =
                                event.kind
                            {
                                if entry.project == *project
                                    && entry.seq > *last
                                    && filter.matches(&entry)
                                {
                                    print(&entry);
                                }
                            }
                        }
                        Ok(true)
                    },
                )
                .await?;
        }
    }
    Ok(())
}

/// Ledger rows, with agent ids turned into names.
async fn print_changes(client: &Client, changes: &[Change]) -> Result<()> {
    let names: BTreeMap<String, String> = match client
        .call(&Request::List {
            all: true,
            project: None,
            labels: BTreeMap::new(),
        })
        .await
    {
        Ok(Response::Agents { agents, .. }) => agents
            .into_iter()
            .map(|a| (a.id.to_string(), a.spec.name))
            .collect(),
        _ => BTreeMap::new(),
    };
    let rows: Vec<Vec<String>> = changes
        .iter()
        .map(|c| {
            let (by, note) = match &c.by {
                agentdocker_core::Attribution::Agent { agent, note, .. } => (
                    names
                        .get(agent.as_str())
                        .cloned()
                        .unwrap_or_else(|| agent.short().to_owned()),
                    note.clone().unwrap_or_default(),
                ),
                agentdocker_core::Attribution::External => ("external".to_owned(), String::new()),
            };
            vec![
                c.seq.to_string(),
                format::clock(c.at),
                c.kind.to_string(),
                c.path.display().to_string(),
                by,
                c.head
                    .as_deref()
                    .map(|h| h.chars().take(7).collect())
                    .unwrap_or_else(|| "-".to_owned()),
                note,
            ]
        })
        .collect();
    format::table(
        &["SEQ", "WHEN", "KIND", "PATH", "BY", "HEAD", "NOTE"],
        &rows,
    );
    Ok(())
}

/// `repo` for the main checkout, `repo@wt` inside a linked worktree.
fn project_cell(agent: &AgentRecord) -> String {
    match &agent.project {
        None => "-".to_owned(),
        Some(project) => match &project.worktree {
            None => project.name(),
            Some(worktree) => format!(
                "{}@{}",
                project.name(),
                worktree
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ),
        },
    }
}

/// The contest verbs. Opening prints the new id and nothing else, as
/// every other creating verb here does — `channel open`, `claim`,
/// `checkpoint` — so `contest=$(agentdocker contest open …)` captures an
/// id rather than a report. The rest print where the contest stands,
/// because that is the only question anyone has about one.
async fn contest(client: &Client, command: ContestCommand) -> Result<()> {
    // Opening is handled first because it answers differently: an id,
    // not a report.
    if let ContestCommand::Open {
        agent,
        task,
        measure,
        higher_is_better,
        noise,
        entrant,
        project,
        no_channel,
    } = command
    {
        let request = Request::ContestOpen {
            agent,
            project: project.as_deref().map(project_selector),
            task,
            metric: Metric {
                // `seconds` is the one the daemon takes itself, so it is
                // the default: a number nobody can inflate.
                measure: match measure.as_str() {
                    "seconds" | "validation_seconds" => Measure::ValidationSeconds,
                    name => Measure::Reported {
                        name: name.to_owned(),
                    },
                },
                direction: if higher_is_better {
                    Direction::Higher
                } else {
                    Direction::Lower
                },
                noise,
            },
            entrants: entrant,
            channel: !no_channel,
        };
        if let Response::Contest { contest, .. } = client.call(&request).await? {
            println!("{}", contest.id);
        }
        return Ok(());
    }
    let request = match command {
        // Handled above; the compiler still wants the arm.
        ContestCommand::Open { .. } => unreachable!("opening returns early"),
        ContestCommand::Enter { agent, contest } => Request::ContestEnter {
            agent,
            contest: ContestId::from(contest),
        },
        ContestCommand::Submit {
            agent,
            contest,
            validation,
            score,
        } => Request::ContestSubmit {
            agent,
            contest: ContestId::from(contest),
            validation,
            score,
        },
        ContestCommand::Show { contest } => {
            // A lookup by id, not a scan: the daemon reads the one
            // document rather than every contest the project has had.
            let request = Request::Contests {
                contest: Some(ContestId::from(contest)),
                project: None,
                agent: None,
                all: true,
            };
            let Response::Contests { contests } = client.call(&request).await? else {
                return Ok(());
            };
            match contests.first() {
                Some(found) => print_contest(client, found, &found.standing()).await,
                None => bail!("the daemon found no such contest"),
            }
            return Ok(());
        }
        ContestCommand::Close {
            agent,
            contest,
            winner,
            resolution,
        } => Request::ContestClose {
            agent,
            contest: ContestId::from(contest),
            winner,
            resolution,
        },
    };
    if let Response::Contest { contest, standing } = client.call(&request).await? {
        print_contest(client, &contest, &standing).await;
    }
    Ok(())
}

/// A contest as a table of attempts, best first, with where it stands.
async fn print_contest(client: &Client, contest: &Contest, standing: &Standing) {
    let names = agent_names(client).await;
    println!("{}  {}", contest.id, contest.task);
    println!(
        "ranked by {} ({}), ties within {}{}",
        contest.metric.measure.name(),
        match contest.metric.direction {
            Direction::Lower => "lower is better",
            Direction::Higher => "higher is better",
        },
        contest.metric.noise,
        if contest.metric.measure.measured() {
            " — measured by the daemon, not reported"
        } else {
            " — reported by entrants, so review is the check"
        }
    );
    if let Some(channel) = &contest.channel {
        println!("channel: {channel}");
    }
    let ranked = contest.ranked();
    if ranked.is_empty() {
        println!(
            "\nno passing entries yet from {} entrant(s)",
            contest.entrants.len()
        );
    } else {
        println!();
        let rows: Vec<Vec<String>> = ranked
            .iter()
            .enumerate()
            .map(|(place, entry)| {
                vec![
                    (place + 1).to_string(),
                    named(&names, &entry.agent),
                    format!("{}", entry.score),
                    entry
                        .head
                        .as_deref()
                        .unwrap_or("-")
                        .chars()
                        .take(7)
                        .collect(),
                    entry.validation.clone(),
                    format::ago(entry.submitted_at),
                ]
            })
            .collect();
        format::table(
            &["#", "AGENT", "SCORE", "HEAD", "EVIDENCE", "SUBMITTED"],
            &rows,
        );
    }
    println!();
    match standing {
        Standing::Open { entrants, entries } => {
            println!("{entries} of {entrants} entrant(s) have submitted");
        }
        Standing::Leader {
            agent,
            score,
            margin: Some(margin),
        } => println!(
            "{} leads with {score}, {margin} clear of the next",
            named(&names, agent)
        ),
        Standing::Leader { agent, score, .. } => {
            println!("{} is the only entry: {score}", named(&names, agent));
        }
        Standing::Tied { agents, score } => println!(
            "tied at {score}, inside the noise floor: {}. The metric has said all it can — \
             review them in the channel and close with an explicit winner.",
            agents
                .iter()
                .map(|a| named(&names, a))
                .collect::<Vec<_>>()
                .join(" and ")
        ),
        Standing::Settled { winner, resolution } => println!(
            "settled: {} wins{}",
            named(&names, winner),
            resolution
                .as_ref()
                .map(|r| format!(" — {r}"))
                .unwrap_or_default()
        ),
    }
}

/// What each agent is doing, blocked ones first, with the reason spelled
/// out: a blocked agent is blocked on a named resource held by a named
/// agent, which is the whole point of deriving this rather than guessing.
/// Names for the IDs a usage report is keyed by, from every agent the
/// daemon still knows (ended ones included); none when it cannot say.
async fn usage_names(
    client: &Client,
    report: &agentdocker_core::usage::report::Report,
) -> std::collections::HashMap<String, String> {
    use agentdocker_core::usage::report::Group;
    if report.by == Group::Card {
        // A card by its key, while the board still has it.
        let mut names = std::collections::HashMap::new();
        for id in report.rows.iter().filter_map(|row| row.key.clone()) {
            if let Ok(Response::TaskDetail { task, .. }) =
                client.call(&Request::TaskGet { task: id.clone() }).await
                && !task.key.is_empty()
            {
                names.insert(id, task.key);
            }
        }
        return names;
    }
    if !matches!(report.by, Group::Agent | Group::Project) {
        return Default::default();
    }
    let Ok(Response::Agents { agents, aliases }) = client
        .call(&Request::List {
            all: true,
            project: None,
            labels: Default::default(),
        })
        .await
    else {
        return Default::default();
    };
    let mut names: std::collections::HashMap<String, String> = agents
        .iter()
        .filter_map(|agent| match report.by {
            Group::Agent => Some((agent.id.to_string(), agent.spec.name.clone())),
            _ => agent.project.as_ref().map(|project| {
                let name = project
                    .root
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| project.root.display().to_string());
                (project.id().to_string(), name)
            }),
        })
        .collect();
    // Usage attributed under an ID that was since folded into another
    // record is named after the record it became.
    if matches!(report.by, Group::Agent) {
        for (former, current) in &aliases {
            if let Some(name) = names.get(&current.to_string()).cloned() {
                names.entry(former.to_string()).or_insert(name);
            }
        }
    }
    names
}

async fn print_activity(client: &Client, activity: &[AgentActivity]) {
    if activity.is_empty() {
        println!("no agents");
        return;
    }
    let names = agent_names(client).await;
    let rows: Vec<Vec<String>> = activity
        .iter()
        .map(|a| {
            let (detail, since) = match &a.activity {
                Activity::Blocked {
                    resource,
                    held_by,
                    since,
                } => (
                    format!(
                        "{} held by {}",
                        format::resource(resource),
                        if held_by.is_empty() {
                            "nobody yet".to_owned()
                        } else {
                            held_by
                                .iter()
                                .map(|h| named(&names, h))
                                .collect::<Vec<_>>()
                                .join(", ")
                        }
                    ),
                    Some(*since),
                ),
                Activity::Working { since } | Activity::Idle { since } => {
                    (String::new(), Some(*since))
                }
                Activity::Waiting {
                    since,
                    reason,
                    judged,
                    detail,
                } => {
                    let what: String = match (reason, judged) {
                        (Some(reason), Some(judged)) => format!(
                            "{}, in its terminal (judged from its screen, {})",
                            format::judged_errand(*reason),
                            judged.percent()
                        ),
                        (None, Some(judged)) => format!(
                            "for you, in its terminal (judged from its screen, {})",
                            judged.percent()
                        ),
                        (Some(agentdocker_core::WaitReason::Permission), None) => {
                            "for permission, in its terminal".into()
                        }
                        (Some(agentdocker_core::WaitReason::Question), None) => {
                            "for an answer, in its terminal".into()
                        }
                        _ => "for you, in its terminal".into(),
                    };
                    (
                        match detail {
                            Some(detail) => format!("{what}: {detail}"),
                            None => what,
                        },
                        Some(*since),
                    )
                }
                Activity::Unknown => ("no fresh activity reports".into(), None),
                Activity::Starting | Activity::Finished => (String::new(), None),
            };
            // The three parts in words; a daemon predating them gives
            // none, and the one activity word stands in for the state.
            let (state, status, waiting_for) = match a.identity() {
                Some(identity) => (
                    identity.state.word().to_owned(),
                    identity.status.word().to_owned(),
                    identity.waiting_for.word().to_owned(),
                ),
                None => (
                    a.activity.label().to_owned(),
                    "-".to_owned(),
                    "-".to_owned(),
                ),
            };
            let detail = match a.evidence {
                Some(agentdocker_core::status::Evidence::Weak) if detail.is_empty() => {
                    "weak evidence".to_owned()
                }
                Some(agentdocker_core::status::Evidence::Weak) => {
                    format!("{detail} (weak evidence)")
                }
                _ => detail,
            };
            vec![
                a.agent.short().to_owned(),
                a.name.clone(),
                state,
                status,
                waiting_for,
                a.held_cards
                    .iter()
                    .map(|card| card.key.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                detail,
                since.map(format::ago).unwrap_or_else(|| "-".to_owned()),
            ]
        })
        .collect();
    format::table(
        &[
            "AGENT ID",
            "NAME",
            "STATE",
            "STATUS",
            "WAITING FOR",
            "CARDS",
            "DETAIL",
            "SINCE",
        ],
        &rows,
    );
}

/// Agents, then — dimmed — running agent processes nobody registered,
/// shown under the name `adopt` would give them.
/// `inspect`'s JSON: the record as it is, every key kept, with one more
/// key, `restart`, where the daemon's answer was read against this very
/// run: the view, or null where none applies. Unknown leaves the key out,
/// never null.
fn inspect_json(agent: &AgentRecord, known: agentdocker_core::restart::Known) -> Result<Value> {
    let mut json = serde_json::to_value(agent)?;
    if let Some(detail) = agent.spec.access_detail() {
        json["access_detail"] = detail.into();
    }
    if let (agentdocker_core::restart::Known::Known(view), Some(object)) =
        (known, json.as_object_mut())
    {
        object.insert("restart".to_owned(), serde_json::to_value(view)?);
    }
    Ok(json)
}

/// The restart view beside a record: only one read against the very run
/// it shows. The tests' way to ask, as `ps` asked before a person's
/// reading and a script's parted.
#[cfg(test)]
fn restart_known(
    outlooks: &BTreeMap<agentdocker_core::AgentId, agentdocker_core::restart::Outlook>,
    record: &AgentRecord,
) -> Option<agentdocker_core::restart::RestartView> {
    match agentdocker_core::restart::Outlook::known_for(outlooks.get(&record.id), record) {
        agentdocker_core::restart::Known::Known(view) => view,
        agentdocker_core::restart::Known::Unknown => None,
    }
}

/// What `ps` says in an agent's STATUS column, as a script reads it.
#[cfg(test)]
fn status_cell(
    a: &AgentRecord,
    now: chrono::DateTime<chrono::Utc>,
    restart: Option<&agentdocker_core::restart::RestartView>,
) -> String {
    let known = agentdocker_core::restart::Known::Known(restart.copied());
    status(a, now, known, false).0
}

/// An agent's state as `ps` shows it: the words of its STATUS column and
/// the tone of that same state, worked out together so that one cannot
/// say "not connected" while the other says running.
///
/// `known` is what the daemon answered about this very run coming back.
/// For a person, an ended run whose answer was for another run, or did
/// not come, is said to be unknown; a script reads what it always read,
/// where that case and "it does not come back" are the same words.
fn status(
    a: &AgentRecord,
    now: chrono::DateTime<chrono::Utc>,
    known: agentdocker_core::restart::Known,
    human: bool,
) -> (String, agentdocker_core::Tone) {
    use agentdocker_core::restart::Known;
    let tone = agentdocker_core::Tone::of_agent(a, now);
    // A browser agent, or a conversation known by its key alone, no
    // process ends: registered until revoked or ended, but not connected
    // once unheard from.
    let words = if a.connector_absent(now) || a.session_absent(now) {
        "not connected".to_owned()
    } else if let Some(dead_end) = a.container_dead_end() {
        // Refused at a dead end, which 'created' would hide.
        dead_end.words().to_owned()
    } else {
        // How it ended where the daemon saw, else its status; for an
        // ended run, whether it comes back.
        let mut words = a.ended_words();
        if !a.status.is_live() {
            let view = match known {
                Known::Known(view) => view,
                Known::Unknown => None,
            };
            let more = view
                .map(|view| view.words(now))
                .or_else(|| a.restart_cleared_words())
                .or_else(|| {
                    (human && known == Known::Unknown)
                        .then(|| "whether it comes back is not known".to_owned())
                });
            if let Some(more) = more {
                words.push_str(" · ");
                words.push_str(&more);
            }
        }
        words
    };
    (words, tone)
}

/// How `ps` is printed, and what it could not read: said to a person,
/// and left out of what a script reads, which is what it always was.
struct Printed<'a> {
    caps: out::Caps,
    unread: &'a [&'a str],
}

/// What `ps` read from the daemon.
#[derive(Clone, Copy)]
struct Fleet<'a> {
    agents: &'a [AgentRecord],
    unadopted: &'a [DiscoveredProcess],
    activity: &'a [AgentActivity],
    input_sources: &'a [AgentRecord],
    aliases: &'a BTreeMap<agentdocker_core::AgentId, agentdocker_core::AgentId>,
    tokens: &'a HashMap<String, String>,
    restarts: &'a BTreeMap<agentdocker_core::AgentId, agentdocker_core::restart::Outlook>,
}

/// The table `ps` prints: its headers, a row an agent and then a row a
/// process nobody registered (from `set_back` on), and each agent's
/// state's tone.
struct AgentTable {
    headers: Vec<&'static str>,
    rows: Vec<Vec<String>>,
    tones: Vec<agentdocker_core::Tone>,
    set_back: usize,
    decisions: Vec<Decision>,
}

/// What `ps --input-details` says under its table: each agent that
/// cannot be told something now, at the same `now` the table was made at.
fn readiness_details(
    agents: &[AgentRecord],
    decisions: &[Decision],
) -> Vec<agentdocker_core::RecipientReadiness> {
    agents
        .iter()
        .zip(decisions)
        .filter_map(|(agent, decision)| {
            agentdocker_core::RecipientReadiness::from_decision(agent, decision)
        })
        .collect()
}

/// In row order, using the exact decisions the table printed. Only the
/// discovery notice also goes to a script. The shell check can read files,
/// so defer it until a listed session needs it.
fn ps_notices(
    agents: &[AgentRecord],
    decisions: &[Decision],
    human: bool,
    details: bool,
    adoptable: usize,
    shell: impl FnOnce() -> Option<String>,
) -> Vec<String> {
    const LIMIT: usize = 5;
    let mut lines = Vec::new();
    let mut live = agents
        .iter()
        .zip(decisions)
        .filter(|(a, _)| a.status.is_live() && a.spec.runtime != agentdocker_core::HUMAN_RUNTIME);
    if human && !details {
        let mut more = 0;
        for (agent, decision) in live.clone() {
            let name = &agent.spec.name;
            if let Some(step) = decision.person_action(&agent.spec.runtime, name) {
                if lines.len() < LIMIT {
                    lines.push(
                        out::text::shown(&format!("{name} ({}) · {step}", agent.id.short()))
                            .into_owned(),
                    );
                } else {
                    more += 1;
                }
            }
        }
        if more > 0 {
            let tail = if more == 1 {
                "session needs"
            } else {
                "sessions need"
            };
            lines.push(format!(
                "{more} more {tail} attention. Run `agentdocker ps --input-details`."
            ));
        }
    }
    if adoptable > 0 {
        lines.push(format!(
            "{adoptable} running agent process(es) nobody registered; `agentdocker adopt <pid>` brings one in"
        ));
    }
    if human && !details {
        let roleless = live.clone().filter(|(a, _)| a.roles().is_empty()).count();
        if roleless > 0 {
            let tail = if roleless == 1 {
                "session holds"
            } else {
                "sessions hold"
            };
            lines.push(format!(
                "{roleless} live {tail} no role; `agentdocker role` assigns one"
            ));
        }
    }
    if human
        && live.any(|(a, d)| readiness::is_deaf_typed_launch(a, d))
        && let Some(note) = shell()
    {
        lines.push(note);
    }
    lines
}

fn print_agents(
    fleet: &Fleet<'_>,
    now: chrono::DateTime<chrono::Utc>,
    printed: Printed<'_>,
) -> Result<Vec<Decision>> {
    let Printed { caps, unread } = printed;
    let table = agent_table(fleet, now, caps.human);
    if !caps.human {
        // What a script reads: every column, nothing set back, the same
        // bytes at a terminal as in a pipe.
        format::table(&table.headers, &table.rows);
        return Ok(table.decisions);
    }
    out::print(&out::views::agents(
        &table.headers,
        table.rows,
        &table.tones,
        table.set_back,
        unread,
        caps,
    ))?;
    if !fleet.agents.is_empty() {
        out::print("Use a NAME, an AGENT ID or the start of an ID in any command.\n")?;
        for agent in fleet.agents.iter().filter(|a| a.name_is_generated()) {
            let name = out::text::shown(&agent.spec.name);
            if agent.status.is_live() {
                let target = gate::shell_word(&agent.spec.name)
                    .filter(|word| !word.starts_with('-'))
                    .unwrap_or_else(|| agent.id.to_string());
                out::print(&format!(
                    "{name} is a generated name. Rename it with: agentdocker rename {target} <new name>\n"
                ))?;
            } else {
                // Finished sessions keep their names. A command with that
                // name could even rename somebody else's live session.
                out::print(&format!("{name} is a generated name.\n"))?;
            }
        }
    }
    Ok(table.decisions)
}

/// `ps`'s table from what was read, against one clock: every cell that
/// says a time or a state that depends on one is worked out at `now`.
fn agent_table(fleet: &Fleet<'_>, now: chrono::DateTime<chrono::Utc>, human: bool) -> AgentTable {
    let Fleet {
        agents,
        unadopted,
        activity,
        input_sources,
        aliases,
        tokens,
        restarts,
    } = *fleet;
    let mut tones = Vec::with_capacity(agents.len());
    let with_tokens = agents.iter().any(|a| tokens.contains_key(a.id.as_str()));
    let doing = |id: &agentdocker_core::AgentId| {
        activity
            .iter()
            .find(|a| a.agent == *id)
            .map(format::activity_cell)
            .unwrap_or_else(|| "-".to_owned())
    };
    let in_session =
        agents.iter().any(|a| a.session.is_some()) || unadopted.iter().any(|p| p.session.is_some());
    // Said only where a Claude Code team is: the column is noise otherwise.
    let in_team =
        agents.iter().any(|a| a.team.is_some()) || unadopted.iter().any(|p| p.team.is_some());
    let team_cell = |team: Option<&agentdocker_core::TeamMembership>| {
        team.map(agentdocker_core::TeamMembership::describe)
            .unwrap_or_else(|| "-".to_owned())
    };
    let session_cell = |session: Option<&Session>| {
        session
            .map(Session::describe)
            .unwrap_or_else(|| "-".to_owned())
    };
    // What the provider says of an agent's own thread, where any says
    // anything: the role it was spawned with and whose thread spawned it.
    let with_threads = agents.iter().any(|a| {
        a.thread
            .as_ref()
            .is_some_and(|t| t.role.is_some() || t.parent.is_some())
    });
    let thread_cell = |a: &AgentRecord| thread_cell(a, agents);
    let decisions: Vec<_> = agents
        .iter()
        .map(|a| {
            readiness::decide_in(a, input_sources, now, |word| {
                aliases.get(&word.into()).is_some_and(|id| id != &a.id)
            })
        })
        .collect();
    let opencode = std::cell::OnceCell::new();
    let mut rows: Vec<Vec<String>> = agents
        .iter()
        .zip(&decisions)
        .map(|(a, decision)| {
            let mut row = vec![
                a.id.short().to_owned(),
                a.spec.name.clone(),
                project_cell(a),
                a.vcs
                    .as_ref()
                    .map(|v| match (&v.branch, &v.head) {
                        (Some(branch), _) => branch.clone(),
                        (None, Some(_)) => "(detached)".to_owned(),
                        (None, None) => "-".to_owned(),
                    })
                    .unwrap_or_else(|| "-".to_owned()),
                a.vcs
                    .as_ref()
                    .and_then(VcsState::short_head)
                    .unwrap_or("-")
                    .to_owned(),
                a.spec.runtime.clone(),
                a.effective_model().unwrap_or("-").to_owned(),
                if a.spec.started_with_full_access() {
                    "full"
                } else {
                    ""
                }
                .to_owned(),
                {
                    let known =
                        agentdocker_core::restart::Outlook::known_for(restarts.get(&a.id), a);
                    let (words, tone) = status(a, now, known, human);
                    tones.push(tone);
                    words
                },
                if a.spec.runtime == agentdocker_core::HUMAN_RUNTIME {
                    "App inbox".into()
                } else {
                    match &decision.fix {
                        _ if a.controller_release_missing => decision.state.words(a, now),
                        readiness::Fix::Attach { .. } if !human => {
                            format!(
                                "{} · {}",
                                decision.state.label(),
                                readiness::attach_command(a)
                            )
                        }
                        agentdocker_core::readiness::Fix::Reconnect { command, .. }
                            if decision.state == agentdocker_core::readiness::State::Ended =>
                        {
                            format!("{} · {command}", decision.state.label())
                        }
                        _ => {
                            let mut words = decision.state.words(a, now);
                            if let Some(issue) = agentdocker_core::runtime::opencode::gap(a, now) {
                                let info = opencode.get_or_init(|| {
                                    let spec = agentdocker_core::runtime::spec("opencode")?;
                                    agentdocker_host::runtimes::inspect(
                                        spec,
                                        &agentdocker_host::runtimes::Roots::from_env(),
                                        "agentdocker",
                                    )
                                    .ok()
                                });
                                words.push_str(&format!(" · {}", issue.words(info.as_ref())));
                            }
                            words
                        }
                    }
                },
                doing(&a.id),
            ];
            if with_tokens {
                row.push(
                    tokens
                        .get(a.id.as_str())
                        .cloned()
                        .unwrap_or_else(|| "-".to_owned()),
                );
            }
            if with_threads {
                row.push(thread_cell(a));
            }
            if in_session {
                row.push(session_cell(a.session.as_ref()));
            }
            if in_team {
                row.push(team_cell(a.team.as_ref()));
            }
            row.push(
                a.pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".to_owned()),
            );
            row.push(agentdocker_core::journal::ago(now, a.created_at));
            row
        })
        .collect();
    let first_unadopted = rows.len();
    rows.extend(unadopted.iter().map(|p| {
        let (status_cell, input_cell) = match duplicate_live_holder(p, input_sources) {
            Some(holder) => (
                "duplicate".to_owned(),
                agentdocker_core::readiness::live_session_duplicate_message(holder),
            ),
            None => ("unadopted".to_owned(), "Not connected".to_owned()),
        };
        let mut row = vec![
            "-".to_owned(),
            p.default_name(),
            p.project
                .as_ref()
                .map(ProjectRef::name)
                .unwrap_or_else(|| "-".to_owned()),
            "-".to_owned(),
            "-".to_owned(),
            p.runtime.clone(),
            "-".to_owned(),
            String::new(),
            status_cell,
            input_cell,
            "-".to_owned(),
        ];
        if with_tokens {
            row.push("-".to_owned());
        }
        if with_threads {
            row.push("-".to_owned());
        }
        if in_session {
            row.push(session_cell(p.session.as_ref()));
        }
        if in_team {
            row.push(team_cell(p.team.as_ref()));
        }
        row.push(p.pid.to_string());
        row.push(
            p.started_at
                .map(|at| agentdocker_core::journal::ago(now, at))
                .unwrap_or_else(|| "-".to_owned()),
        );
        row
    }));
    let mut headers = vec![
        "AGENT ID", "NAME", "PROJECT", "BRANCH", "HEAD", "RUNTIME", "MODEL", "ACCESS", "STATUS",
        "INPUT", "DOING",
    ];
    if with_tokens {
        headers.push("TOKENS 24H");
    }
    if with_threads {
        headers.push("THREAD");
    }
    if in_session {
        headers.push("LIVES IN");
    }
    if in_team {
        headers.push("TEAM");
    }
    headers.extend(["PID", "CREATED"]);
    AgentTable {
        headers,
        rows,
        tones,
        set_back: first_unadopted,
        decisions,
    }
}

/// Match an unadopted process whose command line explicitly names a resumed
/// conversation against a live record already holding that conversation in the
/// same project (for runtimes enforcing one live process per conversation).
/// Picker (`--resume` with no id) and `--continue` resumes return `None` here
/// and are reported inside the session if refused.
fn duplicate_live_holder<'a>(
    process: &DiscoveredProcess,
    sources: &'a [AgentRecord],
) -> Option<&'a AgentRecord> {
    if !agentdocker_core::runtime::refuses_live_duplicate_session(&process.runtime) {
        return None;
    }
    let project = process.project.as_ref()?;
    let argv: Vec<String> = process
        .command
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let session = agentdocker_host::procinfo::resume_request(&argv)?.session?;
    let mut matches: Vec<&AgentRecord> = sources
        .iter()
        .filter(|agent| agent.status.is_live())
        .filter(|agent| agent.spec.runtime == process.runtime)
        .filter(|agent| agent.pid != Some(process.pid))
        .filter(|agent| {
            agent
                .project
                .as_ref()
                .is_some_and(|other| other.root == project.root)
        })
        .filter(|agent| {
            agentdocker_core::identity::resumed_session_id(agent) == Some(session.as_str())
        })
        .collect();
    matches.sort_by(|a, b| a.id.cmp(&b.id));
    matches.first().copied()
}

/// The `ps` THREAD cell: what the provider says of the agent's own thread.
/// A spawned thread reads `<role> of <parent>` (or `child of <parent>`
/// without a role), the parent by its agent's name where one is listed, by
/// its short id, or by the thread's own first characters where no agent is
/// bound to it; a root thread, or one not read yet, is `-`.
fn thread_cell(agent: &AgentRecord, agents: &[AgentRecord]) -> String {
    let Some(thread) = &agent.thread else {
        return "-".to_owned();
    };
    let role = thread.role.as_deref().map(format::single_line);
    let parent = thread.parent.as_ref().map(|parent| match &parent.agent {
        Some(id) => agents
            .iter()
            .find(|a| a.id == *id)
            .map(|a| a.spec.name.clone())
            .unwrap_or_else(|| id.short().to_owned()),
        None => format!("thread {}", format::short(&parent.thread)),
    });
    match (role, parent) {
        (Some(role), Some(parent)) => format!("{role} of {parent}"),
        (Some(role), None) => role,
        (None, Some(parent)) => format!("child of {parent}"),
        (None, None) => "-".to_owned(),
    }
}

/// One row per channel, with how many reviews it carries.
async fn print_channels(client: &Client, channels: &[agentdocker_core::Channel]) -> Result<()> {
    if channels.is_empty() {
        println!("no channels; the daemon opens one when two checkouts change the same path");
        return Ok(());
    }
    let names = agent_names(client).await;
    let rows: Vec<Vec<String>> = channels
        .iter()
        .map(|c| {
            vec![
                c.id.to_string(),
                if c.is_open() { "open" } else { "closed" }.to_owned(),
                c.title(),
                c.members
                    .iter()
                    .map(|m| named(&names, m))
                    .collect::<Vec<_>>()
                    .join(", "),
                c.reviews.len().to_string(),
                format::ago(c.opened_at),
            ]
        })
        .collect();
    format::table(
        &["CHANNEL", "STATE", "ABOUT", "MEMBERS", "REVIEWS", "OPENED"],
        &rows,
    );
    Ok(())
}

/// Where every member's work stands after a review.
async fn print_reviews(client: &Client, channel: &agentdocker_core::Channel) -> Result<()> {
    let names = agent_names(client).await;
    for review in &channel.reviews {
        println!("{}  {}", format::clock(review.at), review.line());
    }
    for member in &channel.members {
        match channel.decision(member, 1) {
            agentdocker_core::Decision::Approved { approvals } => {
                println!("{}: approved ({approvals})", named(&names, member));
            }
            agentdocker_core::Decision::Blocked { by } => println!(
                "{}: blocked by {}",
                named(&names, member),
                by.iter()
                    .map(|b| named(&names, b))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            agentdocker_core::Decision::Pending { approvals, needed } => {
                if approvals > 0 || channel.reviews.iter().any(|r| &r.of == member) {
                    println!(
                        "{}: {approvals} of {needed} approvals",
                        named(&names, member)
                    );
                }
            }
        }
    }
    Ok(())
}

/// Agent names by id, for rendering; ids stand in when the daemon cannot say.
async fn agent_names(client: &Client) -> BTreeMap<String, String> {
    match client
        .call(&Request::List {
            all: true,
            project: None,
            labels: BTreeMap::new(),
        })
        .await
    {
        Ok(Response::Agents { agents, .. }) => agents
            .into_iter()
            .map(|a| (a.id.to_string(), a.spec.name))
            .collect(),
        _ => BTreeMap::new(),
    }
}

fn named(names: &BTreeMap<String, String>, id: &agentdocker_core::AgentId) -> String {
    names
        .get(id.as_str())
        .cloned()
        .unwrap_or_else(|| id.short().to_owned())
}

/// Launch the GUI from the same loaded release before trying installed apps.
/// Starting its bundle executable directly preserves the selected daemon socket.
fn desktop_app() -> Option<PathBuf> {
    let executable = agentdocker_host::procinfo::executable_path().ok();
    let applications: Vec<_> = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Applications"))
        .into_iter()
        .chain(std::iter::once(PathBuf::from("/Applications")))
        .collect();
    let search_path: Vec<_> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    desktop_app_from(executable.as_deref(), &applications, &search_path)
}

fn desktop_app_from(
    executable: Option<&std::path::Path>,
    applications: &[PathBuf],
    search_path: &[PathBuf],
) -> Option<PathBuf> {
    let binary = format!("agentdocker-ui{}", std::env::consts::EXE_SUFFIX);
    if let Some(sibling) = executable
        .and_then(|exe| exe.parent())
        .map(|dir| dir.join(&binary))
        .filter(|sibling| sibling.is_file())
    {
        return Some(sibling);
    }
    if cfg!(target_os = "macos") {
        for root in applications {
            for inner in [
                "AgentDocker.app/Contents/MacOS/agentdocker-ui",
                "AgentDocker.app/Contents/MacOS/AgentDocker",
            ] {
                let candidate = root.join(inner);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    search_path
        .iter()
        .map(|dir| dir.join(&binary))
        .find(|candidate| candidate.is_file())
}

/// Print a view, and say what it is when that is not obvious. The note
/// goes to stderr so a piped view is only the text.
fn show(view: &rtk::View) {
    print!("{}", view.text());
    if !view.text().ends_with('\n') {
        println!();
    }
    if let Some(note) = view.note() {
        eprintln!("{note}");
    }
}

/// The HOOKS column: `outdated (…)` with the events an earlier version's
/// set lacks, else the wiring's word.
fn hooks_column(runtime: &agentdocker_core::RuntimeInfo) -> String {
    if runtime.hooks_outdated() {
        format!("outdated ({})", runtime.hooks_missing.join(", "))
    } else {
        runtime.hooks.symbol().to_owned()
    }
}

/// Deduplicated unfinished-setup lines printed under `agentdocker runtimes`,
/// grouping runtimes that share the same receipt ID.
fn unfinished_setup_lines(runtimes: &[agentdocker_core::RuntimeInfo]) -> Vec<String> {
    let mut grouped: Vec<(&agentdocker_core::setup::UnfinishedSetup, Vec<&str>)> = Vec::new();
    for runtime in runtimes {
        let Some(unfinished) = runtime.unfinished_setup.as_ref() else {
            continue;
        };
        if let Some((_, labels)) = grouped
            .iter_mut()
            .find(|(existing, _)| existing.id == unfinished.id)
        {
            labels.push(runtime.label.as_str());
        } else {
            grouped.push((unfinished, vec![runtime.label.as_str()]));
        }
    }
    grouped
        .into_iter()
        .map(|(unfinished, labels)| {
            format!(
                "Unfinished setup ({}): {}",
                labels.join(", "),
                unfinished.summary_line()
            )
        })
        .collect()
}

fn print_runtimes(runtimes: &[agentdocker_core::RuntimeInfo], shell_message: &str) {
    let mut sorted: Vec<&agentdocker_core::RuntimeInfo> = runtimes.iter().collect();
    sorted.sort_by_key(|r| (!r.installed(), r.support_tier));
    let rows: Vec<Vec<String>> = sorted
        .iter()
        .map(|r| {
            // An extension is an app of the browser's: "Claude in Chrome 1.0.93".
            let apps = r
                .apps
                .iter()
                .map(|a| match &a.version {
                    Some(v) => format!("{} {v}", a.label),
                    None => a.label.clone(),
                })
                .chain(r.extensions.iter().map(format::extension))
                .collect::<Vec<_>>()
                .join(", ");
            vec![
                r.name.clone(),
                r.vendor.clone(),
                r.support_column(),
                r.cli
                    .as_ref()
                    .map(|c| c.display().to_string())
                    .unwrap_or_else(|| "-".to_owned()),
                r.version.clone().unwrap_or_else(|| "-".to_owned()),
                if apps.is_empty() {
                    "-".to_owned()
                } else {
                    apps
                },
                r.mcp.symbol().to_owned(),
                // Hooks an earlier version installed are outdated and say
                // which events they lack, so a release that began to
                // require an event reads as that event, not as never
                // having been set up.
                hooks_column(r),
                r.running.to_string(),
            ]
        })
        .collect();
    // The last column counts this runtime's processes that no registered
    // agent claims — what `discover` would list — not its sessions, which
    // `ps` shows; the heading says which.
    format::table(
        &[
            "RUNTIME",
            "VENDOR",
            "SUPPORT",
            "CLI",
            "VERSION",
            "APP",
            "MCP",
            "HOOKS",
            "UNREGISTERED",
        ],
        &rows,
    );
    for runtime in runtimes
        .iter()
        .filter(|r| r.installed() && r.hooks_outdated())
    {
        println!(
            "\n{} hooks are outdated: an earlier version installed them without {}. `{}` adds them.",
            runtime.label,
            runtime.hooks_missing.join(", "),
            runtime.hooks_fix()
        );
    }
    for line in unfinished_setup_lines(runtimes) {
        println!("\n{line}");
    }
    if runtimes
        .iter()
        .any(|r| r.installed() && (r.mcp.needs_review() || r.hooks.needs_review()))
    {
        println!(
            "\n`agentdocker setup --preview` reviews missing or unverified integrations; `agentdocker setup --health` explains connection issues."
        );
    }
    // What the inventory could not read is said, not left as absence.
    for runtime in runtimes.iter().filter(|r| !r.incomplete.is_empty()) {
        println!(
            "\n{} inventory incomplete:\n  {}",
            runtime.label,
            runtime.incomplete.join("\n  ")
        );
    }
    println!("\n{shell_message}");
    let in_browser: Vec<&str> = runtimes
        .iter()
        .filter(|r| r.in_browser() && r.installed())
        .map(|r| r.label.as_str())
        .collect();
    if !in_browser.is_empty() {
        println!("\n{}", format::in_browser_note(&in_browser));
    }
}

fn print_processes(processes: &[DiscoveredProcess]) {
    // The column only appears when something is in a multiplexer, so the
    // usual listing stays as narrow as it was.
    let anywhere = processes.iter().any(|p| p.session.is_some());
    let rows: Vec<Vec<String>> = processes
        .iter()
        .map(|p| {
            let mut command: String = p.command.chars().take(60).collect();
            if p.command.chars().count() > 60 {
                command.push('…');
            }
            let mut row = vec![
                p.pid.to_string(),
                p.runtime.clone(),
                p.project
                    .as_ref()
                    .map(ProjectRef::name)
                    .unwrap_or_else(|| "-".to_owned()),
                p.cwd
                    .as_ref()
                    .map(|c| c.display().to_string())
                    .unwrap_or_else(|| "-".to_owned()),
                p.started_at
                    .map(format::ago)
                    .unwrap_or_else(|| "-".to_owned()),
            ];
            if anywhere {
                row.push(
                    p.session
                        .as_ref()
                        .map(Session::describe)
                        .unwrap_or_else(|| "-".to_owned()),
                );
            }
            row.push(command);
            row
        })
        .collect();
    let mut headers = vec!["PID", "RUNTIME", "PROJECT", "CWD", "STARTED"];
    if anywhere {
        headers.push("LIVES IN");
    }
    headers.push("COMMAND");
    format::table(&headers, &rows);
}

fn print_leases(leases: &[Lease]) {
    let rows: Vec<Vec<String>> = leases
        .iter()
        .map(|l| {
            vec![
                l.id.to_string(),
                format::resource(&l.resource),
                l.holder.short().to_owned(),
                l.mode.to_string(),
                format::until(l.expires_at),
                l.note.clone().unwrap_or_default(),
            ]
        })
        .collect();
    format::table(
        &["LEASE ID", "RESOURCE", "HOLDER", "MODE", "EXPIRES", "NOTE"],
        &rows,
    );
}

/// Turn a user-supplied resource into a canonical key. Bare or `path:`
/// values that exist on disk are made absolute so two agents naming the
/// same file differently still collide.
pub(crate) fn resource_key(raw: &str) -> String {
    let value = match raw.split_once(':') {
        Some(("path", value)) => value,
        Some(_) => return raw.to_owned(),
        None => raw,
    };
    format!("path:{}", absolute_path(value))
}

/// Absolute, with as much of it canonical as exists: the host resolves a
/// relative path against the working directory itself.
fn absolute_path(raw: &str) -> String {
    agentdocker_host::project::canonical(Path::new(raw))
        .to_string_lossy()
        .into_owned()
}

fn parse_pairs(pairs: &[String]) -> Result<BTreeMap<String, String>> {
    pairs
        .iter()
        .map(|pair| {
            pair.split_once('=')
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .with_context(|| format!("expected KEY=VALUE, got `{pair}`"))
        })
        .collect()
}

/// One block per path: the path, then each checkout that changed it with
/// who did it there, how often, and how recently.
async fn print_overlaps(client: &Client, overlaps: &[agentdocker_core::Overlap]) -> Result<()> {
    if overlaps.is_empty() {
        println!("no path was changed in more than one checkout");
        return Ok(());
    }
    let names: BTreeMap<String, String> = match client
        .call(&Request::List {
            all: true,
            project: None,
            labels: BTreeMap::new(),
        })
        .await
    {
        Ok(Response::Agents { agents, .. }) => agents
            .into_iter()
            .map(|a| (a.id.to_string(), a.spec.name))
            .collect(),
        _ => BTreeMap::new(),
    };
    let now = chrono::Utc::now();
    for overlap in overlaps {
        println!("{}", overlap.path.display());
        for party in &overlap.parties {
            let who = if party.agents.is_empty() {
                "external".to_owned()
            } else {
                party
                    .agents
                    .iter()
                    .map(|a| {
                        names
                            .get(a.as_str())
                            .cloned()
                            .unwrap_or_else(|| a.short().to_owned())
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let head = party
                .head
                .as_deref()
                .map(|h| format!("@{}", h.chars().take(7).collect::<String>()))
                .unwrap_or_default();
            let kind = if party.worktree.is_some() {
                "worktree"
            } else {
                "checkout"
            };
            println!(
                "    {} {}{}  {who} ×{}  {}",
                kind,
                party.checkout.display(),
                head,
                party.changes,
                agentdocker_core::journal::ago(now, party.last_at)
            );
        }
    }
    Ok(())
}

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn read_import(reader: impl std::io::Read) -> Result<String> {
    use std::io::Read;
    let limit = agentdocker_core::handoff::IMPORT_BYTES;
    let mut raw = String::new();
    reader.take((limit + 1) as u64).read_to_string(&mut raw)?;
    if raw.len() > limit {
        bail!("handoff import exceeds the 8 MiB serialized limit");
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    /// A container refused at a dead end says so in `ps` where its status
    /// alone would say `created`; once stopping or seen to run, the status
    /// speaks again.
    /// `ps` adds whether an ended run comes back: the daemon's view in its
    /// words, else a policy a stop cleared while it is still cleared; a
    /// live record never. `inspect` keeps every key of the record and adds
    /// `restart`: the view, null where none applies, and nothing at all
    /// where the daemon could not say.
    #[test]
    fn ps_and_inspect_say_whether_an_ended_run_comes_back() {
        use super::{AgentRecord, AgentSpec, inspect_json, status_cell};
        use agentdocker_core::restart::RestartView;
        use agentdocker_core::{AgentStatus, RestartPolicy};
        use std::collections::BTreeMap;
        let now = chrono::Utc::now();
        let mut record = AgentRecord::new(AgentSpec::default(), true, now);
        record.end_run(AgentStatus::Exited { code: Some(1) }, None);
        let scheduled = RestartView::Scheduled {
            attempt: 2,
            of: Some(3),
            at: Some(now + chrono::Duration::seconds(4)),
        };
        assert_eq!(
            status_cell(&record, now, Some(&scheduled)),
            "exited (1) · restart 2 of 3 in 4s"
        );
        let spent = RestartView::GivenUp {
            attempts: 3,
            policy: RestartPolicy::OnFailure { max: 3 },
        };
        assert_eq!(
            status_cell(&record, now, Some(&spent)),
            "exited (1) · gave up restarting (on-failure:3, 3 restarts)"
        );
        record.restart_before_stop = Some(RestartPolicy::OnFailure { max: 3 });
        assert_eq!(
            status_cell(&record, now, None),
            "exited (1) · restart cleared by a stop (was on-failure:3)"
        );
        record.spec.restart = RestartPolicy::Always;
        assert_eq!(
            status_cell(&record, now, None),
            "exited (1)",
            "history, unsaid"
        );
        let mut live = record.clone();
        live.status = AgentStatus::Running;
        assert_eq!(status_cell(&live, now, Some(&scheduled)), "running");

        use agentdocker_core::restart::{Known, Outlook, RunEvidence};
        let plain = serde_json::to_value(&record).unwrap();
        assert_eq!(
            inspect_json(&record, Known::Unknown).unwrap(),
            plain,
            "unknown: no key"
        );
        let none = inspect_json(&record, Known::Known(None)).unwrap();
        assert_eq!(none["restart"], serde_json::Value::Null);
        let said = inspect_json(&record, Known::Known(Some(scheduled))).unwrap();
        assert_eq!(said["restart"]["state"], "scheduled");
        for (key, value) in plain.as_object().unwrap() {
            assert_eq!(&said[key], value, "{key} kept");
        }
        // ps joins by run: an answer read against another run of the
        // record (a failed spawn between the reads) shows nothing, and so
        // does no answer.
        let mut outlooks = BTreeMap::new();
        assert_eq!(super::restart_known(&outlooks, &record), None);
        let mut later = record.clone();
        later.restarts += 1;
        outlooks.insert(
            record.id.clone(),
            Outlook {
                run: RunEvidence::of(&later),
                view: Some(spent),
            },
        );
        assert_eq!(super::restart_known(&outlooks, &record), None);
        assert_eq!(super::restart_known(&outlooks, &later), Some(spent));
    }

    /// `ps` says how a run ended where the daemon saw it, and its status
    /// otherwise: never a signal it did not see, never a failure's reason
    /// lost, never an old ending on a live record.
    #[test]
    fn ps_says_how_a_run_ended_where_it_was_seen() {
        use super::{AgentRecord, AgentSpec, status_cell};
        use agentdocker_core::{AgentStatus, RunEnd};
        let now = chrono::Utc::now();
        let mut record = AgentRecord::new(AgentSpec::default(), true, now);
        record.end_run(AgentStatus::Exited { code: None }, None);
        assert_eq!(status_cell(&record, now, None), "exited (code unknown)");
        for (ending, words) in [
            (RunEnd::Signal { signal: 15 }, "ended by signal 15"),
            (RunEnd::FoundGone, "ended, found gone"),
            (RunEnd::NeverStarted, "never started"),
            (RunEnd::Deregistered, "deregistered"),
            (RunEnd::Unknown, "exited (code unknown)"),
        ] {
            record.end_run(AgentStatus::Exited { code: None }, Some(ending));
            assert_eq!(status_cell(&record, now, None), words);
        }
        record.end_run(
            AgentStatus::Failed {
                reason: "it could not be executed".into(),
            },
            Some(RunEnd::NeverStarted),
        );
        assert_eq!(
            status_cell(&record, now, None),
            "failed: it could not be executed"
        );
        record.status = AgentStatus::Running;
        record.ending = Some(RunEnd::Signal { signal: 9 });
        assert_eq!(status_cell(&record, now, None), "running");
    }

    #[test]
    fn ps_says_a_containers_dead_end_in_place_of_created() {
        use super::{AgentRecord, AgentSpec, status_cell};
        use agentdocker_core::container::{ContainerDeadEnd, ContainerIntent, ManagedContainer};
        let now = chrono::Utc::now();
        let mut record = AgentRecord::new(AgentSpec::default(), true, now);
        record.container = Some(ManagedContainer {
            inputs: None,
            build: "build".into(),
            engine: agentdocker_core::ContainerEngine::Docker,
            connection: None,
            image_id: "sha256:image".into(),
            name: "agent-container".into(),
            owner: "owner-label".into(),
            id: Some("engine-id".into()),
            intent: ContainerIntent::Run,
            start_attempted: true,
            create_attempted: true,
            last_error: Some("an earlier failure".into()),
            options: Default::default(),
            workspace: None,
            deadline: None,
            dead_end: None,
        });
        assert_eq!(status_cell(&record, now, None), "created");
        for (dead_end, words) in [
            (
                ContainerDeadEnd::StartUnknown,
                "start unknown: stop it before retrying",
            ),
            (
                ContainerDeadEnd::PrepareAbandoned,
                "preparation unfinished: stop it before retrying",
            ),
            (
                ContainerDeadEnd::Unknown,
                "launch blocked: stop it before retrying",
            ),
        ] {
            record.container.as_mut().unwrap().dead_end = Some(dead_end);
            assert_eq!(status_cell(&record, now, None), words);
        }
        let mut stopping = record.clone();
        stopping.container.as_mut().unwrap().intent = ContainerIntent::Stop;
        stopping.mark_stopping();
        assert_eq!(status_cell(&stopping, now, None), "stopping");
        record.status = agentdocker_core::AgentStatus::Running;
        assert_eq!(status_cell(&record, now, None), "running");
    }

    /// A claim's first ask carries the whole wait it was given, whatever
    /// time has already passed; only a later ask carries what is left,
    /// and never more than that.
    #[test]
    fn a_claims_first_ask_carries_its_whole_wait() {
        use std::time::Duration;
        let spent = Duration::from_micros(1);
        for wait in [1, 2, 600] {
            assert_eq!(
                claim_wait_secs(Duration::from_secs(wait), spent, true),
                wait
            );
        }
        assert_eq!(claim_wait_secs(Duration::from_secs(0), spent, true), 0);
        // Later asks: what is left, rounded down, and nothing once spent.
        let wait = Duration::from_secs(10);
        assert_eq!(
            claim_wait_secs(wait, Duration::from_millis(2_100), false),
            7
        );
        assert_eq!(
            claim_wait_secs(wait, Duration::from_millis(9_600), false),
            0
        );
        assert_eq!(claim_wait_secs(wait, Duration::from_secs(11), false), 0);
    }

    /// A task link names its card by id or by the key a person reads on
    /// the board; a key is told from an id by its dash, and is kept as
    /// written until the card's id is looked up.
    #[test]
    fn a_task_link_may_name_its_card_by_key() {
        let key = parse_link("task:AD-12").unwrap();
        assert_eq!(
            (key.kind, key.target.as_str()),
            (agentdocker_core::LinkKind::Task, "AD-12")
        );
        assert!(card_key("AD-12") && card_key("WEB-APP-7"));
        // An id, or its prefix, is checked as before and is no key.
        let id = parse_link("task:5fd54785dd77").unwrap();
        assert_eq!(id.target, "5fd54785dd77");
        for not_a_key in ["5fd54785dd77", "AD-", "-12", "AD-1x", "AD 12"] {
            assert!(!card_key(not_a_key), "{not_a_key}");
        }
        assert!(parse_link("task:zz").is_err(), "neither an id nor a key");
        assert!(parse_link("task:AD-1x").is_err());
        // Other kinds are untouched.
        assert!(parse_link("pr:#12").is_ok() && parse_link("pr:AD-12").is_err());
    }

    /// `release` takes the resource `claim` took as well as a lease's id.
    #[test]
    fn release_tells_a_resource_from_a_lease_id() {
        for resource in [
            "task:local-cargo-campaign",
            "path:/work/src",
            "src/main.rs",
            "branch:main",
            "notes",
        ] {
            assert!(names_a_resource(resource), "{resource}");
        }
        // A word of hex digits alone is a lease id, also where it could
        // name a file; the file is said with a path's own marks.
        for id in ["7106a6106c95", "557b785683e8", "abc", "deadbeef"] {
            assert!(!names_a_resource(id), "{id}");
        }
        for file in ["./abc", "path:abc", "deadbeef.rs"] {
            assert!(names_a_resource(file), "{file}");
        }
    }

    /// The remedy fits the cause: a memory too long by itself is to be
    /// shortened, and no older memory is blamed for it; one that is
    /// crowded out is told how full a session's start is.
    #[test]
    fn the_no_room_notice_tells_too_long_from_crowded() {
        use agentdocker_core::memory::NoRoom;
        let alone = no_room_said(&NoRoom {
            budget: 2000,
            told: 0,
            used: 0,
            left_out: 1,
            alone: true,
        });
        assert!(alone.contains("too long to be told in full"), "{alone}");
        assert!(alone.contains("Supersede it with a shorter one"), "{alone}");
        assert!(!alone.contains("longer one"), "{alone}");
        let crowded = no_room_said(&NoRoom {
            budget: 2000,
            told: 2,
            used: 1900,
            left_out: 1,
            alone: false,
        });
        assert!(
            crowded.contains("beside the 2 standing memories it tells in full (1900 characters)"),
            "{crowded}"
        );
        assert!(
            crowded.contains("1 standing memory is now told by first words only"),
            "{crowded}"
        );
        assert!(crowded.contains("memory profile --session"), "{crowded}");
        // Nothing told in full and nothing too long: naming one took the
        // room of another, and the words still read.
        let both = no_room_said(&NoRoom {
            budget: 2000,
            told: 0,
            used: 0,
            left_out: 2,
            alone: false,
        });
        assert!(
            both.contains("beside the 0 standing memories it tells in full (0 characters); 2 standing memories are now told"),
            "{both}"
        );
    }

    /// The runtimes table calls an earlier version's hook set outdated and
    /// names what it lacks; hooks never set up stay `no`.
    #[test]
    fn the_hooks_column_says_outdated_with_the_missing_events() {
        use agentdocker_core::runtime::Wiring;
        let (support_tier, missing_capabilities) =
            agentdocker_core::runtime::support_of("claude-code");
        let mut runtime = agentdocker_core::RuntimeInfo {
            name: "claude-code".into(),
            vendor: "Anthropic".into(),
            label: "Claude Code".into(),
            cli: None,
            version: None,
            apps: vec![],
            extensions: vec![],
            incomplete: vec![],
            config_dir: None,
            mcp: Wiring::Wired,
            hooks: Wiring::Missing,
            shell: Wiring::Unsupported,
            hooks_missing: vec!["PermissionRequest".into(), "CwdChanged".into()],
            running: 0,
            support_tier,
            missing_capabilities,
            unfinished_setup: None,
        };
        assert_eq!(
            super::hooks_column(&runtime),
            "outdated (PermissionRequest, CwdChanged)"
        );
        runtime.hooks_missing = agentdocker_core::runtime::hook_events("claude-code")
            .iter()
            .map(|(event, _)| (*event).to_owned())
            .collect();
        assert_eq!(super::hooks_column(&runtime), "no");
        runtime.hooks = Wiring::Wired;
        runtime.hooks_missing.clear();
        assert_eq!(super::hooks_column(&runtime), "yes");
    }

    #[test]
    fn unfinished_setup_lines_deduplicates_receipts_and_names_write_state() {
        use agentdocker_core::runtime::Wiring;
        use agentdocker_core::setup::{Phase, UnfinishedSetup, WriteState};

        let shared_refusal = UnfinishedSetup {
            id: "11111111-1111-4111-8111-111111111111".into(),
            phase: Phase::Refused,
            write_state: WriteState::NeverWritten,
            reason: Some("Claude Code MCP configuration needs review".into()),
            next_command: Some("agentdocker setup claude-code --health".into()),
        };
        let applying = UnfinishedSetup {
            id: "22222222-2222-4222-8222-222222222222".into(),
            phase: Phase::Applying,
            write_state: WriteState::PartlyWritten,
            reason: Some("interrupted mid-write".into()),
            next_command: Some(
                "agentdocker setup --apply 22222222-2222-4222-8222-222222222222".into(),
            ),
        };
        let mk = |name: &str, label: &str, unfinished: Option<UnfinishedSetup>| {
            let (support_tier, missing_capabilities) = agentdocker_core::runtime::support_of(name);
            agentdocker_core::RuntimeInfo {
                name: name.into(),
                vendor: "fixture".into(),
                label: label.into(),
                cli: Some(format!("/bin/{name}").into()),
                mcp: Wiring::Missing,
                hooks: Wiring::Missing,
                support_tier,
                missing_capabilities,
                unfinished_setup: unfinished,
                ..Default::default()
            }
        };
        let lines = super::unfinished_setup_lines(&[
            mk("claude-code", "Claude Code", Some(shared_refusal.clone())),
            mk("codex", "Codex", Some(shared_refusal)),
            mk("cursor", "Cursor", Some(applying)),
        ]);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains("Claude Code, Codex")
                && lines[0].contains("never written")
                && lines[0].contains("agentdocker setup claude-code --health"),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].contains("Cursor")
                && lines[1].contains("partly written")
                && lines[1]
                    .contains("agentdocker setup --apply 22222222-2222-4222-8222-222222222222")
                && lines[1]
                    .contains("agentdocker setup --undo 22222222-2222-4222-8222-222222222222"),
            "{}",
            lines[1]
        );
    }

    /// Parse as the binary would, on a thread with room: clap's derived
    /// parser for this many commands wants more stack than a test thread
    /// has (a main thread has four times as much), and the overflow
    /// shows up as an abort in whichever test parses first. Taken from
    /// d910a90 on claude/roles (#186), where CI first hit it.
    fn parse_cli<const N: usize>(args: [&'static str; N]) -> Result<super::Cli, clap::Error> {
        use clap::Parser;
        std::thread::Builder::new()
            .stack_size(super::MAIN_STACK)
            .spawn(move || super::Cli::try_parse_from(args))
            .expect("a parsing thread")
            .join()
            .expect("parsing does not panic")
    }

    /// `desktop update --check` only looks and `--apply` installs: asked
    /// for both, the command is refused. It used to look, and say
    /// nothing of the install it had been asked for and did not make.
    #[test]
    fn a_desktop_update_cannot_both_check_and_apply() {
        let refused = parse_cli(["agentdocker", "desktop", "update", "--check", "--apply"]);
        let error = refused.err().expect("both flags are refused");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        for alone in ["--check", "--apply"] {
            assert!(parse_cli(["agentdocker", "desktop", "update", alone]).is_ok());
        }
        assert!(parse_cli(["agentdocker", "desktop", "update"]).is_ok());
    }

    /// `plan edit --body` takes the revision the new text was written
    /// from; a change of title or status takes none.
    #[test]
    fn a_plan_edit_names_the_revision_it_read() {
        let revision_of = |parsed: super::Cli| match parsed.command.expect("command") {
            super::Command::Plan(args) => match args.action {
                super::PlanAction::Edit { revision, body, .. } => (revision, body.is_some()),
                _ => panic!("not plan edit"),
            },
            _ => panic!("not plan"),
        };
        let parsed = parse_cli([
            "agentdocker",
            "plan",
            "edit",
            "abc123def456",
            "--body",
            "plan.md",
            "--revision",
            "7",
        ]);
        assert_eq!(revision_of(parsed.unwrap()), (Some(7), true));
        let parsed = parse_cli([
            "agentdocker",
            "plan",
            "edit",
            "abc123def456",
            "--status",
            "done",
        ]);
        assert_eq!(revision_of(parsed.unwrap()), (None, false));
    }

    /// `worktree-create` needs a branch and no path: the daemon then puts
    /// the checkout in the project's worktrees folder. A path is still
    /// taken when given.
    #[test]
    fn a_worktree_is_created_with_or_without_a_path() {
        let path_of = |parsed: super::Cli| match parsed.command.expect("command") {
            super::Command::WorktreeCreate { path, branch, .. } => {
                assert_eq!(branch, "agent/fix");
                path
            }
            _ => panic!("not worktree-create"),
        };
        let line = ["agentdocker", "worktree-create", "--as", "agent-1"];
        let parsed = parse_cli([line[0], line[1], line[2], line[3], "--branch", "agent/fix"]);
        assert_eq!(path_of(parsed.unwrap()), None);
        let parsed = parse_cli([
            line[0],
            line[1],
            line[2],
            line[3],
            "--branch",
            "agent/fix",
            "../fix",
        ]);
        assert_eq!(path_of(parsed.unwrap()), Some("../fix".to_owned()));
        assert!(
            parse_cli([line[0], line[1], line[2], line[3]]).is_err(),
            "a branch is always named"
        );
    }

    /// `roles set --tools a,b` names a role's tools, each one the MCP
    /// server offers; `--all-tools` lifts the limit and cannot be asked for
    /// with `--tools`; `roles add` takes `--tools` too.
    #[test]
    fn a_roles_tools_are_named_or_lifted_on_the_command_line() {
        let parsed = parse_cli([
            "agentdocker",
            "roles",
            "set",
            "reviewer",
            "--tools",
            "review_gate,get_task",
        ])
        .unwrap();
        let Some(Command::Roles {
            action: Some(RolesAction::Set {
                tools, all_tools, ..
            }),
            ..
        }) = parsed.command
        else {
            panic!("expected roles set")
        };
        assert!(!all_tools);
        assert_eq!(
            super::role_tools(tools, all_tools).unwrap(),
            Some(vec!["review_gate".to_owned(), "get_task".to_owned()])
        );

        let parsed = parse_cli(["agentdocker", "roles", "set", "reviewer", "--all-tools"]).unwrap();
        let Some(Command::Roles {
            action: Some(RolesAction::Set {
                tools, all_tools, ..
            }),
            ..
        }) = parsed.command
        else {
            panic!("expected roles set")
        };
        assert_eq!(
            super::role_tools(tools, all_tools).unwrap(),
            Some(Vec::new())
        );

        let error = parse_cli([
            "agentdocker",
            "roles",
            "set",
            "reviewer",
            "--all-tools",
            "--tools",
            "claim",
        ])
        .err()
        .expect("both cannot be asked for");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);

        let parsed =
            parse_cli(["agentdocker", "roles", "add", "Docs", "--tools", "put_file"]).unwrap();
        let Some(Command::Roles {
            action: Some(RolesAction::Add { tools, .. }),
            ..
        }) = parsed.command
        else {
            panic!("expected roles add")
        };
        assert_eq!(tools, Some(vec!["put_file".to_owned()]));

        assert_eq!(super::role_tools(None, false).unwrap(), None, "unchanged");
        let unknown = super::role_tools(Some(vec!["no_such_tool".into()]), false).unwrap_err();
        assert!(
            unknown
                .to_string()
                .contains("no MCP tool is called no_such_tool")
        );
        assert!(super::role_tools(Some(vec![String::new()]), false).is_err());
    }

    #[test]
    fn a_moment_past_is_a_time_a_date_or_a_span_ago() {
        let now = chrono::Utc::now();
        let ago = parse_past("3d").unwrap();
        assert!(
            ago < now - chrono::Duration::days(2)
                && ago >= now - chrono::Duration::days(3) - chrono::Duration::seconds(5)
        );
        assert_eq!(
            parse_past("2026-03-04").unwrap(),
            "2026-03-04T00:00:00Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        );
        assert_eq!(
            parse_past("2026-03-04T05:06:07Z").unwrap().to_rfc3339(),
            "2026-03-04T05:06:07+00:00"
        );
        assert!(parse_past("soon").is_err());
    }

    #[test]
    fn a_moment_is_a_time_or_a_span_from_now() {
        let now = chrono::Utc::now();
        let week = parse_when("7d").unwrap();
        assert!(
            week > now + chrono::Duration::days(6)
                && week <= chrono::Utc::now() + chrono::Duration::days(7)
        );
        assert!(parse_when("90m").unwrap() > now + chrono::Duration::minutes(89));
        assert_eq!(
            parse_when("2031-01-02T03:04:05+01:00").unwrap(),
            "2031-01-02T02:04:05Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        );
        for refused in [
            "",
            "d",
            "0d",
            "-3h",
            "5y",
            "soon",
            "99999999999999w",
            "é",
            "7日",
            "3hé",
        ] {
            assert!(parse_when(refused).is_err(), "{refused:?}");
        }
    }

    /// A standby's bound is a span of seconds, minutes or hours, at most
    /// 24h, or `off`.
    #[test]
    fn a_standby_is_a_short_span_or_off() {
        assert_eq!(parse_standby("30m"), Ok(1800));
        assert_eq!(parse_standby("90s"), Ok(90));
        assert_eq!(parse_standby("OFF"), Ok(0));
        assert_eq!(parse_standby("59m"), Ok(3540));
        assert_eq!(parse_standby("8h"), Ok(28800));
        // `agentdocker agy` listens for the launch's span unless told.
        assert_eq!(
            parse_standby(agy::STANDBY_DEFAULT),
            Ok(agentdocker_core::agent::STANDBY_LAUNCH_SECS)
        );
        assert_eq!(parse_standby("24h"), Ok(86400));
        for bad in ["25h", "0m", "5d", "m", "", "-5m", "86401s"] {
            assert!(parse_standby(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn pause_list_rejects_an_ignored_project_selector() {
        for selector in [".", "another-project"] {
            let error = parse_cli(["agentdocker", "pause", "--list", "--project", selector])
                .err()
                .expect("conflicting selector must fail before connecting");
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
        assert!(parse_cli(["agentdocker", "pause", "--list"]).is_ok());
    }

    /// `history --read` moves the cursor of whoever runs it: an agent's
    /// shell names itself through AGENTDOCKER_AGENT_ID, so its read never
    /// acknowledges the person's rows.
    #[test]
    fn history_read_is_scoped_to_the_agent_running_it() {
        let parsed = parse_cli([
            "agentdocker",
            "history",
            "dm:a:b",
            "--read",
            "--as",
            "agent-a",
        ])
        .unwrap();
        let Some(Command::History { read, agent, .. }) = parsed.command else {
            panic!("expected history")
        };
        assert!(read);
        assert_eq!(agent.as_deref(), Some("agent-a"));
        // Without --as or the environment, the person reads.
        let parsed = parse_cli(["agentdocker", "history", "dm:a:b", "--read"]).unwrap();
        let Some(Command::History { agent, .. }) = parsed.command else {
            panic!("expected history")
        };
        // The test process may itself run inside an agent's shell.
        assert_eq!(agent, std::env::var("AGENTDOCKER_AGENT_ID").ok());
    }

    #[test]
    fn reconnect_and_codex_input_resume_flags_parse() {
        let parsed = parse_cli([
            "agentdocker",
            "reconnect",
            "neon",
            "--detach",
            "--claude",
            "/opt/claude",
            "--codex",
            "/opt/codex",
            "--agy",
            "/opt/agy",
        ])
        .unwrap();
        let Some(Command::Reconnect(args)) = parsed.command else {
            panic!("expected reconnect")
        };
        let ReconnectArgs {
            agent,
            detach,
            claude,
            codex,
            agy,
        } = *args;
        assert_eq!(agent, "neon");
        assert!(detach);
        assert_eq!(claude.as_deref(), Some(Path::new("/opt/claude")));
        assert_eq!(codex.as_deref(), Some(Path::new("/opt/codex")));
        assert_eq!(agy.as_deref(), Some(Path::new("/opt/agy")));

        let codex_in = parse_cli([
            "agentdocker",
            "codex-input",
            "--resume",
            "12345678-1234-4123-8123-123456789abc",
            "--",
            "/opt/codex",
            "-c",
            "approval_policy=\"never\"",
        ])
        .unwrap();
        assert!(matches!(codex_in.command, Some(Command::CodexInput(_))));
    }

    #[test]
    fn guided_start_bare_role_and_standby_parse_as_designed() {
        let bare = parse_cli(["agentdocker"]).unwrap();
        assert!(bare.command.is_none());

        let start = parse_cli([
            "agentdocker",
            "start",
            "--tool",
            "claude-code",
            "--no-guide",
            "--",
            "--model",
            "chosen-model",
        ])
        .unwrap();
        let Some(Command::Start(args)) = start.command else {
            panic!("expected start");
        };
        assert_eq!(args.tool.as_deref(), Some("claude-code"));
        assert!(args.no_guide);
        assert_eq!(args.arguments, ["--model", "chosen-model"]);

        let role_zero = parse_cli(["agentdocker", "role"]).unwrap();
        let Some(Command::Role(role_args)) = role_zero.command else {
            panic!("expected role");
        };
        assert!(role_args.roles.is_empty());

        let standby_zero = parse_cli(["agentdocker", "standby"]).unwrap();
        let Some(Command::Standby { agent, bound, .. }) = standby_zero.command else {
            panic!("expected standby");
        };
        assert!(agent.is_none());
        assert!(bound.is_none());

        let from_shell = parse_cli([
            "agentdocker",
            "start",
            "--from-shell",
            "claude-code",
            "--",
            "--model",
            "chosen-model",
        ])
        .unwrap();
        let Some(Command::Start(shell_args)) = from_shell.command else {
            panic!("expected start --from-shell");
        };
        assert_eq!(shell_args.from_shell.as_deref(), Some("claude-code"));
        assert_eq!(shell_args.arguments, ["--model", "chosen-model"]);

        let unmute = parse_cli(["agentdocker", "start", "--unmute"]).unwrap();
        let Some(Command::Start(unmute_args)) = unmute.command else {
            panic!("expected start --unmute");
        };
        assert!(unmute_args.unmute);
    }

    #[test]
    fn claude_channel_is_a_native_launch_option_and_preserves_provider_arguments() {
        let parsed = parse_cli([
            "agentdocker",
            "run",
            "--claude-channel",
            "--runtime",
            "claude-code",
            "--tty",
            "--",
            "claude",
            "--model",
            "chosen-model",
        ])
        .unwrap();
        let Some(Command::Run(args)) = parsed.command else {
            panic!("expected launch")
        };
        assert!(args.claude_channel && args.tty);
        assert_eq!(args.runtime, "claude-code");
        assert_eq!(args.command, ["claude", "--model", "chosen-model"]);
        assert!(
            parse_cli([
                "agentdocker",
                "run",
                "--claude-channel",
                "--image-build",
                "image",
                "--",
                "claude",
            ])
            .is_err()
        );
    }

    #[test]
    fn desktop_launch_prefers_matching_release_over_installed_app_and_path() {
        let binary = format!("agentdocker-ui{}", std::env::consts::EXE_SUFFIX);
        let temp = tempfile::tempdir().unwrap();
        let binaries = temp.path().join("release");
        let applications = temp.path().join("Applications");
        let legacy = applications.join("AgentDocker.app/Contents/MacOS/AgentDocker");
        let fallback = temp.path().join("path");
        for dir in [&binaries, legacy.parent().unwrap(), &fallback] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for file in [binaries.join(&binary), legacy, fallback.join(&binary)] {
            std::fs::write(file, "fixture").unwrap();
        }
        assert_eq!(
            super::desktop_app_from(
                Some(&binaries.join("agentdocker")),
                &[applications],
                &[fallback]
            ),
            Some(binaries.join(&binary))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn desktop_launch_finds_current_bundle_and_supports_legacy_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Applications");
        let modern = root.join("AgentDocker.app/Contents/MacOS/agentdocker-ui");
        let legacy = root.join("AgentDocker.app/Contents/MacOS/AgentDocker");
        for file in [&modern, &legacy] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "fixture").unwrap();
        }
        assert_eq!(
            super::desktop_app_from(None, std::slice::from_ref(&root), &[]),
            Some(modern.clone())
        );
        std::fs::remove_file(modern).unwrap();
        assert_eq!(super::desktop_app_from(None, &[root], &[]), Some(legacy));
    }
    use super::*;

    #[test]
    fn import_stops_reading_at_the_shared_size_limit() {
        let input = std::io::repeat(b'x');
        assert!(
            read_import(input)
                .unwrap_err()
                .to_string()
                .contains("8 MiB")
        );
        assert_eq!(
            read_import(&b"{\"schema\":2}"[..]).unwrap(),
            "{\"schema\":2}"
        );
    }

    #[test]
    fn resource_keys_are_absolute_paths_unless_typed() {
        assert_eq!(resource_key("task:ISSUE-1"), "task:ISSUE-1");
        assert_eq!(resource_key("branch:main"), "branch:main");
        let key = resource_key("does-not-exist-yet.rs");
        assert!(key.starts_with("path:/"), "{key}");
        assert!(key.ends_with("/does-not-exist-yet.rs"), "{key}");
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            resource_key(&format!("path:{}", cwd.display())),
            format!("path:{}", cwd.canonicalize().unwrap().display())
        );
    }
}

#[cfg(test)]
mod ps_table_tests {
    use super::*;
    use agentdocker_core::restart::{Outlook, RunEvidence};
    use agentdocker_core::{AgentSpec, AgentStatus, Tone};

    fn at(clock: &str) -> chrono::DateTime<chrono::Utc> {
        clock.parse().unwrap()
    }

    fn record(id: &str, name: &str, created: &str) -> AgentRecord {
        let mut record = AgentRecord::new(
            AgentSpec {
                name: name.into(),
                runtime: "claude-code".into(),
                ..Default::default()
            },
            false,
            at(created),
        );
        record.id = id.into();
        record.status = AgentStatus::Running;
        record.pid = Some(4242);
        record
    }

    fn table(
        agents: &[AgentRecord],
        restarts: &BTreeMap<agentdocker_core::AgentId, Outlook>,
        now: &str,
        human: bool,
    ) -> AgentTable {
        agent_table(
            &Fleet {
                agents,
                unadopted: &[],
                activity: &[],
                input_sources: agents,
                aliases: &BTreeMap::new(),
                tokens: &HashMap::new(),
                restarts,
            },
            at(now),
            human,
        )
    }

    fn cell<'a>(table: &'a AgentTable, row: usize, header: &str) -> &'a str {
        let column = table.headers.iter().position(|h| *h == header).unwrap();
        &table.rows[row][column]
    }

    /// A state's words and its tone are of one state. A browser agent
    /// nothing has been heard from for longer than its presence allows is
    /// live by its record and "not connected" to a reader, and is never
    /// painted as a running one; the one beside it, heard from a minute
    /// ago, is running and reads so. Every time in the row is of the one
    /// clock the table was made at.
    #[test]
    fn a_states_words_and_tone_are_of_one_state() {
        let connector = |id: &str, name: &str, last_seen: &str| {
            let mut record = record(id, name, "2026-01-02T00:04:05Z");
            record.pid = None;
            record
                .spec
                .labels
                .insert("connector".to_owned(), "true".to_owned());
            record.last_seen = at(last_seen);
            record
        };
        let agents = [
            connector("aaaa", "gone-quiet", "2026-01-02T01:00:00Z"),
            connector("bbbb", "here", "2026-01-02T03:03:05Z"),
        ];
        assert!(agents[0].via_connector() && agents[1].via_connector());
        for human in [false, true] {
            let made = table(&agents, &BTreeMap::new(), "2026-01-02T03:04:05Z", human);
            assert_eq!(cell(&made, 0, "STATUS"), "not connected");
            assert_eq!(made.tones[0], Tone::Attention, "never a running one's");
            assert_eq!(cell(&made, 1, "STATUS"), "running");
            assert_eq!(made.tones[1], Tone::Positive);
            assert_eq!(cell(&made, 0, "CREATED"), "3h ago");
            assert_eq!(cell(&made, 1, "CREATED"), "3h ago");
        }
        // The same records an hour and a half later, by the table's clock
        // alone: the second has gone quiet too.
        let later = table(&agents, &BTreeMap::new(), "2026-01-02T04:34:05Z", true);
        assert_eq!(cell(&later, 1, "STATUS"), "not connected");
        assert_eq!(later.tones[1], Tone::Attention);
        assert_eq!(cell(&later, 1, "CREATED"), "4h ago");
    }

    /// The table and the detail under it are of one moment. A receiver
    /// heard from thirty seconds ago is receiving, and nothing is said
    /// of it underneath; the same record ninety seconds on has gone quiet
    /// in the table and in the detail alike. Worked out at two clocks,
    /// a row could say receiving above a detail that says it is not.
    #[test]
    fn the_table_and_the_detail_are_of_one_moment() {
        use agentdocker_core::input::{
            AdapterContact, AdapterKind, InputDelivery, InputReceipt, ReceivedInput,
        };
        let birth = "2026-01-02T03:00:00Z";
        let mut receiver = record("aaaa", "writer", birth);
        receiver.process_started_at = Some(at(birth));
        for adapter in [AdapterKind::Mcp, AdapterKind::Hooks] {
            receiver.adapter_contacts.insert(
                adapter,
                AdapterContact {
                    process_started_at: at(birth),
                    observed_at: at(birth),
                },
            );
        }
        receiver.input_delivery = Some(InputDelivery {
            retained: None,
            process_started_at: at(birth),
            paused: false,
            pause_reason: None,
            reported_at: at(birth),
            received: Some(ReceivedInput {
                messages: vec!["earlier-message".to_owned().into()],
                receipt: InputReceipt::ClaudeChannel,
            }),
            received_at: Some(at(birth)),
            typing_until: None,
        });
        let agents = [receiver];
        let both = |now: &str| {
            let made = table(&agents, &BTreeMap::new(), now, true);
            (
                cell(&made, 0, "INPUT").to_owned(),
                readiness_details(&agents, &made.decisions),
            )
        };
        let (input, detail) = both("2026-01-02T03:00:30Z");
        assert_eq!(input, "Receiving messages");
        assert!(detail.is_empty(), "{detail:?}");
        let (input, detail) = both("2026-01-02T03:01:30Z");
        assert_eq!(input, "Not heard from recently");
        assert_eq!(detail.len(), 1);
        assert_eq!(
            detail[0].label(),
            input,
            "the row and its detail say one thing"
        );
        // Second by second across the edge, the two never part.
        for second in 0..120 {
            let now = (at(birth) + chrono::Duration::seconds(second)).to_rfc3339();
            let (input, detail) = both(&now);
            match detail.first() {
                None => assert_eq!(input, "Receiving messages", "{second}s"),
                Some(detail) => assert_eq!(detail.label(), input, "{second}s"),
            }
        }
    }

    /// An ended agent whose restart answer was read against another run
    /// is not shown to a person as one that does not come back: the
    /// answer is not known, and that is said. A script reads what it
    /// always read, where the two are the same words.
    #[test]
    fn an_answer_for_another_run_is_not_an_answer() {
        let mut ended = record("aaaa", "writer", "2026-01-02T00:04:05Z");
        ended.status = AgentStatus::Exited { code: Some(0) };
        ended.finished_at = Some(at("2026-01-02T03:00:00Z"));
        let agents = [ended.clone()];
        let matched = BTreeMap::from([(
            ended.id.clone(),
            Outlook {
                run: RunEvidence::of(&ended),
                view: None,
            },
        )]);
        let mut other_run = ended.clone();
        other_run.restarts += 1;
        let mismatched = BTreeMap::from([(
            ended.id.clone(),
            Outlook {
                run: RunEvidence::of(&other_run),
                view: None,
            },
        )]);
        let now = "2026-01-02T03:04:05Z";
        let said = |restarts, human| {
            let made = table(&agents, restarts, now, human);
            cell(&made, 0, "STATUS").to_owned()
        };
        // For a person: matched and none says only how it ended; an
        // answer for another run, or none at all, says it is not known.
        let none = BTreeMap::new();
        let known = said(&matched, true);
        assert!(!known.contains("not known"), "{known}");
        for unknown in [&mismatched, &none] {
            assert_eq!(
                said(unknown, true),
                format!("{known} · whether it comes back is not known")
            );
        }
        // For a script: the same words in all three, as before.
        for restarts in [&matched, &mismatched, &none] {
            assert_eq!(said(restarts, false), known);
        }
    }

    #[test]
    fn ps_shows_channel_consent_attach_and_named_duplicate_rows() {
        let now = "2026-01-02T03:04:05Z";
        let project = ProjectRef::directory("/work/orchard");
        let mut claude = record("id-claude", "claude-lead", "2026-01-02T03:00:00Z");
        claude.managed = true;
        claude.spec.tty = true;
        claude.spec.env.insert(
            agentdocker_core::readiness::CLAUDE_CHANNEL_INPUT_ENV.into(),
            "1".into(),
        );
        claude.spec.command = vec![
            "claude".into(),
            "--dangerously-load-development-channels".into(),
            "server:agentdocker".into(),
            "--resume".into(),
            "conv-1".into(),
        ];
        claude
            .spec
            .labels
            .insert("session_id".into(), "conv-1".into());
        claude.project = Some(project.clone());
        claude.process_started_at = Some(at("2026-01-02T03:00:00Z"));

        let mut agy = record("id-agy", "agy-worker", "2026-01-02T03:00:00Z");
        agy.spec.runtime = "antigravity".into();
        agy.pid = Some(5000);
        agy.project = Some(project.clone());
        agy.spec
            .labels
            .insert("session_id".into(), "agy-old".into());
        agy.conversation = Some("agy-cur".into());

        let discovered = |pid, runtime: &str, command: &str| DiscoveredProcess {
            pid,
            ppid: 1,
            runtime: runtime.into(),
            command: command.into(),
            cwd: Some("/work/orchard".into()),
            project: Some(project.clone()),
            started_at: Some(at(now)),
            session: None,
            team: None,
        };
        let unadopted = vec![
            discovered(9001, "claude-code", "claude --resume conv-1"),
            discovered(9002, "antigravity", "agy --conversation=agy-cur"),
            discovered(9003, "claude-code", "claude --resume"),
            discovered(9004, "claude-code", "claude --continue"),
            discovered(9005, "claude-code", "claude --resume conv-1 --fork-session"),
        ];
        let agents = vec![claude, agy];
        let restarts = BTreeMap::new();
        let made = agent_table(
            &Fleet {
                agents: &agents,
                unadopted: &unadopted,
                activity: &[],
                input_sources: &agents,
                aliases: &BTreeMap::new(),
                tokens: &HashMap::new(),
                restarts: &restarts,
            },
            at(now),
            true,
        );
        assert_eq!(
            cell(&made, 0, "INPUT"),
            "Waiting for you to accept Claude's prompt"
        );
        let notes = ps_notices(&agents, &made.decisions, true, false, 0, || None);
        assert_eq!(
            notes
                .iter()
                .filter(|s| s.contains("agentdocker attach claude-lead"))
                .count(),
            1
        );
        assert_eq!(
            cell(&table(&agents, &restarts, now, false), 0, "INPUT"),
            "Waiting for you to accept Claude's prompt · agentdocker attach claude-lead"
        );
        assert_eq!(cell(&made, 2, "STATUS"), "duplicate");
        assert_eq!(
            cell(&made, 2, "INPUT"),
            "this conversation is already live as claude-lead; agentdocker attach claude-lead takes you to it."
        );
        assert_eq!(cell(&made, 3, "STATUS"), "duplicate");
        assert_eq!(
            cell(&made, 3, "INPUT"),
            "this conversation is already live as agy-worker; return to that session to use it."
        );
        // Bare picker, --continue, and --fork-session stay unadopted.
        assert_eq!(cell(&made, 4, "STATUS"), "unadopted");
        assert_eq!(cell(&made, 5, "STATUS"), "unadopted");
        assert_eq!(cell(&made, 6, "STATUS"), "unadopted");
        let adoptable = unadopted
            .iter()
            .filter(|p| duplicate_live_holder(p, &agents).is_none())
            .count();
        assert_eq!(adoptable, 3);
    }

    #[test]
    fn codex_args_accepts_resume_uuid() {
        #[derive(Parser)]
        struct ParseCodex {
            #[command(flatten)]
            args: CodexArgs,
        }
        let uuid = "11111111-2222-4333-8444-555555555555";
        let parsed = ParseCodex::try_parse_from([
            "codex", "--name", "reviewer", "--resume", uuid, "--", "--model", "gpt-5",
        ])
        .expect("parse agentdocker codex --resume");
        assert_eq!(parsed.args.name.as_deref(), Some("reviewer"));
        assert_eq!(
            parsed.args.resume,
            Some(uuid::Uuid::parse_str(uuid).unwrap())
        );
        assert_eq!(parsed.args.arguments, vec!["--model", "gpt-5"]);
    }

    #[test]
    fn has_deaf_typed_launch_matches_only_unwrapped_waiting_sessions() {
        let has_deaf_typed_launch = |agents: &[AgentRecord], sources: &[AgentRecord], now| {
            let decisions: Vec<_> = agents
                .iter()
                .map(|a| readiness::decide_among(a, sources, now))
                .collect();
            ps_notices(agents, &decisions, true, false, 0, || Some("shell".into()))
                .iter()
                .any(|s| s == "shell")
        };
        let now = at("2026-01-02T03:05:00Z");
        let birth = at("2026-01-02T03:00:00Z");
        let checkout = if cfg!(windows) {
            r"C:\work\orchard"
        } else {
            "/work/orchard"
        };
        let make = |runtime: &str, name: &str, session_id: &str| {
            let mut rec = record("id-1", name, "2026-01-02T03:00:00Z");
            rec.spec.runtime = runtime.into();
            rec.spec.workdir = Some(checkout.into());
            rec.spec
                .labels
                .insert("session_id".into(), session_id.into());
            rec.project = Some(ProjectRef::directory(checkout));
            rec.process_started_at = Some(birth);
            rec.adapter_contacts.insert(
                agentdocker_core::AdapterKind::Hooks,
                agentdocker_core::AdapterContact {
                    process_started_at: birth,
                    observed_at: now,
                },
            );
            rec
        };

        let plain_claude = make("claude-code", "claude-plain", "conv-1");
        assert!(has_deaf_typed_launch(
            std::slice::from_ref(&plain_claude),
            std::slice::from_ref(&plain_claude),
            now
        ));

        let plain_codex = make(
            "codex",
            "codex-plain",
            "11111111-2222-4333-8444-555555555555",
        );
        assert!(has_deaf_typed_launch(
            std::slice::from_ref(&plain_codex),
            std::slice::from_ref(&plain_codex),
            now
        ));

        if !cfg!(windows) {
            let mut agy = make("antigravity", "agy-plain", "conv-agy");
            assert!(has_deaf_typed_launch(
                std::slice::from_ref(&agy),
                std::slice::from_ref(&agy),
                now
            ));
            // Resumed agy with carried standby is NOT a deaf typed launch.
            agy.standby = Some(agentdocker_core::agent::Standby {
                bound_secs: 28_800,
                set_by: "user".into(),
                launched: false,
                standing_by: None,
                listening_until: None,
                ended: None,
            });
            assert!(!has_deaf_typed_launch(
                std::slice::from_ref(&agy),
                std::slice::from_ref(&agy),
                now
            ));
        }

        // Managed, ready, or ended sessions do not trigger the ps shell-wrapper footer.
        let mut ready = plain_claude.clone();
        ready.input_delivery = Some(agentdocker_core::InputDelivery {
            retained: None,
            process_started_at: birth,
            paused: false,
            pause_reason: None,
            reported_at: now,
            received: None,
            received_at: None,
            typing_until: None,
        });
        assert!(!has_deaf_typed_launch(
            std::slice::from_ref(&ready),
            std::slice::from_ref(&ready),
            now
        ));
        let mut ended = plain_claude;
        ended.status = AgentStatus::Exited { code: Some(0) };
        assert!(!has_deaf_typed_launch(
            std::slice::from_ref(&ended),
            std::slice::from_ref(&ended),
            now
        ));
    }

    #[test]
    fn ps_all_shows_reconnect_reference_for_duplicate_names_and_hides_unreconnectable_rows() {
        let ts = |secs: i64| chrono::DateTime::from_timestamp(secs, 0).unwrap();
        let now = 1_700_000_000_i64;
        let project = ProjectRef::directory("/work/app");
        let make =
            |id: &str, name: &str, runtime: &str, session: Option<&str>, finished: Option<i64>| {
                let mut labels = BTreeMap::new();
                if let Some(session) = session {
                    labels.insert("session_id".into(), session.into());
                }
                let mut agent = AgentRecord::new(
                    AgentSpec {
                        name: name.into(),
                        runtime: runtime.into(),
                        workdir: Some(PathBuf::from("/work/app")),
                        labels,
                        ..AgentSpec::default()
                    },
                    false,
                    ts(finished.unwrap_or(now) - 60),
                );
                agent.id = id.into();
                agent.project = Some(project.clone());
                if let Some(done) = finished {
                    agent.status = agentdocker_core::AgentStatus::Exited { code: Some(0) };
                    agent.finished_at = Some(ts(done));
                } else {
                    agent.status = agentdocker_core::AgentStatus::Running;
                    agent.pid = Some(4242);
                    agent.process_started_at = Some(ts(now - 60));
                }
                agent
            };

        let older_neon = make(
            "aaaa1111bbbb2222cccc3333dddd4444",
            "neon",
            "claude-code",
            Some("conv-old"),
            Some(now - 200),
        );
        let newer_neon = make(
            "bbbb2222cccc3333dddd4444eeee5555",
            "neon",
            "claude-code",
            Some("conv-new"),
            Some(now - 50),
        );
        let live_codex = make(
            "cccc3333dddd4444eeee5555ffff6666",
            "codex",
            "codex",
            Some("11111111-1111-4111-8111-111111111111"),
            None,
        );
        let shadowed_codex = make(
            "dddd4444eeee5555ffff6666aaaa7777",
            "codex",
            "codex",
            Some("22222222-2222-4222-8222-222222222222"),
            Some(now - 100),
        );
        let unsupported_opencode = make(
            "eeee5555ffff6666aaaa7777bbbb8888",
            "opencode-1",
            "opencode",
            Some("oc-1"),
            Some(now - 90),
        );
        let sessionless_agy = make(
            "ffff6666aaaa7777bbbb8888cccc9999",
            "agy-none",
            "antigravity",
            None,
            Some(now - 80),
        );

        let mut live_plain_claude = make(
            "1111aaaa2222bbbb3333cccc4444dddd",
            "claude-plain",
            "claude-code",
            Some("conv-live-plain"),
            None,
        );
        live_plain_claude.adapter_contacts.insert(
            agentdocker_core::AdapterKind::Hooks,
            agentdocker_core::AdapterContact {
                process_started_at: ts(now - 60),
                observed_at: ts(now - 10),
            },
        );

        let mut zindle_a = make(
            "2222aaaa3333bbbb4444cccc5555dddd",
            "zindle",
            "codex",
            Some("33333333-3333-4333-8333-333333333333"),
            Some(now - 70),
        );
        zindle_a.project = Some(project.clone());
        let mut zindle_b = make(
            "3333aaaa4444bbbb5555cccc6666eeee",
            "zindle",
            "codex",
            Some("44444444-4444-4444-8444-444444444444"),
            Some(now - 30),
        );
        zindle_b.project = Some(ProjectRef::directory("/work/other"));
        zindle_b.spec.workdir = Some(PathBuf::from("/work/other"));

        for process_live in [true, false] {
            let mut lost = older_neon.clone();
            lost.managed = true;
            lost.spec.name = "editor".into();
            lost.status = agentdocker_core::AgentStatus::Failed {
                reason: "no report".into(),
            };
            lost.ending = Some(agentdocker_core::RunEnd::OwnerLost { process_live });
            let records = [lost];
            let table = agent_table(
                &Fleet {
                    agents: &records,
                    unadopted: &[],
                    activity: &[],
                    input_sources: &records,
                    aliases: &BTreeMap::new(),
                    tokens: &HashMap::new(),
                    restarts: &BTreeMap::new(),
                },
                ts(now),
                true,
            );
            assert!(cell(&table, 0, "STATUS").contains("its supervisor is gone"));
            assert_eq!(
                cell(&table, 0, "INPUT").contains("agentdocker reconnect editor"),
                !process_live
            );
        }

        let agents = vec![
            older_neon,
            newer_neon,
            live_codex,
            shadowed_codex,
            unsupported_opencode,
            sessionless_agy,
            live_plain_claude,
            zindle_a,
            zindle_b,
        ];
        let restarts = BTreeMap::new();
        let made = agent_table(
            &Fleet {
                agents: &agents,
                unadopted: &[],
                activity: &[],
                input_sources: &agents,
                aliases: &BTreeMap::new(),
                tokens: &HashMap::new(),
                restarts: &restarts,
            },
            ts(now),
            true,
        );
        assert_eq!(
            cell(&made, 0, "INPUT"),
            "Session ended · agentdocker reconnect aaaa1111bbbb"
        );
        assert_eq!(
            cell(&made, 1, "INPUT"),
            "Session ended · agentdocker reconnect neon"
        );
        assert_eq!(
            cell(&made, 3, "INPUT"),
            "Session ended · agentdocker reconnect dddd4444eeee"
        );
        assert_eq!(cell(&made, 4, "INPUT"), "Session ended");
        assert_eq!(cell(&made, 5, "INPUT"), "Session ended");
        assert_eq!(
            cell(&made, 6, "INPUT"),
            "Messages may wait for its next prompt",
            "live plain Claude must keep its status words without inline reconnect command"
        );
        let notes = ps_notices(&agents, &made.decisions, true, false, 0, || None).join("\n");
        assert!(notes.contains("claude --resume conv-live-plain"), "{notes}");
        assert!(!notes.contains("agentdocker reconnect"), "{notes}");
        assert_eq!(
            cell(&made, 7, "INPUT"),
            "Session ended · agentdocker reconnect 2222aaaa3333",
            "cross-project namesake in project A must emit short id"
        );
        assert_eq!(
            cell(&made, 8, "INPUT"),
            "Session ended · agentdocker reconnect 3333aaaa4444",
            "cross-project namesake in project B must emit short id"
        );
        let details = readiness_details(&agents, &made.decisions);
        let zindle_a_fix = details
            .iter()
            .find(|r| r.agent.as_str() == "2222aaaa3333bbbb4444cccc5555dddd")
            .and_then(|r| r.fix.as_ref());
        let zindle_b_fix = details
            .iter()
            .find(|r| r.agent.as_str() == "3333aaaa4444bbbb5555cccc6666eeee")
            .and_then(|r| r.fix.as_ref());
        assert_eq!(
            zindle_a_fix,
            Some(&agentdocker_core::readiness::Fix::Reconnect {
                via_daemon: true,
                command: "agentdocker reconnect 2222aaaa3333".to_owned()
            })
        );
        assert_eq!(
            zindle_b_fix,
            Some(&agentdocker_core::readiness::Fix::Reconnect {
                via_daemon: true,
                command: "agentdocker reconnect 3333aaaa4444".to_owned()
            })
        );
    }

    #[test]
    fn only_a_known_human_full_access_launch_is_marked_in_ps_and_inspect() {
        let mut full = record("id-full", "one", "2026-01-02T03:00:00Z");
        full.spec.labels.insert(
            agentdocker_core::agent::LAUNCHED_BY_LABEL.into(),
            agentdocker_core::HUMAN.into(),
        );
        full.spec.full_access = true;
        let unknown = record("id-unknown", "two", "2026-01-02T03:00:00Z");
        let agents = [full, unknown];
        let made = table(&agents, &BTreeMap::new(), "2026-01-02T03:04:05Z", false);
        assert_eq!(cell(&made, 0, "ACCESS"), "full");
        assert_eq!(cell(&made, 1, "ACCESS"), "");
        let inspect =
            |a| super::inspect_json(a, agentdocker_core::restart::Known::Unknown).unwrap();
        assert!(
            inspect(&agents[0])["access_detail"]
                .as_str()
                .unwrap()
                .contains("Claude Code")
        );
        assert!(inspect(&agents[1]).get("access_detail").is_none());
    }

    #[test]
    fn ps_model_column_prefers_reported_model_over_launch_spec_and_prints_dash_when_unknown() {
        use agentdocker_core::evidence::{ReportSource, ReportedModel};

        let now = at("2026-01-02T03:04:05Z");
        let make =
            |id, name, spec_model: Option<&str>, session: &str, reported: Option<(&str, &str)>| {
                let mut agent = record(id, name, "2026-01-02T03:00:00Z");
                agent.spec.model = spec_model.map(str::to_owned);
                agent
                    .spec
                    .labels
                    .insert("session_id".into(), session.into());
                agent.reported_model = reported.map(|(s, m)| ReportedModel {
                    session: s.into(),
                    model: m.into(),
                    turn: "turn-1".into(),
                    observed_at: now,
                    source: ReportSource::ClaudeHook,
                });
                agent
            };

        let too_long = "a".repeat(65);
        let agents = vec![
            make(
                "id-reported",
                "reported-only",
                None,
                "s1",
                Some(("s1", "claude-opus-4-6")),
            ),
            make("id-spec", "spec-only", Some("opus"), "s2", None),
            make(
                "id-both",
                "reported-wins",
                Some("sonnet"),
                "s3",
                Some(("s3", "claude-opus-4-6")),
            ),
            make(
                "id-none",
                "neither",
                None,
                "s4",
                Some(("s-former", "stale-model")),
            ),
            make("id-ctrl", "invalid-ctrl", Some("x\u{001b}[2J"), "s5", None),
            make("id-long", "invalid-long", Some(&too_long), "s6", None),
            make("id-dash", "invalid-dash", Some("-bad"), "s7", None),
        ];
        let restarts = BTreeMap::new();
        let made = agent_table(
            &Fleet {
                agents: &agents,
                unadopted: &[],
                activity: &[],
                input_sources: &agents,
                aliases: &BTreeMap::new(),
                tokens: &HashMap::new(),
                restarts: &restarts,
            },
            now,
            false,
        );
        let model_col = made
            .headers
            .iter()
            .position(|header| *header == "MODEL")
            .expect("MODEL column");
        assert_eq!(made.rows[0][model_col], "claude-opus-4-6");
        assert_eq!(made.rows[1][model_col], "opus");
        assert_eq!(made.rows[2][model_col], "claude-opus-4-6");
        assert_eq!(made.rows[3][model_col], "-");
        assert_eq!(made.rows[4][model_col], "-");
        assert_eq!(made.rows[5][model_col], "-");
        assert_eq!(made.rows[6][model_col], "-");
    }
}
