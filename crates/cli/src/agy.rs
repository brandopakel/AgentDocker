//! `agentdocker agy`: the Antigravity CLI started in this terminal, armed
//! to stand by at the end of each turn its model finishes
//! ([`agentdocker_core::agent::Standby`]). It checks that the CLI's hooks
//! are set up with room for a standby, tells the daemon that the session
//! about to start in this process is the person's launch to stand by, says
//! in the terminal how to have the prompt back, and becomes the CLI: the
//! same process, which the session registers from.

use anyhow::{Context, Result, bail, ensure};

use crate::client::Client;
use crate::hooks::antigravity;
use agentdocker_core::{HUMAN, Request};

#[derive(clap::Args)]
pub struct Args {
    /// How long each standby waits for a message (`30m`, `90s`; at most
    /// 59m30s), or `off` to start the CLI without one.
    #[arg(long, value_name = "DURATION|off", default_value = "30m", value_parser = crate::parse_standby)]
    standby: u64,
    /// The Antigravity CLI's own options, after `--`.
    #[arg(last = true, allow_hyphen_values = true)]
    arguments: Vec<String>,
}

pub async fn run(client: Client, args: Args) -> Result<()> {
    let spec = agentdocker_core::runtime::spec(antigravity::RUNTIME)
        .context("this build knows no Antigravity CLI")?;
    ensure!(
        agentdocker_host::runtimes::hooks_supported(spec),
        "the Antigravity CLI's hooks are not installed on Windows, so a session there cannot stand by"
    );
    let roots = agentdocker_host::runtimes::Roots::from_env();
    let program = agentdocker_host::runtimes::find_cli(spec, &roots)
        .context("the Antigravity CLI (agy) is not on PATH")?;
    if args.standby > 0 {
        // A standby the CLI kills at the hook's timeout loses its answer:
        // the hooks must be set up with room for one.
        let room = antigravity::installed_stop_timeout(&roots.home).or_else(|| {
            // A trusted workspace's own hooks file.
            let here = std::env::current_dir().ok()?;
            antigravity::stop_timeout_in(&here.join(".agents"))
        });
        ensure!(
            room.is_some_and(|seconds| {
                seconds >= agentdocker_core::runtime::ANTIGRAVITY_STOP_TIMEOUT_SECONDS
            }),
            "the Antigravity CLI's hooks are not set up with room for a standby: run `agentdocker setup antigravity` first"
        );
        let pid = std::process::id();
        let born = agentdocker_host::procinfo::start_time(pid)
            .context("this process's start cannot be read")?;
        client
            .call(&Request::StandbyLaunch {
                agent: HUMAN.into(),
                pid,
                born,
                bound_secs: args.standby,
            })
            .await?;
        eprintln!(
            "AgentDocker: this session stands by for messages for up to {} at the end of each turn. Press Esc to have the prompt back at once; a line you type ends a standby too.",
            crate::format::span_secs(args.standby)
        );
    }
    exec(&program, &args.arguments)
}

#[cfg(unix)]
fn exec(program: &std::path::Path, arguments: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt as _;
    let error = std::process::Command::new(program).args(arguments).exec();
    bail!("cannot start {}: {error}", program.display())
}

#[cfg(not(unix))]
fn exec(_: &std::path::Path, _: &[String]) -> Result<()> {
    bail!("the Antigravity CLI is started this way only on macOS and Linux")
}
