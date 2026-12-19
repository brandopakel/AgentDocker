//! Reconstruct a recorded Codex launch for `agentdocker reconnect` and desktop
//! **Reconnect here**, keeping saved options (including `--yolo` as
//! `-c approval_policy="never" -c sandbox_mode="danger-full-access"`) without
//! replaying prompts or secrets.
use super::{CODEX_INPUT_ENV, codex_arguments};
use agentdocker_core::AgentSpec;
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
}

/// Build a Codex reconnect plan from `previous`, validating the conversation
/// UUID, executable, CLI path, and recorded options. Fails closed on unknown
/// or malformed recorded options.
pub fn plan_codex_reconnect(
    previous: &AgentSpec,
    session: &str,
    program: &Path,
    cli: &Path,
) -> io::Result<CodexReconnectPlan> {
    if previous.runtime != "codex"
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
    if previous
        .env
        .get(CODEX_INPUT_ENV)
        .is_some_and(|value| value != "1")
    {
        return Err(invalid(
            "Codex reconnect conflicts with the supplied input-mode environment",
        ));
    }
    let used_defaults = previous.command.is_empty();
    let raw = recorded_raw_arguments(previous);
    let normalized = codex_arguments(raw)?;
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

    let mut env = previous.env.clone();
    env.insert(CODEX_INPUT_ENV.to_owned(), "1".to_owned());

    let spec = AgentSpec {
        name: previous.name.clone(),
        runtime: previous.runtime.clone(),
        provider: previous.provider.clone(),
        model: previous.model.clone(),
        command,
        workdir: previous.workdir.clone(),
        env,
        tty: true,
        ..Default::default()
    };

    Ok(CodexReconnectPlan {
        spec,
        native_options,
        rollout_permission_roots,
        used_defaults,
    })
}

/// Reconstruct a daemon-supervised `codex-input` reconnect spec for
/// `Request::ResumeSession` (desktop app **Reconnect here** and CLI
/// `--detach` / non-TTY).
pub fn reconnect_codex(
    previous: &AgentSpec,
    session: &str,
    program: &Path,
    cli: &Path,
) -> io::Result<AgentSpec> {
    Ok(plan_codex_reconnect(previous, session, program, cli)?.spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const THREAD: &str = "12345678-1234-4123-8123-123456789abc";

    #[test]
    fn codex_reconnect_preserves_yolo_model_and_profile_env_on_managed_and_splits_for_native() {
        let cli = tempfile::NamedTempFile::new().unwrap();
        let previous = AgentSpec {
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
        };
        let plan =
            plan_codex_reconnect(&previous, THREAD, Path::new("/opt/codex"), cli.path()).unwrap();
        assert!(!plan.used_defaults);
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
        // Re-reconnecting an already-wrapped codex-input spec does not double-wrap.
        let second =
            plan_codex_reconnect(&plan.spec, THREAD, Path::new("/opt/codex"), cli.path()).unwrap();
        assert_eq!(second.spec.command, plan.spec.command);
        assert_eq!(codex_recorded_program(&plan.spec), Some("/opt/codex"));
    }

    #[test]
    fn codex_reconnect_marks_unrecorded_external_launches_as_defaults_and_rejects_bad_uuids() {
        let cli = tempfile::NamedTempFile::new().unwrap();
        let previous = AgentSpec {
            name: "codex-1".into(),
            runtime: "codex".into(),
            workdir: Some("/work/app".into()),
            ..Default::default()
        };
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
        let previous = AgentSpec {
            name: "codex-1".into(),
            runtime: "codex".into(),
            command: vec!["codex".into(), "--unknown-flag".into(), "secret".into()],
            workdir: Some("/work/app".into()),
            ..Default::default()
        };
        assert!(plan_codex_reconnect(&previous, THREAD, Path::new("codex"), cli.path()).is_err());
    }
}
