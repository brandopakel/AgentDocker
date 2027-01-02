//! `agentdocker agy`: the Antigravity CLI started in this terminal, armed
//! to stand by at the end of each turn its model finishes
//! ([`agentdocker_core::agent::Standby`]) and given a first prompt of its own
//! (for a fresh session or a resumed one) unless `--no-prompt` or an explicit
//! prompt or command after `--` says otherwise. Because that CLI runs its
//! hooks only during a turn, the first prompt registers the session through
//! its hooks, reports its model and leaves it standing by for messages
//! without the person typing.

use anyhow::{Context, Result, bail, ensure};

use crate::client::Client;
use crate::hooks::antigravity;
use agentdocker_core::{HUMAN, Request};

/// How long a session started here listens unless told, as the option's
/// default is written: [`agentdocker_core::agent::STANDBY_LAUNCH_SECS`].
pub(crate) const STANDBY_DEFAULT: &str = "8h";

// The first prompts. The session's hooks tell it at that turn's start who
// it is, where the work stands, its project's memory and any messages
// waiting, so the prompt asks for no tool: one would stop the turn at the
// CLI's own permission prompt, and the session would not reach its standby
// until the person answered. A waiting message that asks for work is taken
// up at once.

/// What a fresh session started here is told as its first prompt when standby
/// is armed, unless `--no-prompt` or `--` gives another.
pub(crate) const FIRST_PROMPT_STANDBY: &str = "AgentDocker started this session and has told you who you are, where the work stands and any messages waiting for you. Unless one of those messages asks you for work, call no tool now: answer with the one word ready and end your turn. You then stand by, and a message wakes you.";

/// What a fresh session started with `--standby off` is told as its first
/// prompt unless `--no-prompt` or `--` gives another.
pub(crate) const FIRST_PROMPT_PLAIN: &str = "AgentDocker started this session and has told you who you are, where the work stands and any messages waiting for you. Unless one of those messages asks you for work, call no tool now: answer with the one word ready and end your turn.";

/// What a resumed session (`--conversation`, `-r`, `--resume`, `-c`,
/// `--continue`) started here is told as its first prompt when standby is
/// armed, unless `--no-prompt` or `--` gives another.
pub(crate) const RESUME_PROMPT_STANDBY: &str = "AgentDocker resumed this session and has told you who you are, where the work stands and any messages waiting for you. Unless one of those messages asks you for work, call no tool now: answer with the one word ready and end your turn. You then stand by, and a message wakes you.";

/// What a resumed session started with `--standby off` is told as its first
/// prompt unless `--no-prompt` or `--` gives another.
pub(crate) const RESUME_PROMPT_PLAIN: &str = "AgentDocker resumed this session and has told you who you are, where the work stands and any messages waiting for you. Unless one of those messages asks you for work, call no tool now: answer with the one word ready and end your turn.";

#[derive(clap::Args)]
pub struct Args {
    /// How long the session listens for a message after each turn (`8h`,
    /// `30m`, `90s`; at most 24h), or `off` to start the CLI without a
    /// standby.
    #[arg(help = "How long to listen after each turn", long_help)]
    #[arg(long, value_name = "DURATION|off", default_value = STANDBY_DEFAULT, value_parser = crate::parse_standby)]
    standby: u64,
    /// Start the CLI at an empty prompt instead of giving it AgentDocker's
    /// first prompt; nothing reaches it until a line is typed there.
    #[arg(help = "Wait for a typed line before listening", long_help)]
    #[arg(long)]
    no_prompt: bool,
    /// Let AgentDocker's own MCP tools run without agy asking each time,
    /// for this session alone: agy's rule `mcp(agentdocker/*)` in its
    /// session-only settings. Off unless you give it; never shell commands
    /// or another server, and none of agy's files written. Only from your
    /// own terminal: an agent cannot give it.
    #[arg(help = "Allow AgentDocker tools for this session", long_help)]
    #[arg(long)]
    allow_agentdocker_tools: bool,
    /// Internal managed reconnect wrapper: inspect the live managed record,
    /// apply fresh session settings when allowed, attach the fixed resume
    /// standby prompt, and exec this `agy` binary in place so the daemon's
    /// supervised PTY channel owns the session directly.
    #[arg(long, hide = true)]
    managed_program: Option<std::path::PathBuf>,
    /// The Antigravity CLI's own options, after `--`.
    #[arg(last = true, allow_hyphen_values = true)]
    arguments: Vec<String>,
}

pub async fn run(client: Client, args: Args) -> Result<()> {
    if let Some(program) = args.managed_program {
        return run_managed(client, program, args.arguments).await;
    }
    run_with_launch(client, args, None).await
}

/// Foreground native reconnect for an ended Antigravity CLI session in its own
/// checkout (`workdir`), keeping its saved options and tool opt-in.
pub(crate) async fn run_reconnect(
    client: Client,
    program: std::path::PathBuf,
    workdir: std::path::PathBuf,
    arguments: Vec<String>,
    allow_agentdocker_tools: bool,
    target: (agentdocker_core::AgentId, agentdocker_core::AgentSpec),
) -> Result<()> {
    std::env::set_current_dir(&workdir).with_context(|| {
        format!(
            "cannot switch to the session's checkout {}",
            workdir.display()
        )
    })?;
    let args = Args {
        standby: agentdocker_core::agent::STANDBY_LAUNCH_SECS,
        no_prompt: false,
        allow_agentdocker_tools,
        managed_program: None,
        arguments,
    };
    let (id, mut spec) = target;
    spec.command = vec![program.to_string_lossy().into_owned()];
    spec.command.extend(args.arguments.iter().cloned());
    run_with_launch(client, args, Some(Reconnect { program, id, spec })).await
}

/// Managed reconnect wrapper started by `agentd`'s session owner under
/// `Request::ResumeSession`: verifies the exact live supervised record,
/// constructs fresh `--settings` if permitted, appends the fixed
/// `RESUME_PROMPT_STANDBY` (never an old user prompt), and `exec`s `agy` in
/// place so the daemon's supervised PTY (Surface A) and hooks own the same PID.
async fn run_managed(
    client: Client,
    program: std::path::PathBuf,
    raw_arguments: Vec<String>,
) -> Result<()> {
    ensure!(
        !cfg!(windows),
        "Antigravity CLI reconnect is not supported on Windows"
    );
    ensure!(
        !raw_arguments.iter().any(|word| {
            matches!(
                word.split('=').next().unwrap_or(word.as_str()),
                "-i" | "--prompt-interactive"
                    | "-p"
                    | "--print"
                    | "--prompt"
                    | "--settings"
                    | "-settings"
            )
        }),
        "managed Antigravity reconnect must not carry prompts or --settings snapshots"
    );
    let agent_id = std::env::var("AGENTDOCKER_AGENT_ID")
        .context("managed Antigravity reconnect has no supervised identity")?;
    let me_pid = std::process::id();
    let me_born = agentdocker_host::procinfo::start_time(me_pid)
        .context("cannot read managed Antigravity wrapper process birth")?;
    let mut record = None;
    for _ in 0..20 {
        if let agentdocker_core::Response::Agent { agent } = client
            .call(&Request::Inspect {
                agent: agent_id.clone(),
            })
            .await?
            && agent.pid == Some(me_pid)
        {
            record = Some(agent);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let record = record.context("managed Antigravity reconnect is not the registered process")?;
    ensure!(
        record.managed
            && record.status.is_live()
            && record.spec.runtime == antigravity::RUNTIME
            && record.process_started_at == Some(me_born)
            && agentdocker_core::identity::is_managed_antigravity_wrapper(&record.spec.command),
        "managed Antigravity reconnect requires its exact live supervised record"
    );
    let allow = record.spec.allow_agentdocker_tools
        && record
            .spec
            .labels
            .get(agentdocker_core::agent::LAUNCHED_BY_LABEL)
            .map(String::as_str)
            == Some(HUMAN);
    let worktree = record
        .trust_worktree
        .then_some(record.spec.workdir.as_deref())
        .flatten()
        .map(|path| {
            std::fs::canonicalize(path)
                .unwrap_or_else(|_| path.to_path_buf())
                .to_string_lossy()
                .into_owned()
        });
    let session_settings = if allow || worktree.is_some() {
        let roots = agentdocker_host::runtimes::Roots::from_env();
        let person = agentdocker_host::runtimes::antigravity_person_settings(&roots.home).map_err(
            |why| anyhow::anyhow!("the Antigravity CLI's settings cannot be read: {why}"),
        )?;
        agentdocker_core::runtime::antigravity_settings(&person, worktree.as_deref(), allow)
            .map(|settings| settings.to_string())
    } else {
        None
    };
    let arguments = prepare_arguments(
        raw_arguments,
        agentdocker_core::agent::STANDBY_MAX_SECS,
        false,
        session_settings,
    );
    exec(&program, &arguments)
}

pub(crate) struct PreparedGuidedAgy {
    program: std::path::PathBuf,
    arguments: Vec<String>,
    recorded_command: Option<Vec<String>>,
    standby: u64,
    launch_project: Option<String>,
    launch_role: Option<agentdocker_core::LaunchRole>,
    launch_name: agentdocker_core::agent::LaunchName,
    #[cfg(unix)]
    owned_pty: Option<(std::path::PathBuf, agentdocker_host::pty::Pty)>,
}

/// Validate every pre-spawn requirement for a guided Antigravity launch
/// (runtime catalog, `agy` binary on `PATH`, standby Stop-hook timeout room,
/// and PTY allocation when attached to a terminal) before spawning anything,
/// so `start --from-shell` can fail open to plain `agy` on any pre-spawn error.
pub(crate) fn prepare_guided(
    standby: u64,
    arguments: Vec<String>,
    launch_project: Option<String>,
    launch_role: Option<agentdocker_core::LaunchRole>,
    launch_name: agentdocker_core::agent::LaunchName,
) -> Result<PreparedGuidedAgy> {
    let spec = agentdocker_core::runtime::spec(antigravity::RUNTIME)
        .context("this build knows no Antigravity CLI")?;
    ensure!(
        agentdocker_host::runtimes::hooks_supported(spec),
        "the Antigravity CLI's hooks are not installed on Windows, so a session there cannot stand by"
    );
    let roots = agentdocker_host::runtimes::Roots::from_env();
    let program = agentdocker_host::runtimes::find_cli(spec, &roots)
        .context("the Antigravity CLI (agy) is not on PATH")?;
    if standby > 0 {
        let room = antigravity::installed_stop_timeout(&roots.home).or_else(|| {
            let here = std::env::current_dir().ok()?;
            antigravity::stop_timeout_in(&here.join(".agents"))
        });
        ensure!(
            room.is_some_and(|seconds| {
                seconds >= agentdocker_core::runtime::ANTIGRAVITY_STOP_TIMEOUT_SECONDS
            }),
            "the Antigravity CLI's hooks are not set up with room for a standby: run `agentdocker setup antigravity` first"
        );
    }
    let recorded_command =
        agentdocker_host::provider_input::sanitize_antigravity_launch_command(&program, &arguments);
    let arguments = prepare_arguments(arguments, standby, false, None);
    #[cfg(unix)]
    let owned_pty = {
        use std::io::IsTerminal as _;
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            let profile_dir = roots.home.join(".gemini").join("antigravity-cli");
            let pty = crate::pty_channel::open_pty()?;
            Some((profile_dir, pty))
        } else {
            None
        }
    };
    Ok(PreparedGuidedAgy {
        program,
        arguments,
        recorded_command,
        standby,
        launch_project,
        launch_role,
        launch_name,
        #[cfg(unix)]
        owned_pty,
    })
}

/// Spawn and run a pre-validated guided Antigravity session.
pub(crate) async fn run_prepared_guided(client: Client, prepared: PreparedGuidedAgy) -> Result<()> {
    #[cfg(unix)]
    if let Some((profile_dir, pty)) = prepared.owned_pty {
        let code = crate::pty_channel::run_owned_with_pty(
            client,
            &prepared.program,
            &prepared.arguments,
            &profile_dir,
            prepared.standby,
            prepared.launch_project,
            prepared.launch_role,
            Some(prepared.launch_name),
            prepared.recorded_command,
            false,
            Some(pty),
        )
        .await?;
        std::process::exit(code);
    }
    {
        let pid = std::process::id();
        let born = agentdocker_host::procinfo::start_time(pid)
            .context("this process's start cannot be read")?;
        client
            .call(&Request::PrepareLaunch {
                from: HUMAN.into(),
                project: prepared.launch_project,
                pid,
                born,
                role: prepared.launch_role,
                name: Some(prepared.launch_name),
                standby_secs: (prepared.standby > 0).then_some(prepared.standby),
                command: prepared.recorded_command,
                allow_agentdocker_tools: false,
            })
            .await?;
        if prepared.standby > 0 {
            eprintln!(
                "AgentDocker: this session stands by for messages for up to {} at the end of each turn. Press Esc to have the prompt back at once; a line you type ends a standby too.",
                crate::format::span_secs(prepared.standby)
            );
        }
    }
    exec(&prepared.program, &prepared.arguments)
}

struct Reconnect {
    program: std::path::PathBuf,
    id: agentdocker_core::AgentId,
    spec: agentdocker_core::AgentSpec,
}

async fn run_with_launch(client: Client, args: Args, reconnect: Option<Reconnect>) -> Result<()> {
    let spec = agentdocker_core::runtime::spec(antigravity::RUNTIME)
        .context("this build knows no Antigravity CLI")?;
    ensure!(
        agentdocker_host::runtimes::hooks_supported(spec),
        "the Antigravity CLI's hooks are not installed on Windows, so a session there cannot stand by"
    );
    let roots = agentdocker_host::runtimes::Roots::from_env();
    let program = match &reconnect {
        Some(target) => target.program.clone(),
        None => agentdocker_host::runtimes::find_cli(spec, &roots)
            .context("the Antigravity CLI (agy) is not on PATH")?,
    };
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
    }
    let session_settings = if args.allow_agentdocker_tools {
        ensure!(
            std::env::var_os("AGENTDOCKER_AGENT_ID").is_none_or(|value| value.is_empty())
                && crate::sender::resolve(&client, None).await?.is_none(),
            "an agent cannot allow AgentDocker's tools for a session: only the person, from their own terminal"
        );
        ensure!(
            !args.arguments.iter().any(|word| {
                word == "--settings"
                    || word == "-settings"
                    || word.starts_with("--settings=")
                    || word.starts_with("-settings=")
            }),
            "these options pass their own --settings, which AgentDocker's for the session would replace: give one or the other"
        );
        let person = agentdocker_host::runtimes::antigravity_person_settings(&roots.home).map_err(
            |why| anyhow::anyhow!("the Antigravity CLI's settings cannot be read: {why}"),
        )?;
        agentdocker_core::runtime::antigravity_settings(&person, None, true)
            .map(|settings| settings.to_string())
    } else {
        None
    };
    let recorded_command = agentdocker_host::provider_input::sanitize_antigravity_launch_command(
        &program,
        &args.arguments,
    );
    let arguments = prepare_arguments(
        args.arguments,
        args.standby,
        args.no_prompt,
        session_settings,
    );
    if args.allow_agentdocker_tools {
        eprintln!(
            "AgentDocker: its own tools run without agy asking in this session, as you allowed; agy's own settings are not changed."
        );
    }
    // On a terminal the CLI runs on a terminal of AgentDocker's own, which
    // is what lets a message wake it while it sits idle; the standby is
    // armed there as the fallback.
    #[cfg(unix)]
    {
        use std::io::IsTerminal as _;
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            let profile_dir = roots.home.join(".gemini").join("antigravity-cli");
            // A terminal return already carries its command, tool choice
            // and standby on the checked identity. No second person grant.
            let (standby, recorded_command, allow) =
                if let Some(Reconnect { id, spec, .. }) = reconnect {
                    crate::reconnect::reserve_terminal(&client, &id, spec).await?;
                    (0, None, false)
                } else {
                    (args.standby, recorded_command, args.allow_agentdocker_tools)
                };
            let code = crate::pty_channel::run_owned(
                client,
                &program,
                &arguments,
                &profile_dir,
                standby,
                None,
                None,
                recorded_command,
                allow,
            )
            .await?;
            std::process::exit(code);
        }
    }
    ensure!(
        reconnect.is_none(),
        "the interactive terminal closed. Run agentdocker reconnect again"
    );
    if args.standby > 0 || recorded_command.is_some() || args.allow_agentdocker_tools {
        let pid = std::process::id();
        let born = agentdocker_host::procinfo::start_time(pid)
            .context("this process's start cannot be read")?;
        client
            .call(&Request::PrepareLaunch {
                from: HUMAN.into(),
                project: None,
                pid,
                born,
                role: None,
                name: None,
                standby_secs: (args.standby > 0).then_some(args.standby),
                command: recorded_command,
                allow_agentdocker_tools: args.allow_agentdocker_tools,
            })
            .await?;
        if args.standby > 0 {
            eprintln!(
                "AgentDocker: this session stands by for messages for up to {} at the end of each turn. Press Esc to have the prompt back at once; a line you type ends a standby too.",
                crate::format::span_secs(args.standby)
            );
        }
    }
    exec(&program, &arguments)
}

/// The first prompt `agentdocker agy` passes when `--no-prompt` was not given
/// and `--` carried none of the person's own: a resume prompt when `resumed`
/// is true, otherwise the fresh orientation prompt.
pub(crate) fn first_prompt(standby: u64, resumed: bool) -> &'static str {
    match (resumed, standby > 0) {
        (false, true) => FIRST_PROMPT_STANDBY,
        (false, false) => FIRST_PROMPT_PLAIN,
        (true, true) => RESUME_PROMPT_STANDBY,
        (true, false) => RESUME_PROMPT_PLAIN,
    }
}

/// Build the CLI's argv tail from the options after `--`, adding
/// AgentDocker's first prompt unless `no_prompt` is set or `arguments`
/// already names a prompt, help/version or a subcommand, and prepending any
/// session-only `--settings`.
fn prepare_arguments(
    mut arguments: Vec<String>,
    standby: u64,
    no_prompt: bool,
    session_settings: Option<String>,
) -> Vec<String> {
    let (own_prompt_or_command, resumed) = inspect_arguments(&arguments);
    if !no_prompt && !own_prompt_or_command {
        let insert_at = arguments
            .iter()
            .position(|word| word == "--")
            .unwrap_or(arguments.len());
        arguments.splice(
            insert_at..insert_at,
            ["-i".to_owned(), first_prompt(standby, resumed).to_owned()],
        );
    }
    if let Some(settings) = session_settings {
        arguments.splice(0..0, ["--settings".to_owned(), settings]);
    }
    arguments
}

/// Inspect `arguments` (what followed `--`) for `(own_prompt_or_command,
/// resumed)`. `PROMPT_OR_MODE_FLAGS`, `RESUME_FLAGS` and `BOOLEAN_SWITCHES`
/// come from `agy --help` on Antigravity CLI 1.5.21; there,
/// `--conversation <id> -i <prompt>` resumes the conversation and runs the
/// prompt in it.
fn inspect_arguments(arguments: &[String]) -> (bool, bool) {
    const PROMPT_OR_MODE_FLAGS: &[&str] = &[
        "i",
        "prompt-interactive",
        "p",
        "print",
        "prompt",
        "h",
        "help",
        "v",
        "version",
    ];
    const RESUME_FLAGS: &[&str] = &["c", "continue", "r", "resume", "conversation"];
    const BOOLEAN_SWITCHES: &[&str] = &[
        "c",
        "continue",
        "dangerously-skip-permissions",
        "disable-slash-commands",
        "new-project",
        "remote-agent",
        "remote-control",
        "sandbox",
    ];
    let mut resumed = false;
    let mut iter = arguments.iter().peekable();
    while let Some(word) = iter.next() {
        if word == "--" {
            return (iter.peek().is_some(), resumed);
        }
        let Some(rest) = word.strip_prefix("--").or_else(|| word.strip_prefix('-')) else {
            return (true, resumed);
        };
        if rest.is_empty() {
            return (true, resumed);
        }
        let (flag, has_inline_value) = match rest.split_once('=') {
            Some((flag, _)) => (flag, true),
            None => (rest, false),
        };
        if PROMPT_OR_MODE_FLAGS.contains(&flag) {
            return (true, resumed);
        }
        if RESUME_FLAGS.contains(&flag) {
            resumed = true;
        }
        if !has_inline_value
            && !BOOLEAN_SWITCHES.contains(&flag)
            && iter.peek().is_some_and(|next| !next.starts_with('-'))
        {
            iter.next();
        }
    }
    (false, resumed)
}

/// What a person starting a card on an Antigravity CLI session is told: how
/// long it stands by and what reaches it after, whether its worktree was
/// trusted for it, and what agy asks them.
pub fn card_session_notes(agent: &agentdocker_core::AgentRecord) -> Vec<String> {
    let name = &agent.spec.name;
    let mut notes = vec![format!(
        "It stands by for messages for up to {} after each turn, and `agentdocker ps` says how long is left; past that, nothing reaches it until someone types at its prompt (`agentdocker attach {name}`).",
        crate::format::span_secs(agentdocker_core::agent::STANDBY_MAX_SECS)
    )];
    if agent.trust_worktree
        && let Some(workdir) = &agent.spec.workdir
    {
        notes.push(format!(
            "Its worktree {} is trusted for this session alone, as a checkout of a project agy trusts; agy's own settings are not changed.",
            workdir.display()
        ));
    }
    notes.push(if agent.spec.allow_agentdocker_tools {
        "AgentDocker's own tools run without agy asking in this session, as you allowed.".to_owned()
    } else {
        format!(
            "agy asks before it runs an agentdocker command or one of AgentDocker's tools: answer in its terminal (`agentdocker attach {name}`), or allow them in agy."
        )
    });
    notes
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

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::{AgentRecord, AgentSpec};

    /// The card start notes tell the person the standby bound, whether
    /// its worktree was trusted for the session alone, and whether the
    /// permission opt-in is in force.
    #[test]
    fn card_session_notes_name_standby_trust_and_permission_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let mut agent = AgentRecord::new(
            AgentSpec {
                name: "antigravity-ad-1".into(),
                runtime: antigravity::RUNTIME.into(),
                workdir: Some(worktree),
                command: vec!["/bin/agy".into(), "-i".into(), "Work on card AD-1".into()],
                ..AgentSpec::default()
            },
            true,
            chrono::Utc::now(),
        );
        agent.trust_worktree = true;
        let notes = card_session_notes(&agent);
        assert_eq!(notes.len(), 3, "{notes:?}");
        assert!(
            notes[0].contains("1d") && notes[0].contains("agentdocker attach antigravity-ad-1"),
            "{notes:?}"
        );
        assert!(notes[1].contains("trusted for this session alone"));
        assert!(notes[2].contains("agy asks before"));

        agent.trust_worktree = false;
        agent.spec.allow_agentdocker_tools = true;
        let notes = card_session_notes(&agent);
        assert_eq!(
            notes.len(),
            2,
            "without trust_worktree, no worktree trust note: {notes:?}"
        );
        assert!(notes[1].contains("without agy asking"));
    }

    #[test]
    fn prepare_arguments_adds_default_first_prompt_unless_told_not_to_or_given_one() {
        let words = |items: &[&str]| -> Vec<String> {
            items.iter().map(|item| (*item).to_owned()).collect()
        };
        assert_eq!(
            prepare_arguments(Vec::new(), 28_800, false, None),
            words(&["-i", FIRST_PROMPT_STANDBY])
        );
        assert_eq!(
            prepare_arguments(
                words(&["--model", "gemini-example-high", "--sandbox"]),
                28_800,
                false,
                Some("{\"permissions\":{}}".into())
            ),
            words(&[
                "--settings",
                "{\"permissions\":{}}",
                "--model",
                "gemini-example-high",
                "--sandbox",
                "-i",
                FIRST_PROMPT_STANDBY
            ])
        );
        assert_eq!(
            prepare_arguments(Vec::new(), 0, false, None),
            words(&["-i", FIRST_PROMPT_PLAIN])
        );
        assert!(
            prepare_arguments(Vec::new(), 28_800, true, None).is_empty(),
            "--no-prompt starts the CLI at an empty prompt"
        );
        assert_eq!(
            prepare_arguments(words(&["--model", "m"]), 28_800, true, None),
            words(&["--model", "m"])
        );
        assert_eq!(
            prepare_arguments(words(&["--conversation", "conv-123"]), 28_800, true, None),
            words(&["--conversation", "conv-123"])
        );

        for resume in [
            &["-c"][..],
            &["--continue"],
            &["-r", "conv-123"],
            &["--resume=conv-123"],
            &["--conversation", "conv-123"],
            &["--conversation", "conv-123", "--model", "m"],
        ] {
            let mut expected = words(resume);
            expected.extend(words(&["-i", RESUME_PROMPT_STANDBY]));
            assert_eq!(
                prepare_arguments(words(resume), 28_800, false, None),
                expected,
                "resumed conversation must get resume standby prompt: {resume:?}"
            );
        }
        assert_eq!(
            prepare_arguments(words(&["-c"]), 0, false, None),
            words(&["-c", "-i", RESUME_PROMPT_PLAIN])
        );

        for own in [
            &["-i", "Review the open cards"][..],
            &["--prompt-interactive", "Review the open cards"],
            &["--prompt-interactive=Review the open cards"],
            &["-prompt-interactive", "Review the open cards"],
            &["--conversation", "conv-123", "-i", "Continue card"],
            &["-c", "-i", "Continue card"],
            &["-p", "Summarize"],
            &["--print", "Summarize"],
            &["--prompt=Summarize"],
            &["models"],
            &["help"],
            &["--help"],
            &["-h"],
            &["--version"],
            &["--model", "gemini-example-high", "Review the open cards"],
            &["-c", "Review the open cards"],
            &["--", "Review the open cards"],
        ] {
            assert_eq!(
                prepare_arguments(words(own), 28_800, false, None),
                words(own),
                "person's own prompt or command must be kept as given: {own:?}"
            );
        }
    }
}
