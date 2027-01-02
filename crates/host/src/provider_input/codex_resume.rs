//! Reconstruct a recorded Codex launch for `agentdocker reconnect` and desktop
//! **Reconnect here**, keeping saved options (including `--yolo` as
//! `-c approval_policy="never" -c sandbox_mode="danger-full-access"`) without
//! replaying prompts or secrets.
use super::{CODEX_INPUT_ENV, codex_arguments};
use agentdocker_core::model_choice::{
    ReconnectModel, reconnect_model, unmapped_reconnect_model_notice,
};
use agentdocker_core::{AgentRecord, AgentSpec};
use std::{io, path::Path};

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// Top-level Codex config roots that represent permission overrides. Codex's
/// `--remote` TUI restores these from the thread's saved rollout and rejects
/// direct `-c` overrides on remote resume.
pub const CODEX_PERMISSION_CONFIG_ROOTS: &[&str] = &[
    "approval_policy",
    "approvals_reviewer",
    "default_permissions",
    "sandbox_mode",
    "sandbox_workspace_write",
    "permissions",
    "network",
];

/// If `key_value` (`key=value` passed to `-c`/`--config`) targets one of
/// [`CODEX_PERMISSION_CONFIG_ROOTS`] (including quoted spellings), returns that
/// root name.
pub fn codex_permission_override_root(key_value: &str) -> Option<&str> {
    let (key, _) = key_value.split_once('=')?;
    let root = key
        .trim()
        .split('.')
        .next()
        .unwrap_or_default()
        .trim()
        .trim_matches(['"', '\'']);
    CODEX_PERMISSION_CONFIG_ROOTS
        .iter()
        .copied()
        .find(|&candidate| candidate == root)
}

/// Extract the recorded Codex executable from either a managed `codex-input`
/// wrapper command or a direct/recorded native launch command.
pub fn codex_recorded_program(previous: &AgentSpec) -> Option<&str> {
    match previous.command.as_slice() {
        [_, sub, sep, program, ..]
            if sub == "codex-input" && sep == "--" && !program.is_empty() =>
        {
            Some(program.as_str())
        }
        [_, sub, flag, _uuid, sep, program, ..]
            if sub == "codex-input" && flag == "--resume" && sep == "--" && !program.is_empty() =>
        {
            Some(program.as_str())
        }
        [program, ..] if !program.is_empty() => Some(program.as_str()),
        _ => None,
    }
}

/// Extract the raw recorded provider arguments (everything after the Codex
/// executable), stripping any `codex-input` wrapper prefix.
fn recorded_raw_arguments(previous: &AgentSpec) -> &[String] {
    match previous.command.as_slice() {
        [_, sub, sep, _program, rest @ ..] if sub == "codex-input" && sep == "--" => rest,
        [_, sub, flag, _uuid, sep, _program, rest @ ..]
            if sub == "codex-input" && flag == "--resume" && sep == "--" =>
        {
            rest
        }
        [_program, rest @ ..] => rest,
        [] => &[],
    }
}

/// Split normalized `codex_arguments` output into `(non_permission,
/// permission_roots)` so foreground `codex-native --resume` can pass every
/// supported non-permission option while letting Codex restore saved thread
/// permissions from its rollout.
pub fn split_codex_remote_resume_options(
    options: &[String],
) -> io::Result<(Vec<String>, Vec<String>)> {
    let mut kept = Vec::new();
    let mut omitted_roots = Vec::new();
    let mut iter = options.iter();
    while let Some(flag) = iter.next() {
        if flag == "--strict-config" {
            kept.push(flag.clone());
            continue;
        }
        let Some(value) = iter.next() else {
            return Err(invalid("a recorded Codex option is missing its value"));
        };
        if matches!(flag.as_str(), "-c" | "--config")
            && let Some(root) = codex_permission_override_root(value)
        {
            if !omitted_roots.iter().any(|existing| existing == root) {
                omitted_roots.push(root.to_owned());
            }
            continue;
        }
        kept.push(flag.clone());
        kept.push(value.clone());
    }
    Ok((kept, omitted_roots))
}

/// Planned Codex reconnect: the daemon-supervised `codex-input` spec (for
/// `Request::ResumeSession` / App **Reconnect here** / `--detach`) plus the
/// split option sets for foreground `codex-native` reconnect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexReconnectPlan {
    pub spec: AgentSpec,
    /// Non-permission options safe to forward to foreground `codex-native --resume`.
    pub native_options: Vec<String>,
    /// Permission config roots (`approval_policy`, `sandbox_mode`, ...) that
    /// were recorded on the launch (e.g. from `--yolo`): passed directly on
    /// `codex-input` and restored from Codex's thread rollout on `codex-native`.
    pub rollout_permission_roots: Vec<String>,
    /// True when the ended record carried no recorded launch command (external
    /// launch), so provider defaults are used.
    pub used_defaults: bool,
    /// User-facing notice when a recorded model id could not be mapped to a
    /// safe CLI flag, so reconnect fell back to existing launch options.
    pub unmapped_model_notice: Option<String>,
}

fn codex_config_key_value(key_value: &str) -> Option<(&str, &str)> {
    let (key, value) = key_value.split_once('=')?;
    let key = key.trim().trim_matches(['"', '\'']);
    let value = value.trim().trim_matches(['"', '\'']);
    Some((key, value))
}

fn apply_codex_model_and_effort(
    normalized: Vec<String>,
    active_model: Option<(&str, &[String])>,
    recorded_effort: Option<&str>,
) -> io::Result<Vec<String>> {
    // Parse normalized `codex_arguments` pairs (`--strict-config` is a lone
    // flag; every other entry is `(flag, value)`).
    let mut entries: Vec<(String, Option<String>)> = Vec::new();
    let mut iter = normalized.into_iter();
    while let Some(flag) = iter.next() {
        if flag == "--strict-config" {
            entries.push((flag, None));
            continue;
        }
        let Some(value) = iter.next() else {
            return Err(invalid("a recorded Codex option is missing its value"));
        };
        entries.push((flag, Some(value)));
    }

    let is_config_key = |flag: &str, value: Option<&str>, target: &str| {
        matches!(flag, "-c" | "--config")
            && value
                .and_then(codex_config_key_value)
                .is_some_and(|(key, _)| key == target)
    };

    let keep_existing_model = active_model.is_some_and(|(model, _)| {
        let mut models = entries
            .iter()
            .filter(|(flag, value)| is_config_key(flag, value.as_deref(), "model"));
        matches!(
            models.next(),
            Some((_, Some(kv)))
                if codex_config_key_value(kv).is_some_and(|(_, val)| val == model)
        ) && models.next().is_none()
    });

    let mut result = Vec::new();
    let mut has_effort = false;
    for (flag, value) in entries {
        if is_config_key(&flag, value.as_deref(), "model")
            && active_model.is_some()
            && !keep_existing_model
        {
            continue;
        }
        if is_config_key(&flag, value.as_deref(), "model_reasoning_effort") {
            has_effort = true;
        }
        result.push(flag);
        if let Some(value) = value {
            result.push(value);
        }
    }
    if let Some((_, model_args)) = active_model
        && !keep_existing_model
    {
        result.extend(model_args.iter().cloned());
    }
    if !has_effort
        && let Some(effort) =
            recorded_effort.filter(|e| agentdocker_core::model_choice::plain_choice(e))
    {
        result.extend([
            "-c".to_owned(),
            format!("model_reasoning_effort={}", serde_json::json!(effort)),
        ]);
    }
    Ok(result)
}

/// Build a Codex reconnect plan from `previous`, validating the conversation
/// UUID, executable, CLI path, and recorded options, and restoring the
/// session's active model (`reported_model` for `session`, else its launch
/// model). Fails closed on unknown or malformed recorded options.
pub fn plan_codex_reconnect(
    previous: &AgentRecord,
    session: &str,
    program: &Path,
    cli: &Path,
) -> io::Result<CodexReconnectPlan> {
    let prev_spec = &previous.spec;
    if prev_spec.runtime != "codex"
        || !agentdocker_core::identity::plain_session_id(session)
        || uuid::Uuid::parse_str(session).is_err()
        || program.as_os_str().is_empty()
    {
        return Err(invalid(
            "Codex reconnect needs its recorded conversation UUID",
        ));
    }
    if !cli.is_absolute() || !cli.is_file() {
        return Err(invalid(
            "Codex reconnect requires the matching absolute AgentDocker CLI",
        ));
    }
    if prev_spec
        .env
        .get(CODEX_INPUT_ENV)
        .is_some_and(|value| value != "1")
    {
        return Err(invalid(
            "Codex reconnect conflicts with the supplied input-mode environment",
        ));
    }
    let used_defaults = prev_spec.command.is_empty();
    let raw = recorded_raw_arguments(prev_spec);
    let mapped = reconnect_model("codex", previous, session);
    let mut unmapped_model_notice = None;
    let active_model = match &mapped {
        ReconnectModel::Apply { model, args } => Some((model.as_str(), args.as_slice())),
        ReconnectModel::Unmapped { model } => {
            unmapped_model_notice = Some(unmapped_reconnect_model_notice("codex", model));
            None
        }
        ReconnectModel::None => None,
    };
    let recorded_effort = prev_spec
        .labels
        .get(agentdocker_core::model_choice::EFFORT_LABEL)
        .map(String::as_str);
    let normalized =
        apply_codex_model_and_effort(codex_arguments(raw)?, active_model, recorded_effort)?;
    let resolved_model = active_model
        .map(|(model, _)| model.to_owned())
        .or_else(|| agentdocker_core::model_choice::given_choices("codex", &normalized).0);
    let (native_options, rollout_permission_roots) =
        split_codex_remote_resume_options(&normalized)?;

    let cli_str = cli
        .to_str()
        .ok_or_else(|| invalid("AgentDocker CLI path is not valid UTF-8"))?;
    let mut command = vec![
        cli_str.to_owned(),
        "codex-input".to_owned(),
        "--resume".to_owned(),
        session.to_owned(),
        "--".to_owned(),
        program.to_string_lossy().into_owned(),
    ];
    command.extend(normalized);

    let mut env = prev_spec.env.clone();
    env.insert(CODEX_INPUT_ENV.to_owned(), "1".to_owned());

    let spec = AgentSpec {
        name: prev_spec.name.clone(),
        runtime: prev_spec.runtime.clone(),
        provider: prev_spec.provider.clone(),
        model: resolved_model,
        command,
        workdir: prev_spec.workdir.clone(),
        env,
        tty: true,
        ..Default::default()
    };

    Ok(CodexReconnectPlan {
        spec,
        native_options,
        rollout_permission_roots,
        used_defaults,
        unmapped_model_notice,
    })
}

/// Reconstruct a daemon-supervised `codex-input` reconnect spec for
/// `Request::ResumeSession` (desktop app **Reconnect here** and CLI
/// `--detach` / non-TTY).
pub fn reconnect_codex(
    previous: &AgentRecord,
    session: &str,
    program: &Path,
    cli: &Path,
) -> io::Result<AgentSpec> {
    Ok(plan_codex_reconnect(previous, session, program, cli)?.spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::evidence::{ReportSource, ReportedModel};
    use std::collections::BTreeMap;

    const THREAD: &str = "12345678-1234-4123-8123-123456789abc";
    const THREAD_B: &str = "87654321-4321-4321-8321-cba987654321";

    fn record(spec: AgentSpec) -> AgentRecord {
        AgentRecord::new(spec, false, chrono::Utc::now())
    }

    #[test]
    fn codex_reconnect_preserves_yolo_model_and_profile_env_on_managed_and_splits_for_native() {
        let cli = tempfile::NamedTempFile::new().unwrap();
        let previous = record(AgentSpec {
            name: "reviewer".into(),
            runtime: "codex".into(),
            command: vec![
                "/opt/codex".into(),
                "--yolo".into(),
                "--model".into(),
                "gpt-6-astra".into(),
                "--enable".into(),
                "some_feature".into(),
                "--strict-config".into(),
            ],
            env: BTreeMap::from([("CODEX_HOME".into(), "/private/codex-profile".into())]),
            workdir: Some("/work/app".into()),
            ..Default::default()
        });
        let plan =
            plan_codex_reconnect(&previous, THREAD, Path::new("/opt/codex"), cli.path()).unwrap();
        assert!(!plan.used_defaults);
        assert_eq!(plan.spec.model.as_deref(), Some("gpt-6-astra"));
        assert_eq!(plan.spec.env["CODEX_HOME"], "/private/codex-profile");
        assert_eq!(plan.spec.env[CODEX_INPUT_ENV], "1");
        assert!(plan.spec.tty);
        assert_eq!(
            plan.spec.command[1..],
            [
                "codex-input",
                "--resume",
                THREAD,
                "--",
                "/opt/codex",
                "-c",
                "approval_policy=\"never\"",
                "-c",
                "sandbox_mode=\"danger-full-access\"",
                "-c",
                "model=\"gpt-6-astra\"",
                "--enable",
                "some_feature",
                "--strict-config",
            ]
        );
        assert_eq!(
            plan.native_options,
            [
                "-c",
                "model=\"gpt-6-astra\"",
                "--enable",
                "some_feature",
                "--strict-config",
            ]
        );
        assert_eq!(
            plan.rollout_permission_roots,
            ["approval_policy", "sandbox_mode"]
        );
        // Re-reconnecting an already-wrapped codex-input spec does not double-wrap
        // or duplicate `-c model=`.
        let second = plan_codex_reconnect(
            &record(plan.spec.clone()),
            THREAD,
            Path::new("/opt/codex"),
            cli.path(),
        )
        .unwrap();
        assert_eq!(second.spec.command, plan.spec.command);
        assert_eq!(codex_recorded_program(&plan.spec), Some("/opt/codex"));
    }

    #[test]
    fn codex_reconnect_restores_each_sessions_reported_model_and_replaces_stale_launch_model() {
        let cli = tempfile::NamedTempFile::new().unwrap();
        let now = chrono::Utc::now();
        let make = |name: &str, thread: &str, model: &str| {
            let mut spec = AgentSpec {
                name: name.into(),
                runtime: "codex".into(),
                command: vec!["/opt/codex".into()],
                workdir: Some("/work/app".into()),
                ..Default::default()
            };
            spec.labels.insert("session_id".into(), thread.into());
            let mut rec = AgentRecord::new(spec, false, now);
            rec.reported_model = Some(ReportedModel {
                model: model.into(),
                session: thread.into(),
                turn: "turn-1".into(),
                observed_at: now,
                source: ReportSource::CodexHook,
            });
            rec
        };
        let a = make("codex-a", THREAD, "gpt-5.4");
        let b = make("codex-b", THREAD_B, "gpt-5.3-codex");

        for (first, second) in [(&a, &b), (&b, &a)] {
            let t1 = first.spec.labels["session_id"].as_str();
            let t2 = second.spec.labels["session_id"].as_str();
            let m1 = first.reported_model.as_ref().unwrap().model.as_str();
            let m2 = second.reported_model.as_ref().unwrap().model.as_str();
            let mut p1 =
                plan_codex_reconnect(first, t1, Path::new("/opt/codex"), cli.path()).unwrap();
            let mut p2 =
                plan_codex_reconnect(second, t2, Path::new("/opt/codex"), cli.path()).unwrap();
            assert_eq!(p1.spec.model.as_deref(), Some(m1));
            assert_eq!(p1.native_options, ["-c", &format!("model=\"{m1}\"")]);
            assert_eq!(p2.spec.model.as_deref(), Some(m2));
            assert_eq!(p2.native_options, ["-c", &format!("model=\"{m2}\"")]);
            agentdocker_core::model_choice::hold_to_command(&mut p1.spec).unwrap();
            agentdocker_core::model_choice::hold_to_command(&mut p2.spec).unwrap();
        }

        // Launched with `--model A` and `-c model=old`, later reported `B`:
        // replaces all stale model overrides with a single `-c model="B"` while
        // keeping other flags (`--yolo`, `--enable`) intact.
        let mut switched_spec = AgentSpec {
            name: "codex-switched".into(),
            runtime: "codex".into(),
            model: Some("gpt-5.2".into()),
            command: vec![
                "/opt/codex".into(),
                "--yolo".into(),
                "--model".into(),
                "gpt-5.2".into(),
                "-c".into(),
                "model=\"gpt-5.1\"".into(),
                "--enable".into(),
                "some_feature".into(),
            ],
            workdir: Some("/work/app".into()),
            ..Default::default()
        };
        switched_spec
            .labels
            .insert("session_id".into(), THREAD.into());
        let mut switched = AgentRecord::new(switched_spec, false, now);
        switched.reported_model = Some(ReportedModel {
            model: "gpt-5.4".into(),
            session: THREAD.into(),
            turn: "turn-8".into(),
            observed_at: now,
            source: ReportSource::CodexHook,
        });
        let mut plan =
            plan_codex_reconnect(&switched, THREAD, Path::new("/opt/codex"), cli.path()).unwrap();
        assert_eq!(plan.spec.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(
            plan.native_options,
            ["--enable", "some_feature", "-c", "model=\"gpt-5.4\""]
        );
        assert_eq!(
            plan.spec
                .command
                .iter()
                .filter(|w| w.starts_with("model="))
                .count(),
            1
        );
        agentdocker_core::model_choice::hold_to_command(&mut plan.spec).unwrap();

        // An unmapped reported model keeps today's launch options intact.
        let mut unmapped_spec = AgentSpec {
            name: "codex-unmapped".into(),
            runtime: "codex".into(),
            command: vec![
                "/opt/codex".into(),
                "--enable".into(),
                "some_feature".into(),
            ],
            workdir: Some("/work/app".into()),
            ..Default::default()
        };
        unmapped_spec
            .labels
            .insert("session_id".into(), THREAD.into());
        let mut unmapped = AgentRecord::new(unmapped_spec, false, now);
        unmapped.reported_model = Some(ReportedModel {
            model: "claude-opus-4-6[1m]".into(),
            session: THREAD.into(),
            turn: "turn-2".into(),
            observed_at: now,
            source: ReportSource::CodexHook,
        });
        let kept =
            plan_codex_reconnect(&unmapped, THREAD, Path::new("/opt/codex"), cli.path()).unwrap();
        assert_eq!(kept.spec.model, None);
        assert!(
            kept.unmapped_model_notice
                .as_deref()
                .is_some_and(|n| n.contains("claude-opus-4-6[1m]") && n.contains("current default"))
        );
        assert_eq!(kept.native_options, ["--enable", "some_feature"]);
    }

    #[test]
    fn codex_reconnect_marks_unrecorded_external_launches_as_defaults_and_rejects_bad_uuids() {
        let cli = tempfile::NamedTempFile::new().unwrap();
        let previous = record(AgentSpec {
            name: "codex-1".into(),
            runtime: "codex".into(),
            workdir: Some("/work/app".into()),
            ..Default::default()
        });
        let plan = plan_codex_reconnect(&previous, THREAD, Path::new("codex"), cli.path()).unwrap();
        assert!(plan.used_defaults);
        assert!(plan.native_options.is_empty());
        assert!(plan.rollout_permission_roots.is_empty());
        assert_eq!(
            plan.spec.command[1..],
            ["codex-input", "--resume", THREAD, "--", "codex"]
        );

        for bad in [
            "",
            "not-a-uuid",
            "--yolo",
            "12345678-1234-4123-8123-123456789ab\n",
        ] {
            assert!(
                plan_codex_reconnect(&previous, bad, Path::new("codex"), cli.path()).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn codex_reconnect_fails_closed_on_unknown_recorded_options() {
        let cli = tempfile::NamedTempFile::new().unwrap();
        let previous = record(AgentSpec {
            name: "codex-1".into(),
            runtime: "codex".into(),
            command: vec!["codex".into(), "--unknown-flag".into(), "secret".into()],
            workdir: Some("/work/app".into()),
            ..Default::default()
        });
        assert!(plan_codex_reconnect(&previous, THREAD, Path::new("codex"), cli.path()).is_err());
    }
}
