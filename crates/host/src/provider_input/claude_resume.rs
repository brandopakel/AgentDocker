//! Reconstruct a recorded interactive launch without replaying its first input.
use super::{CLAUDE_CHANNEL_ENV, enable_claude_channel};
use agentdocker_core::model_choice::{
    ReconnectModel, preserve_claude_context_window, reconnect_model, reconnect_model_args,
    unmapped_reconnect_model_notice,
};
use agentdocker_core::{AgentRecord, AgentSpec};
use std::{io, path::Path};

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Planned Claude Code reconnect: the reconstructed channel-enabled `AgentSpec`
/// plus metadata for CLI stderr / desktop toast notices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeReconnectPlan {
    pub spec: AgentSpec,
    /// True when the ended record carried no recorded launch command.
    pub used_defaults: bool,
    /// User-facing notice when a recorded model id could not be mapped to a
    /// safe CLI flag, so reconnect fell back to existing launch options.
    pub unmapped_model_notice: Option<String>,
}

/// Build a Claude Code reconnect plan from `previous`, preserving recorded
/// options, explicit environment, and the session's active model
/// (`reported_model` for `session`, else its launch model — keeping any `[…]`
/// context-window suffix from launch or Claude `settings.json` when the base
/// model matches).
pub fn plan_claude_reconnect(
    previous: &AgentRecord,
    session: &str,
    program: &Path,
    cli: &Path,
) -> io::Result<ClaudeReconnectPlan> {
    let prev_spec = &previous.spec;
    if prev_spec.runtime != "claude-code"
        || !agentdocker_core::identity::plain_session_id(session)
        || program.as_os_str().is_empty()
    {
        return Err(invalid("Claude reconnect needs its recorded conversation"));
    }
    let parsed = parse_resume_options(prev_spec)?;
    let used_defaults = prev_spec.command.is_empty();
    let mapped = reconnect_model("claude-code", previous, session);
    let mut unmapped_model_notice = None;
    let resolved_choice: Option<(String, Vec<String>)> = match mapped {
        ReconnectModel::Apply { model, args } => {
            // Claude's transcript Stop hook reports the bare API model id
            // without context-window suffixes like `[1m]`. Preserve a `[…]`
            // suffix from the recorded launch `--model`, `spec.model`, or the
            // session's Claude `settings.json` whenever the base model matches
            // so a 1M conversation is never downgraded to the smaller window.
            let launch_flag_model = parsed
                .iter()
                .rev()
                .find(|opt| opt.flag == "--model")
                .and_then(|opt| opt.value);
            let settings_model = crate::models::claude_settings_model_for_env(&prev_spec.env);
            let mut candidates: Vec<&str> = Vec::new();
            if let Some(m) = launch_flag_model {
                candidates.push(m);
            }
            if let Some(m) = prev_spec.model.as_deref() {
                candidates.push(m);
            }
            if let Some(m) = settings_model.as_deref() {
                candidates.push(m);
            }
            let preserved = preserve_claude_context_window(&model, &candidates);
            if preserved == model {
                Some((model, args))
            } else if let Some(preserved_args) = reconnect_model_args("claude-code", &preserved) {
                Some((preserved, preserved_args))
            } else {
                Some((model, args))
            }
        }
        ReconnectModel::Unmapped { model } => {
            unmapped_model_notice = Some(unmapped_reconnect_model_notice("claude-code", &model));
            None
        }
        ReconnectModel::None => None,
    };
    let active_model = resolved_choice
        .as_ref()
        .map(|(model, args)| (model.as_str(), args.as_slice()));
    let recorded_effort = prev_spec
        .labels
        .get(agentdocker_core::model_choice::EFFORT_LABEL)
        .map(String::as_str);
    let kept = apply_parsed_resume_options(parsed, active_model, recorded_effort);
    let resolved_model = active_model
        .map(|(model, _)| model.to_owned())
        .or_else(|| agentdocker_core::model_choice::given_choices("claude-code", &kept).0);
    let mut command = vec![program.to_string_lossy().into_owned()];
    command.extend(kept);
    command.extend(["--resume".into(), session.into()]);
    let mut spec = AgentSpec {
        name: prev_spec.name.clone(),
        runtime: prev_spec.runtime.clone(),
        provider: prev_spec.provider.clone(),
        model: resolved_model,
        command,
        workdir: prev_spec.workdir.clone(),
        env: prev_spec.env.clone(),
        tty: true,
        ..Default::default()
    };
    // Reconnect explicitly opts into the channel, including a formerly plain
    // session. Other explicitly recorded environment values are retained.
    spec.env.remove(CLAUDE_CHANNEL_ENV);
    enable_claude_channel(&mut spec, cli)?;
    Ok(ClaudeReconnectPlan {
        spec,
        used_defaults,
        unmapped_model_notice,
    })
}

/// Resume with the recorded options, explicit environment, and the session's
/// active model (`reported_model` for `session`, else its launch model), using
/// the caller's selected executable and current AgentDocker channel.
pub fn reconnect_claude(
    previous: &AgentRecord,
    session: &str,
    program: &Path,
    cli: &Path,
) -> io::Result<AgentSpec> {
    Ok(plan_claude_reconnect(previous, session, program, cli)?.spec)
}

/// Build a sanitized `[program, ...kept_options]` command suitable for
/// recording in `Request::PrepareLaunch`. Strips initial prompts and session
/// selectors, refuses `--settings` snapshots, and returns `None` if an option
/// is unsupported or ambiguous so nothing unsafe is recorded.
pub fn sanitize_claude_launch_command(program: &Path, user_args: &[String]) -> Option<Vec<String>> {
    if program.as_os_str().is_empty() {
        return None;
    }
    let mut command = vec![program.to_string_lossy().into_owned()];
    command.extend(user_args.iter().cloned());
    let temp = AgentSpec {
        runtime: "claude-code".into(),
        command,
        ..Default::default()
    };
    let kept = resume_options(&temp).ok()?;
    if kept
        .iter()
        .any(|word| word == "--settings" || word.starts_with("--settings="))
    {
        return None;
    }
    let mut sanitized = vec![program.to_string_lossy().into_owned()];
    sanitized.extend(kept);
    Some(sanitized)
}

/// Strip only the exact channel prefix that our launcher owns. A changed or
/// additional MCP configuration must not silently disappear on reconnect.
fn recorded_arguments(previous: &AgentSpec) -> io::Result<&[String]> {
    let arguments = previous.command.get(1..).unwrap_or_default();
    if arguments.first().is_none_or(|arg| arg != "--mcp-config") {
        return Ok(arguments);
    }
    if previous
        .env
        .get(CLAUDE_CHANNEL_ENV)
        .is_none_or(|v| v != "1")
        || arguments.len() < 4
        || arguments[2] != "--dangerously-load-development-channels"
        || arguments[3] != "server:agentdocker"
    {
        return Err(invalid(
            "Cannot reconstruct the recorded Claude MCP configuration",
        ));
    }
    let config: serde_json::Value = serde_json::from_str(&arguments[1])
        .map_err(|_| invalid("Cannot reconstruct the recorded Claude MCP configuration"))?;
    let executable = config["mcpServers"]["agentdocker"]["command"]
        .as_str()
        .filter(|value| Path::new(value).is_absolute())
        .ok_or_else(|| invalid("Cannot reconstruct the recorded Claude MCP configuration"))?;
    let expected = serde_json::json!({"mcpServers":{"agentdocker":{
        "type":"stdio", "command":executable,
        "args":["mcp","--runtime","claude-code","--claude-channel"]
    }}});
    if config != expected {
        return Err(invalid(
            "Cannot reconstruct the recorded Claude MCP configuration",
        ));
    }
    Ok(&arguments[4..])
}

#[derive(Clone, Copy)]
enum Arity {
    Flag,
    Required,
    Optional,
    Many,
}

/// Known option arities keep prompt-looking values inside their own options.
/// Guessing an unknown option's arity could discard a permission restriction or
/// mistake its value for the old prompt, so unsupported launches fail closed.
fn option(flag: &str) -> io::Result<(Arity, bool)> {
    use Arity::*;
    Ok(match flag {
        "--resume" | "-r" | "--from-pr" | "--teleport" => (Optional, false),
        "--session-id" => (Required, false),
        "--continue" | "-c" | "--fork-session" => (Flag, false),
        "--agent"
        | "--agents"
        | "--append-system-prompt"
        | "--append-system-prompt-file"
        | "--system-prompt"
        | "--system-prompt-file"
        | "--autocompact"
        | "--debug-file"
        | "--effort"
        | "--fallback-model"
        | "--model"
        | "--name"
        | "-n"
        | "--permission-mode"
        | "--permission-prompt-tool"
        | "--permission-prompts"
        | "--plugin-dir"
        | "--plugin-url"
        | "--remote-control-session-name-prefix"
        | "--setting-sources"
        | "--settings"
        | "--system-prompt-snapshot"
        | "--max-budget-usd"
        | "--max-turns"
        | "--json-schema" => (Required, true),
        "--add-dir" | "--allowedTools" | "--allowed-tools" | "--disallowedTools"
        | "--disallowed-tools" | "--tools" | "--betas" => (Many, true),
        "--allow-dangerously-skip-permissions"
        | "--dangerously-skip-permissions"
        | "--ax-screen-reader"
        | "--bare"
        | "--brief"
        | "--chrome"
        | "--no-chrome"
        | "--disable-slash-commands"
        | "--exclude-dynamic-system-prompt-sections"
        | "--ide"
        | "--restricted"
        | "--safe-mode"
        | "--strict-mcp-config"
        | "--verbose" => (Flag, true),
        "--debug" | "-d" | "--prompt-suggestions" | "--remote-control" => (Optional, true),
        _ => {
            return Err(invalid(
                "Cannot safely reconstruct this Claude launch: an unsupported option is recorded; resume it explicitly with its original configuration",
            ));
        }
    })
}

struct KeptOption<'a> {
    flag: &'a str,
    value: Option<&'a str>,
    tokens: &'a [String],
}

/// Preserve option order and exact values; discard the single initial prompt
/// and old session selectors. Never include prompt/option values in errors.
fn parse_resume_options(previous: &AgentSpec) -> io::Result<Vec<KeptOption<'_>>> {
    let args = recorded_arguments(previous)?;
    let mut retained = Vec::new();
    let mut index = 0;
    let mut prompt = false;
    while let Some(argument) = args.get(index) {
        if argument == "--" {
            let remaining = args.len() - index - 1;
            if remaining > usize::from(!prompt) {
                return Err(invalid(
                    "Cannot safely reconstruct multiple Claude prompt arguments",
                ));
            }
            break;
        }
        if !argument.starts_with('-') || argument == "-" {
            if prompt {
                return Err(invalid(
                    "Cannot safely reconstruct multiple Claude prompt arguments",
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
                    "Cannot safely reconstruct a Claude flag with a value",
                ));
            }
            Arity::Required if inline.is_none() => {
                let Some(next) = args.get(index) else {
                    return Err(invalid("A recorded Claude option is missing its value"));
                };
                index += 1;
                Some(next.as_str())
            }
            Arity::Optional if inline.is_none() => {
                if let Some(next) = args
                    .get(index)
                    .filter(|value| !value.starts_with('-') || value.as_str() == "-")
                {
                    index += 1;
                    Some(next.as_str())
                } else {
                    None
                }
            }
            Arity::Many if inline.is_none() => {
                // Claude's bundled parser consumes one required value even
                // when it starts with '-'. Only the later values stop at an
                // option. In contrast, --tools=value does NOT activate
                // variadic consumption: the following operand is the prompt.
                if index == args.len() {
                    return Err(invalid("A recorded Claude option is missing its values"));
                }
                index += 1;
                while args
                    .get(index)
                    .is_some_and(|value| !value.starts_with('-') || value == "-")
                {
                    index += 1;
                }
                None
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

fn resume_options(previous: &AgentSpec) -> io::Result<Vec<String>> {
    Ok(parse_resume_options(previous)?
        .into_iter()
        .flat_map(|opt| opt.tokens.iter().cloned())
        .collect())
}

fn apply_parsed_resume_options(
    parsed: Vec<KeptOption<'_>>,
    active_model: Option<(&str, &[String])>,
    recorded_effort: Option<&str>,
) -> Vec<String> {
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
        && let Some(effort) =
            recorded_effort.filter(|e| agentdocker_core::model_choice::plain_choice(e))
    {
        retained.extend(["--effort".to_owned(), effort.to_owned()]);
    }
    retained
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::evidence::{ReportSource, ReportedModel};
    use std::collections::BTreeMap;

    fn record(spec: AgentSpec) -> AgentRecord {
        AgentRecord::new(spec, false, chrono::Utc::now())
    }

    fn launch(args: &[&str]) -> AgentSpec {
        AgentSpec {
            runtime: "claude-code".into(),
            command: std::iter::once("claude")
                .chain(args.iter().copied())
                .map(str::to_owned)
                .collect(),
            tty: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_conversation_selector_cannot_become_a_provider_option() {
        let cli = tempfile::NamedTempFile::new().unwrap();
        let previous = record(launch(&["--permission-mode", "plan"]));
        for session in [
            "",
            "--permission-mode=bypassPermissions",
            "-c",
            "private\nselector",
            "private\0selector",
        ] {
            let error =
                reconnect_claude(&previous, session, Path::new("claude"), cli.path()).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(
                error.to_string(),
                "Claude reconnect needs its recorded conversation"
            );
        }
    }

    #[test]
    fn reconnect_preserves_restrictions_values_environment_and_one_channel() {
        let old_cli = tempfile::NamedTempFile::new().unwrap();
        let new_cli = tempfile::NamedTempFile::new().unwrap();
        let mut previous = launch(&[
            "--strict-mcp-config",
            "--permission-mode",
            "dontAsk",
            "--tools",
            "",
            "--allowedTools",
            "mcp__agentdocker__send_message",
            "mcp__agentdocker__list_agents",
            "--disallowed-tools=Write,Edit",
            "--settings",
            "{\"permissions\":{\"defaultMode\":\"plan\"}}",
            "--append-system-prompt",
            "--resume is text here, not a selector",
            "--model",
            "fixture-model",
            "--session-id",
            "old-session",
            "--",
            "initial input must not run again",
        ]);
        previous.env =
            BTreeMap::from([("CLAUDE_CONFIG_DIR".into(), "/private/test-profile".into())]);
        let original_options = previous.command[1..previous.command.len() - 4].to_vec();
        enable_claude_channel(&mut previous, old_cli.path()).unwrap();
        let before = previous.clone();
        let next = reconnect_claude(
            &record(previous.clone()),
            "bound-session",
            Path::new("chosen-claude"),
            new_cli.path(),
        )
        .unwrap();
        assert_eq!(previous, before);
        assert_eq!(next.command[0], "chosen-claude");
        assert_eq!(next.env, previous.env);
        assert_eq!(next.model.as_deref(), Some("fixture-model"));
        assert_eq!(&next.command[5..next.command.len() - 2], original_options);
        assert_eq!(
            &next.command[next.command.len() - 2..],
            ["--resume", "bound-session"]
        );
        assert_eq!(
            next.command.iter().filter(|a| *a == "--mcp-config").count(),
            1
        );
        assert!(!next.command.iter().any(|a| a.contains("initial input")));
        assert!(
            next.command[2]
                .contains(&serde_json::to_string(&new_cli.path().to_string_lossy()).unwrap())
        );
    }

    #[test]
    fn session_selection_and_forking_never_survive_reconnect() {
        let previous = launch(&[
            "first prompt",
            "-c",
            "--fork-session",
            "-r",
            "old",
            "--resume=other",
            "--session-id=fresh",
            "--from-pr",
            "123",
            "--teleport",
            "remote",
            "--verbose",
        ]);
        assert_eq!(resume_options(&previous).unwrap(), ["--verbose"]);
    }

    #[test]
    fn option_values_are_not_reinterpreted_as_prompts_or_selectors() {
        let previous = launch(&[
            "--system-prompt",
            "--resume",
            "--tools=Read",
            "--debug=hooks",
            "--permission-mode=plan",
            "--",
            "--secret-looking-initial-prompt",
        ]);
        assert_eq!(
            resume_options(&previous).unwrap(),
            previous.command[1..previous.command.len() - 2]
        );
        assert_eq!(
            resume_options(&launch(&["--tools", "", "--resume", "old"])).unwrap(),
            ["--tools", ""]
        );
    }

    #[test]
    fn an_inline_variadic_value_does_not_absorb_the_original_prompt() {
        for flag in [
            "--tools",
            "--allowedTools",
            "--disallowed-tools",
            "--add-dir",
            "--betas",
        ] {
            let inline = format!("{flag}=fixture-value");
            let previous = launch(&[&inline, "original prompt", "--permission-mode", "plan"]);
            assert_eq!(
                resume_options(&previous).unwrap(),
                [inline, "--permission-mode".into(), "plan".into()]
            );
        }
    }

    #[test]
    fn the_first_separate_variadic_value_can_start_with_a_dash() {
        let previous = launch(&[
            "--add-dir",
            "-fixture-dir",
            "second-dir",
            "--permission-mode",
            "plan",
            "--",
            "original prompt",
        ]);
        assert_eq!(
            resume_options(&previous).unwrap(),
            [
                "--add-dir",
                "-fixture-dir",
                "second-dir",
                "--permission-mode",
                "plan"
            ]
        );
    }

    #[test]
    fn ambiguous_launches_refuse_without_disclosing_values_or_mutating_record() {
        for args in [
            vec!["--unknown", "private-value"],
            vec!["--permission-mode"],
            vec!["--tools"],
            vec!["--verbose=private-value"],
            vec!["first", "second"],
            vec!["first", "--", "second"],
            vec!["--", "first", "second"],
            vec!["--mcp-config", "private-value"],
        ] {
            let previous = launch(&args);
            let before = previous.clone();
            let error = resume_options(&previous).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(!error.to_string().contains("private-value"));
            assert_eq!(previous, before);
        }
    }

    #[test]
    fn modified_channel_configuration_cannot_be_silently_replaced() {
        let cli = tempfile::NamedTempFile::new().unwrap();
        let mut previous = launch(&[]);
        enable_claude_channel(&mut previous, cli.path()).unwrap();
        let mut config: serde_json::Value = serde_json::from_str(&previous.command[2]).unwrap();
        config["mcpServers"]["other"] = serde_json::json!({"command":"private-value"});
        previous.command[2] = config.to_string();
        let error = resume_options(&previous).unwrap_err();
        assert!(!error.to_string().contains("private-value"));
    }

    #[test]
    fn externally_registered_session_without_a_command_has_no_options_to_invent() {
        let previous = AgentSpec {
            runtime: "claude-code".into(),
            ..Default::default()
        };
        assert!(resume_options(&previous).unwrap().is_empty());
    }

    #[test]
    fn reconnect_can_enable_a_previously_disabled_channel_without_losing_the_profile() {
        let cli = tempfile::NamedTempFile::new().unwrap();
        let mut previous = launch(&["--permission-mode", "plan"]);
        previous.env.insert(CLAUDE_CHANNEL_ENV.into(), "0".into());
        previous
            .env
            .insert("CLAUDE_CONFIG_DIR".into(), "private-profile".into());
        let resumed = reconnect_claude(
            &record(previous.clone()),
            "original",
            Path::new("claude"),
            cli.path(),
        )
        .unwrap();
        assert_eq!(resumed.env[CLAUDE_CHANNEL_ENV], "1");
        assert_eq!(resumed.env["CLAUDE_CONFIG_DIR"], "private-profile");
        assert_eq!(previous.env[CLAUDE_CHANNEL_ENV], "0");
    }

    #[test]
    fn claude_reconnect_restores_each_sessions_reported_model_and_replaces_stale_launch_model() {
        let cli = tempfile::NamedTempFile::new().unwrap();
        let empty_cfg = tempfile::tempdir().unwrap();
        let empty_cfg_str = empty_cfg.path().to_string_lossy().into_owned();
        let now = chrono::Utc::now();
        let make = |name: &str, sid: &str, model: &str| {
            let mut spec = launch(&[]);
            spec.name = name.into();
            spec.env
                .insert("CLAUDE_CONFIG_DIR".into(), empty_cfg_str.clone());
            spec.labels.insert("session_id".into(), sid.into());
            let mut rec = AgentRecord::new(spec, false, now);
            rec.reported_model = Some(ReportedModel {
                model: model.into(),
                session: sid.into(),
                turn: "msg-1".into(),
                observed_at: now,
                source: ReportSource::ClaudeHook,
            });
            rec
        };
        let product = make("product", "sess-product", "claude-sonnet-4-6");
        let reviewer = make("reviewer", "sess-reviewer", "claude-opus-4-6");

        for (first, second) in [(&product, &reviewer), (&reviewer, &product)] {
            let s1 = first.spec.labels["session_id"].as_str();
            let s2 = second.spec.labels["session_id"].as_str();
            let m1 = first.reported_model.as_ref().unwrap().model.as_str();
            let m2 = second.reported_model.as_ref().unwrap().model.as_str();
            let r1 = reconnect_claude(first, s1, Path::new("claude"), cli.path()).unwrap();
            let r2 = reconnect_claude(second, s2, Path::new("claude"), cli.path()).unwrap();
            assert_eq!(r1.model.as_deref(), Some(m1));
            assert_eq!(&r1.command[5..], ["--model", m1, "--resume", s1]);
            assert_eq!(r2.model.as_deref(), Some(m2));
            assert_eq!(&r2.command[5..], ["--model", m2, "--resume", s2]);
        }

        // Launched with `--model sonnet` (plus an option value containing `--model`)
        // and later reported `claude-opus-4-6`: replaces stale `--model sonnet` once
        // without touching `--append-system-prompt`'s literal value.
        let mut switched_spec = launch(&[
            "--model",
            "sonnet",
            "--append-system-prompt",
            "--model literal-value",
            "--model=haiku",
        ]);
        switched_spec.model = Some("sonnet".into());
        switched_spec
            .env
            .insert("CLAUDE_CONFIG_DIR".into(), empty_cfg_str.clone());
        switched_spec
            .labels
            .insert("session_id".into(), "sess-switched".into());
        let mut switched = AgentRecord::new(switched_spec, false, now);
        switched.reported_model = Some(ReportedModel {
            model: "claude-opus-4-6".into(),
            session: "sess-switched".into(),
            turn: "msg-9".into(),
            observed_at: now,
            source: ReportSource::ClaudeHook,
        });
        let resumed =
            reconnect_claude(&switched, "sess-switched", Path::new("claude"), cli.path()).unwrap();
        assert_eq!(resumed.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(
            &resumed.command[5..],
            [
                "--append-system-prompt",
                "--model literal-value",
                "--model",
                "claude-opus-4-6",
                "--resume",
                "sess-switched",
            ]
        );

        // An unmapped reported model leaves existing launch options intact and
        // returns an actionable notice for CLI stderr / desktop toast.
        let mut unmapped_spec = launch(&["--permission-mode", "plan"]);
        unmapped_spec
            .labels
            .insert("session_id".into(), "sess-unmapped".into());
        let mut unmapped = AgentRecord::new(unmapped_spec, false, now);
        unmapped.reported_model = Some(ReportedModel {
            model: "<synthetic>".into(),
            session: "sess-unmapped".into(),
            turn: "msg-2".into(),
            observed_at: now,
            source: ReportSource::ClaudeHook,
        });
        let kept =
            plan_claude_reconnect(&unmapped, "sess-unmapped", Path::new("claude"), cli.path())
                .unwrap();
        assert_eq!(kept.spec.model, None);
        assert!(
            kept.unmapped_model_notice
                .as_deref()
                .is_some_and(|n| n.contains("<synthetic>") && n.contains("current default"))
        );
        assert_eq!(
            &kept.spec.command[5..],
            ["--permission-mode", "plan", "--resume", "sess-unmapped"]
        );
    }

    #[test]
    fn claude_reconnect_preserves_1m_context_window_from_launch_or_settings() {
        let cli = tempfile::NamedTempFile::new().unwrap();
        let now = chrono::Utc::now();

        // 1. Launched with `--model claude-opus-4-6[1m]`, transcript Stop hook
        //    reports bare `claude-opus-4-6`: reconnect keeps `[1m]` without
        //    downgrading or duplicating `--model`.
        let mut launched_1m_spec = launch(&["--model", "claude-opus-4-6[1m]"]);
        launched_1m_spec
            .labels
            .insert("session_id".into(), "sess-1m-launch".into());
        let mut launched_1m = AgentRecord::new(launched_1m_spec, false, now);
        launched_1m.reported_model = Some(ReportedModel {
            model: "claude-opus-4-6".into(),
            session: "sess-1m-launch".into(),
            turn: "msg-1".into(),
            observed_at: now,
            source: ReportSource::ClaudeHook,
        });
        let resumed = reconnect_claude(
            &launched_1m,
            "sess-1m-launch",
            Path::new("claude"),
            cli.path(),
        )
        .unwrap();
        assert_eq!(resumed.model.as_deref(), Some("claude-opus-4-6[1m]"));
        assert_eq!(
            &resumed.command[5..],
            [
                "--model",
                "claude-opus-4-6[1m]",
                "--resume",
                "sess-1m-launch"
            ]
        );

        // 2. Launched with alias `--model opus[1m]`, Stop reports bare
        //    `claude-opus-4-6`: reconnect pins to `claude-opus-4-6[1m]`.
        let mut alias_1m_spec = launch(&["--model", "opus[1m]"]);
        alias_1m_spec
            .labels
            .insert("session_id".into(), "sess-1m-alias".into());
        let mut alias_1m = AgentRecord::new(alias_1m_spec, false, now);
        alias_1m.reported_model = Some(ReportedModel {
            model: "claude-opus-4-6".into(),
            session: "sess-1m-alias".into(),
            turn: "msg-2".into(),
            observed_at: now,
            source: ReportSource::ClaudeHook,
        });
        let resumed_alias =
            reconnect_claude(&alias_1m, "sess-1m-alias", Path::new("claude"), cli.path()).unwrap();
        assert_eq!(resumed_alias.model.as_deref(), Some("claude-opus-4-6[1m]"));
        assert_eq!(
            &resumed_alias.command[5..],
            [
                "--model",
                "claude-opus-4-6[1m]",
                "--resume",
                "sess-1m-alias"
            ]
        );

        // 3. No launch `--model` flag: 1M window came from Claude `settings.json`
        //    (`CLAUDE_CONFIG_DIR/settings.json`), and Stop reports bare
        //    `claude-opus-4-6`: reconnect preserves `[1m]` when base models match.
        let cfg_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            cfg_dir.path().join("settings.json"),
            r#"{"model":"claude-opus-4-6[1m]"}"#,
        )
        .unwrap();
        let mut settings_1m_spec = launch(&[]);
        settings_1m_spec.env.insert(
            "CLAUDE_CONFIG_DIR".into(),
            cfg_dir.path().to_string_lossy().into_owned(),
        );
        settings_1m_spec
            .labels
            .insert("session_id".into(), "sess-1m-settings".into());
        let mut settings_1m = AgentRecord::new(settings_1m_spec, false, now);
        settings_1m.reported_model = Some(ReportedModel {
            model: "claude-opus-4-6".into(),
            session: "sess-1m-settings".into(),
            turn: "msg-3".into(),
            observed_at: now,
            source: ReportSource::ClaudeHook,
        });
        let resumed_settings = reconnect_claude(
            &settings_1m,
            "sess-1m-settings",
            Path::new("claude"),
            cli.path(),
        )
        .unwrap();
        assert_eq!(
            resumed_settings.model.as_deref(),
            Some("claude-opus-4-6[1m]")
        );
        assert_eq!(
            &resumed_settings.command[5..],
            [
                "--model",
                "claude-opus-4-6[1m]",
                "--resume",
                "sess-1m-settings"
            ]
        );

        // 4. When `settings.json` names a DIFFERENT model (`claude-sonnet-4-6[1m]`),
        //    its `[1m]` suffix is not grafted onto `claude-opus-4-6`.
        std::fs::write(
            cfg_dir.path().join("settings.json"),
            r#"{"model":"claude-sonnet-4-6[1m]"}"#,
        )
        .unwrap();
        let resumed_other = reconnect_claude(
            &settings_1m,
            "sess-1m-settings",
            Path::new("claude"),
            cli.path(),
        )
        .unwrap();
        assert_eq!(resumed_other.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(
            &resumed_other.command[5..],
            ["--model", "claude-opus-4-6", "--resume", "sess-1m-settings"]
        );
    }

    #[test]
    fn sanitize_claude_launch_command_strips_prompts_and_refuses_settings_snapshots() {
        let kept = sanitize_claude_launch_command(
            Path::new("/opt/claude"),
            &[
                "--model".into(),
                "claude-sonnet".into(),
                "--permission-mode".into(),
                "plan".into(),
                "--resume".into(),
                "old-session".into(),
                "do not persist initial prompt".into(),
            ],
        )
        .unwrap();
        assert_eq!(
            kept,
            [
                "/opt/claude",
                "--model",
                "claude-sonnet",
                "--permission-mode",
                "plan"
            ]
        );
        assert!(
            sanitize_claude_launch_command(
                Path::new("/opt/claude"),
                &["--settings".into(), "{\"permissions\":{}}".into()],
            )
            .is_none(),
            "settings snapshots must never be persisted via PrepareLaunch"
        );
        assert!(
            sanitize_claude_launch_command(
                Path::new("/opt/claude"),
                &["--unknown-flag".into(), "secret".into()],
            )
            .is_none()
        );
    }
}
