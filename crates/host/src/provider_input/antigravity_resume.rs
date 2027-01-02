//! Reconstruct a recorded Antigravity CLI launch for `agentdocker reconnect`
//! and desktop **Reconnect here** without replaying initial prompts, old
//! conversation selectors, or session-only `--settings` snapshots.
use agentdocker_core::model_choice::{
    ReconnectModel, reconnect_model, unmapped_reconnect_model_notice,
};
use agentdocker_core::{AgentRecord, AgentSpec};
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

struct KeptOption<'a> {
    flag: &'a str,
    value: Option<&'a str>,
    tokens: &'a [String],
}

/// Parse and retain safe Antigravity options in order, discarding prompts,
/// `--settings` snapshots, and old conversation selectors.
fn parse_resume_options(args: &[String]) -> io::Result<Vec<KeptOption<'_>>> {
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
        let value = match arity {
            Arity::Flag if inline.is_some() => {
                return Err(invalid(
                    "Cannot safely reconstruct an Antigravity flag with a value",
                ));
            }
            Arity::Required if inline.is_none() => {
                let Some(next) = args.get(index) else {
                    return Err(invalid(
                        "A recorded Antigravity option is missing its value",
                    ));
                };
                index += 1;
                Some(next.as_str())
            }
            _ => inline,
        };
        if keep {
            retained.push(KeptOption {
                flag,
                value,
                tokens: &args[start..index],
            });
        }
    }
    Ok(retained)
}

fn resume_options(args: &[String]) -> io::Result<Vec<String>> {
    Ok(parse_resume_options(args)?
        .into_iter()
        .flat_map(|opt| opt.tokens.iter().cloned())
        .collect())
}

fn resume_options_with_model(
    args: &[String],
    active_model: Option<(&str, &[String])>,
    recorded_effort: Option<&str>,
) -> io::Result<Vec<String>> {
    let parsed = parse_resume_options(args)?;
    let model_tier = active_model
        .map(|(model, _)| model)
        .and_then(agentdocker_core::model_choice::antigravity_model_effort);
    let keep_existing_model = active_model.is_some_and(|(model, _)| {
        let mut models = parsed.iter().filter(|opt| opt.flag == "--model");
        matches!(models.next(), Some(opt) if opt.value == Some(model)) && models.next().is_none()
    });
    let mut retained = Vec::new();
    let mut has_effort = false;
    for opt in parsed {
        if opt.flag == "--model" && active_model.is_some() && !keep_existing_model {
            continue;
        }
        if opt.flag == "--effort" {
            if let Some(tier) = model_tier
                && opt.value.is_some_and(|val| !val.eq_ignore_ascii_case(tier))
            {
                // Drop a stale launch `--effort` that contradicts the active
                // model's own thinking-level suffix (e.g. switched to
                // `gemini-4-neon-xhigh` after launching with `--effort low`).
                continue;
            }
            has_effort = true;
        }
        retained.extend(opt.tokens.iter().cloned());
    }
    if let Some((_, model_args)) = active_model
        && !keep_existing_model
    {
        retained.extend(model_args.iter().cloned());
    }
    if !has_effort
        && model_tier.is_none()
        && let Some(effort) =
            recorded_effort.filter(|e| agentdocker_core::model_choice::plain_choice(e))
    {
        retained.extend(["--effort".to_owned(), effort.to_owned()]);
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
    /// User-facing notice when a recorded model id could not be mapped to a
    /// safe CLI flag, so reconnect fell back to existing launch options.
    pub unmapped_model_notice: Option<String>,
}

/// Build an Antigravity CLI reconnect plan from `previous`, validating the
/// conversation id, executable, CLI path, and recorded options, and restoring
/// the session's active model (`reported_model` for `conversation`, else its
/// launch model). Fails closed on unknown/ambiguous options and on Windows.
pub fn plan_antigravity_reconnect(
    previous: &AgentRecord,
    conversation: &str,
    program: &Path,
    cli: &Path,
) -> io::Result<AntigravityReconnectPlan> {
    if cfg!(windows) {
        return Err(invalid(
            "Antigravity CLI reconnect is not supported on Windows",
        ));
    }
    let prev_spec = &previous.spec;
    if prev_spec.runtime != "antigravity"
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
    let used_defaults = prev_spec.command.is_empty();
    let mapped = reconnect_model("antigravity", previous, conversation);
    let mut unmapped_model_notice = None;
    let active_model = match &mapped {
        ReconnectModel::Apply { model, args } => Some((model.as_str(), args.as_slice())),
        ReconnectModel::Unmapped { model } => {
            unmapped_model_notice = Some(unmapped_reconnect_model_notice("antigravity", model));
            None
        }
        ReconnectModel::None => None,
    };
    let recorded_effort = prev_spec
        .labels
        .get(agentdocker_core::model_choice::EFFORT_LABEL)
        .map(String::as_str);
    let kept = resume_options_with_model(
        recorded_raw_arguments(prev_spec),
        active_model,
        recorded_effort,
    )?;
    let resolved_model = active_model
        .map(|(model, _)| model.to_owned())
        .or_else(|| agentdocker_core::model_choice::given_choices("antigravity", &kept).0);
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
        name: prev_spec.name.clone(),
        runtime: prev_spec.runtime.clone(),
        provider: prev_spec.provider.clone(),
        model: resolved_model,
        command,
        workdir: prev_spec.workdir.clone(),
        env: prev_spec.env.clone(),
        tty: true,
        allow_agentdocker_tools: false,
        ..Default::default()
    };

    Ok(AntigravityReconnectPlan {
        spec,
        agy_arguments,
        allow_agentdocker_tools: prev_spec.allow_agentdocker_tools,
        used_defaults,
        unmapped_model_notice,
    })
}

/// Reconstruct a daemon-supervised managed Antigravity reconnect spec for
/// `Request::ResumeSession` (desktop app **Reconnect here** and CLI
/// `--detach` / non-TTY).
pub fn reconnect_antigravity(
    previous: &AgentRecord,
    conversation: &str,
    program: &Path,
    cli: &Path,
) -> io::Result<AgentSpec> {
    Ok(plan_antigravity_reconnect(previous, conversation, program, cli)?.spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::evidence::{ReportSource, ReportedModel};

    fn record(spec: AgentSpec) -> AgentRecord {
        AgentRecord::new(spec, false, chrono::Utc::now())
    }

    #[test]
    fn antigravity_reconnect_keeps_options_strips_prompts_and_settings_and_avoids_double_wrap() {
        if cfg!(windows) {
            return;
        }
        let cli = tempfile::NamedTempFile::new().unwrap();
        let previous = record(AgentSpec {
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
        });
        let plan =
            plan_antigravity_reconnect(&previous, "conv-latest", Path::new("/opt/agy"), cli.path())
                .unwrap();
        assert!(!plan.used_defaults);
        assert!(plan.allow_agentdocker_tools);
        assert!(!plan.spec.allow_agentdocker_tools);
        assert_eq!(plan.spec.model.as_deref(), Some("gemini-example-high"));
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

        // Reconnecting a previously reconnected managed agy spec does not double-wrap
        // or duplicate `--model`.
        let second = plan_antigravity_reconnect(
            &record(plan.spec.clone()),
            "conv-next",
            Path::new("/opt/agy"),
            cli.path(),
        )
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
    fn antigravity_reconnect_restores_each_sessions_reported_model_and_replaces_stale_launch_model()
    {
        if cfg!(windows) {
            return;
        }
        let cli = tempfile::NamedTempFile::new().unwrap();
        let now = chrono::Utc::now();
        let make = |name: &str, conv: &str, model: &str| {
            let mut spec = AgentSpec {
                name: name.into(),
                runtime: "antigravity".into(),
                command: vec!["/opt/agy".into(), "--conversation".into(), conv.into()],
                workdir: Some("/work/app".into()),
                ..Default::default()
            };
            spec.labels.insert("session_id".into(), conv.into());
            let mut rec = AgentRecord::new(spec, false, now);
            rec.reported_model = Some(ReportedModel {
                model: model.into(),
                session: conv.into(),
                turn: "step-1".into(),
                observed_at: now,
                source: ReportSource::AntigravityHook,
            });
            rec
        };

        let carbon = make("carbon", "conv-carbon", "gemini-4-carbon-high");
        let neon = make("neon", "conv-neon", "gemini-4-neon-xhigh");

        // Reconnecting in either order restores each session's own reported model.
        for (first, second) in [(&carbon, &neon), (&neon, &carbon)] {
            let first_conv = first.spec.labels["session_id"].as_str();
            let second_conv = second.spec.labels["session_id"].as_str();
            let first_expected = first.reported_model.as_ref().unwrap().model.as_str();
            let second_expected = second.reported_model.as_ref().unwrap().model.as_str();

            let p1 =
                plan_antigravity_reconnect(first, first_conv, Path::new("/opt/agy"), cli.path())
                    .unwrap();
            let p2 =
                plan_antigravity_reconnect(second, second_conv, Path::new("/opt/agy"), cli.path())
                    .unwrap();
            assert_eq!(p1.spec.model.as_deref(), Some(first_expected));
            assert_eq!(
                p1.agy_arguments,
                ["--model", first_expected, "--conversation", first_conv]
            );
            assert_eq!(p2.spec.model.as_deref(), Some(second_expected));
            assert_eq!(
                p2.agy_arguments,
                ["--model", second_expected, "--conversation", second_conv]
            );
        }

        // Launched with `--model A --effort low` and later switched via `/model` to `B`
        // replaces stale `--model A` (never passing `--model` twice) and drops
        // contradicting `--effort low`, while keeping option values like `--agent --model`.
        let mut switched_spec = AgentSpec {
            name: "neon".into(),
            runtime: "antigravity".into(),
            model: Some("gemini-4-carbon-low".into()),
            command: vec![
                "/opt/agy".into(),
                "--model=gemini-4-carbon-low".into(),
                "--effort".into(),
                "low".into(),
                "--agent".into(),
                "--model".into(),
                "--mode".into(),
                "auto".into(),
            ],
            workdir: Some("/work/app".into()),
            ..Default::default()
        };
        switched_spec
            .labels
            .insert("session_id".into(), "conv-switched".into());
        let mut switched = AgentRecord::new(switched_spec, false, now);
        switched.reported_model = Some(ReportedModel {
            model: "gemini-4-neon-xhigh".into(),
            session: "conv-switched".into(),
            turn: "step-4".into(),
            observed_at: now,
            source: ReportSource::AntigravityHook,
        });
        let plan = plan_antigravity_reconnect(
            &switched,
            "conv-switched",
            Path::new("/opt/agy"),
            cli.path(),
        )
        .unwrap();
        assert_eq!(plan.spec.model.as_deref(), Some("gemini-4-neon-xhigh"));
        assert_eq!(
            plan.agy_arguments,
            [
                "--agent",
                "--model",
                "--mode",
                "auto",
                "--model",
                "gemini-4-neon-xhigh",
                "--conversation",
                "conv-switched",
            ]
        );
    }

    #[test]
    fn antigravity_reconnect_fails_closed_on_unknown_options() {
        if cfg!(windows) {
            return;
        }
        let cli = tempfile::NamedTempFile::new().unwrap();
        let previous = record(AgentSpec {
            name: "neon".into(),
            runtime: "antigravity".into(),
            command: vec!["agy".into(), "--mystery-option".into(), "value".into()],
            workdir: Some("/work/app".into()),
            ..Default::default()
        });
        assert!(
            plan_antigravity_reconnect(&previous, "conv-1", Path::new("agy"), cli.path()).is_err()
        );
    }

    #[test]
    fn antigravity_reconnect_keeps_todays_options_when_reported_model_does_not_map() {
        if cfg!(windows) {
            return;
        }
        let cli = tempfile::NamedTempFile::new().unwrap();
        let now = chrono::Utc::now();
        let mut spec = AgentSpec {
            name: "neon".into(),
            runtime: "antigravity".into(),
            command: vec![
                "/opt/agy".into(),
                "--mode".into(),
                "auto".into(),
                "--conversation".into(),
                "conv-unmapped".into(),
            ],
            workdir: Some("/work/app".into()),
            ..Default::default()
        };
        spec.labels
            .insert("session_id".into(), "conv-unmapped".into());
        let mut rec = AgentRecord::new(spec, false, now);
        rec.reported_model = Some(ReportedModel {
            model: "Gemini Neon (XHigh)".into(),
            session: "conv-unmapped".into(),
            turn: "step-1".into(),
            observed_at: now,
            source: ReportSource::AntigravityHook,
        });
        let plan =
            plan_antigravity_reconnect(&rec, "conv-unmapped", Path::new("/opt/agy"), cli.path())
                .unwrap();
        assert_eq!(plan.spec.model, None);
        assert!(
            plan.unmapped_model_notice
                .as_deref()
                .is_some_and(|n| n.contains("Gemini Neon (XHigh)") && n.contains("current default"))
        );
        assert_eq!(
            plan.agy_arguments,
            ["--mode", "auto", "--conversation", "conv-unmapped"]
        );
    }
}
