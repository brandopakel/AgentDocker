//! Reconstruct a recorded Antigravity CLI launch for `agentdocker reconnect`
//! and desktop **Reconnect here** without replaying initial prompts, old
//! conversation selectors, or session-only `--settings` snapshots.
use agentdocker_core::AgentSpec;
use std::{io, path::Path};

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[derive(Clone, Copy)]
enum Arity {
    Flag,
    Required,
}

/// Known Antigravity CLI (`agy`) option arities. Unknown flags fail closed so
/// a prompt or permission restriction is never dropped or misread.
fn option(flag: &str) -> io::Result<(Arity, bool)> {
    use Arity::*;
    Ok(match flag {
        // Conversation selectors and prompts: never replayed.
        "--conversation"
        | "-r"
        | "--resume"
        | "-i"
        | "--prompt-interactive"
        | "-p"
        | "--print"
        | "--prompt"
        | "--settings"
        | "-settings" => (Required, false),
        "-c" | "--continue" => (Flag, false),
        // Preserved valued options.
        "--add-dir" | "--agent" | "--effort" | "--log-file" | "--mode" | "--model"
        | "--project" => (Required, true),
        // Preserved boolean options.
        "--dangerously-skip-permissions"
        | "--disable-slash-commands"
        | "--new-project"
        | "--no-server"
        | "--remote-agent"
        | "--remote-control"
        | "--sandbox"
        | "--server" => (Flag, true),
        _ => {
            return Err(invalid(
                "Cannot safely reconstruct this Antigravity launch: an unsupported option is recorded; resume it explicitly with its original configuration",
            ));
        }
    })
}

/// Extract the recorded `agy` executable from either a managed `agentdocker
/// agy --managed-program <agy> ... -- ...` wrapper command or a direct command.
pub fn antigravity_recorded_program(previous: &AgentSpec) -> Option<&str> {
    if agentdocker_core::identity::is_managed_antigravity_wrapper(&previous.command) {
        let sep = previous.command.iter().position(|arg| arg == "--")?;
        return previous.command[2..sep]
            .windows(2)
            .find_map(|pair| (pair[0] == "--managed-program").then_some(pair[1].as_str()));
    }
    previous
        .command
        .first()
        .filter(|program| !program.is_empty())
        .map(String::as_str)
}

/// Extract raw `agy` arguments (excluding the program and any managed wrapper
/// prefix).
fn recorded_raw_arguments(previous: &AgentSpec) -> &[String] {
    if agentdocker_core::identity::is_managed_antigravity_wrapper(&previous.command) {
        if let Some(sep) = previous.command.iter().position(|arg| arg == "--") {
            return &previous.command[sep + 1..];
        }
    }
    previous.command.get(1..).unwrap_or_default()
}

/// Parse and retain safe Antigravity options in order, discarding prompts,
/// `--settings` snapshots, and old conversation selectors.
fn resume_options(args: &[String]) -> io::Result<Vec<String>> {
    let mut retained = Vec::new();
    let mut index = 0;
    let mut prompt = false;
    while let Some(argument) = args.get(index) {
        if argument == "--" {
            let remaining = args.len() - index - 1;
            if remaining > usize::from(!prompt) {
                return Err(invalid(
                    "Cannot safely reconstruct multiple Antigravity prompt arguments",
                ));
            }
            break;
        }
        if !argument.starts_with('-') || argument == "-" {
            if prompt {
                return Err(invalid(
                    "Cannot safely reconstruct multiple Antigravity prompt arguments",
                ));
            }
            prompt = true;
            index += 1;
            continue;
        }
        let (flag, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(key, value)| (key, Some(value)));
        let (arity, keep) = option(flag)?;
        let start = index;
        index += 1;
        match arity {
            Arity::Flag if inline.is_some() => {
                return Err(invalid(
                    "Cannot safely reconstruct an Antigravity flag with a value",
                ));
            }
            Arity::Required if inline.is_none() => {
                if index == args.len() {
                    return Err(invalid(
                        "A recorded Antigravity option is missing its value",
                    ));
                }
                index += 1;
            }
            _ => {}
        }
        if keep {
            retained.extend_from_slice(&args[start..index]);
        }
    }
    Ok(retained)
}

/// Build a sanitized `[program, ...kept_options]` command suitable for
/// recording in `Request::PrepareLaunch` (strips initial prompts, `--settings`
/// snapshots, and conversation selectors; returns `None` if an option is
/// unsupported so nothing unsafe is recorded).
pub fn sanitize_antigravity_launch_command(
    program: &Path,
    user_args: &[String],
) -> Option<Vec<String>> {
    if program.as_os_str().is_empty() {
        return None;
    }
    let kept = resume_options(user_args).ok()?;
    let mut command = vec![program.to_string_lossy().into_owned()];
    command.extend(kept);
    Some(command)
}

/// Planned Antigravity CLI reconnect: the daemon-supervised managed PTY wrapper
/// spec (for `Request::ResumeSession` / App **Reconnect here** / `--detach`)
/// plus the `agy` arguments for foreground `agentdocker agy`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AntigravityReconnectPlan {
    pub spec: AgentSpec,
    /// Arguments to pass after `--` to `agentdocker agy` (kept options +
    /// `--conversation <id>`).
    pub agy_arguments: Vec<String>,
    pub allow_agentdocker_tools: bool,
    /// True when the ended record carried no recorded launch command.
    pub used_defaults: bool,
}

/// Build an Antigravity CLI reconnect plan from `previous`, validating the
/// conversation id, executable, CLI path, and recorded options. Fails closed
/// on unknown/ambiguous options and on Windows.
pub fn plan_antigravity_reconnect(
    previous: &AgentSpec,
    conversation: &str,
    program: &Path,
    cli: &Path,
) -> io::Result<AntigravityReconnectPlan> {
    if cfg!(windows) {
        return Err(invalid(
            "Antigravity CLI reconnect is not supported on Windows",
        ));
    }
    if previous.runtime != "antigravity"
        || !agentdocker_core::identity::plain_session_id(conversation)
        || program.as_os_str().is_empty()
    {
        return Err(invalid(
            "Antigravity reconnect needs its recorded conversation",
        ));
    }
    if !cli.is_absolute() || !cli.is_file() {
        return Err(invalid(
            "Antigravity reconnect requires the matching absolute AgentDocker CLI",
        ));
    }
    let used_defaults = previous.command.is_empty();
    let kept = resume_options(recorded_raw_arguments(previous))?;
    let mut agy_arguments = kept;
    agy_arguments.extend(["--conversation".to_owned(), conversation.to_owned()]);

    let cli_str = cli
        .to_str()
        .ok_or_else(|| invalid("AgentDocker CLI path is not valid UTF-8"))?;
    let mut command = vec![
        cli_str.to_owned(),
        "agy".to_owned(),
        "--managed-program".to_owned(),
        program.to_string_lossy().into_owned(),
        "--".to_owned(),
    ];
    command.extend(agy_arguments.iter().cloned());

    // Leave `spec.allow_agentdocker_tools` false on the ResumeSession request:
    // the daemon carries the ended record's opt-in only when this request is
    // traced to the person and drops it otherwise, whereas an explicit `true`
    // from a non-person caller is refused as Forbidden.
    let spec = AgentSpec {
        name: previous.name.clone(),
        runtime: previous.runtime.clone(),
        provider: previous.provider.clone(),
        model: previous.model.clone(),
        command,
        workdir: previous.workdir.clone(),
        env: previous.env.clone(),
        tty: true,
        allow_agentdocker_tools: false,
        ..Default::default()
    };

    Ok(AntigravityReconnectPlan {
        spec,
        agy_arguments,
        allow_agentdocker_tools: previous.allow_agentdocker_tools,
        used_defaults,
    })
}

/// Reconstruct a daemon-supervised managed Antigravity reconnect spec for
/// `Request::ResumeSession` (desktop app **Reconnect here** and CLI
/// `--detach` / non-TTY).
pub fn reconnect_antigravity(
    previous: &AgentSpec,
    conversation: &str,
    program: &Path,
    cli: &Path,
) -> io::Result<AgentSpec> {
    Ok(plan_antigravity_reconnect(previous, conversation, program, cli)?.spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_reconnect_keeps_options_strips_prompts_and_settings_and_avoids_double_wrap() {
        if cfg!(windows) {
            return;
        }
        let cli = tempfile::NamedTempFile::new().unwrap();
        let previous = AgentSpec {
            name: "neon".into(),
            runtime: "antigravity".into(),
            command: vec![
                "/opt/agy".into(),
                "--model".into(),
                "gemini-example-high".into(),
                "--mode=auto".into(),
                "--sandbox".into(),
                "--settings".into(),
                "{\"permissions\":{\"allow\":[]}}".into(),
                "--conversation".into(),
                "old-conv".into(),
                "-i".into(),
                "initial prompt must never replay".into(),
            ],
            workdir: Some("/work/app".into()),
            allow_agentdocker_tools: true,
            ..Default::default()
        };
        let plan =
            plan_antigravity_reconnect(&previous, "conv-latest", Path::new("/opt/agy"), cli.path())
                .unwrap();
        assert!(!plan.used_defaults);
        assert!(plan.allow_agentdocker_tools);
        assert!(!plan.spec.allow_agentdocker_tools);
        assert_eq!(
            plan.agy_arguments,
            [
                "--model",
                "gemini-example-high",
                "--mode=auto",
                "--sandbox",
                "--conversation",
                "conv-latest",
            ]
        );
        assert_eq!(
            plan.spec.command[1..],
            [
                "agy",
                "--managed-program",
                "/opt/agy",
                "--",
                "--model",
                "gemini-example-high",
                "--mode=auto",
                "--sandbox",
                "--conversation",
                "conv-latest",
            ]
        );
        assert!(
            !plan
                .spec
                .command
                .iter()
                .any(|w| w.contains("initial prompt"))
        );
        assert!(!plan.spec.command.iter().any(|w| w.contains("settings")));
        assert_eq!(antigravity_recorded_program(&plan.spec), Some("/opt/agy"));

        // Reconnecting a previously reconnected managed agy spec does not double-wrap.
        let second =
            plan_antigravity_reconnect(&plan.spec, "conv-next", Path::new("/opt/agy"), cli.path())
                .unwrap();
        assert_eq!(
            second.agy_arguments,
            [
                "--model",
                "gemini-example-high",
                "--mode=auto",
                "--sandbox",
                "--conversation",
                "conv-next",
            ]
        );
    }

    #[test]
    fn antigravity_reconnect_fails_closed_on_unknown_options() {
        if cfg!(windows) {
            return;
        }
        let cli = tempfile::NamedTempFile::new().unwrap();
        let previous = AgentSpec {
            name: "neon".into(),
            runtime: "antigravity".into(),
            command: vec!["agy".into(), "--mystery-option".into(), "value".into()],
            workdir: Some("/work/app".into()),
            ..Default::default()
        };
        assert!(
            plan_antigravity_reconnect(&previous, "conv-1", Path::new("agy"), cli.path()).is_err()
        );
    }
}
