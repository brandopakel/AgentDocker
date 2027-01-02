//! The model and effort a person picks when launching a provider's CLI,
//! and the arguments that carry them. What a machine offers is read by the
//! host crate; this is the pure part.

use serde::{Deserialize, Serialize};

/// The label that keeps the effort a session was launched with; its model
/// is `AgentSpec::model`.
pub const EFFORT_LABEL: &str = "effort";

/// Claude Code's `--effort` levels.
pub const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// Codex's `model_reasoning_effort` levels, every one any of its models
/// takes; which of them one model takes is read from the machine.
pub const CODEX_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh"];

/// Antigravity CLI's `--effort` levels (`agy --help`).
pub const ANTIGRAVITY_EFFORTS: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];

/// If an Antigravity model ID carries a trailing thinking-level suffix
/// (such as `gemini-4-neon-xhigh` or `gemini-4-carbon-high`), return that
/// effort level. Models without a tier suffix (such as
/// `gemini-pro-orchestrator-neon`) return `None`.
pub fn antigravity_model_effort(model: &str) -> Option<&'static str> {
    let normalized = model.trim().to_ascii_lowercase();
    ANTIGRAVITY_EFFORTS.iter().copied().find(|&tier| {
        normalized
            .strip_suffix(tier)
            .is_some_and(|prefix| prefix.ends_with('-') && prefix.len() > 1)
    })
}

fn balanced_brackets(value: &str) -> bool {
    let mut open_at: Option<usize> = None;
    for (idx, ch) in value.char_indices() {
        match ch {
            '[' => {
                if open_at.is_some() {
                    return false;
                }
                open_at = Some(idx);
            }
            ']' => {
                let Some(start) = open_at.take() else {
                    return false;
                };
                if idx == start + 1 {
                    return false;
                }
            }
            _ => {}
        }
    }
    open_at.is_none()
}

/// Map a single active model id to the CLI reconnect arguments for `runtime`
/// from one central table. Returns `None` when `runtime` has no reconnect
/// model option or when `model` does not map to a safe CLI value that the
/// tool accepts (preventing reconnect from passing a string the tool rejects).
pub fn reconnect_model_args(runtime: &str, model: &str) -> Option<Vec<String>> {
    let model = model.trim();
    if !plain_choice(model) {
        return None;
    }
    let lower = model.to_ascii_lowercase();
    if matches!(lower.as_str(), "unknown" | "none" | "null" | "default") {
        return None;
    }
    if !model.as_bytes()[0].is_ascii_alphanumeric() {
        return None;
    }
    match runtime {
        "antigravity" => {
            // Antigravity CLI (`agy --model <id>`) takes exact model slugs from
            // `agy models` (e.g. `gemini-4-neon-xhigh`, `gemini-4-carbon-high`,
            // `gemini-pro-orchestrator-neon`, `claude-opus-5-5-high`).
            if !model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                return None;
            }
            Some(vec!["--model".to_owned(), model.to_owned()])
        }
        "claude-code" => {
            // Claude Code (`claude --model <model>`) takes aliases (`opus`,
            // `sonnet`), full model IDs (`claude-opus-4-6`), context-window
            // suffixes (`claude-opus-4-6[1m]`), and provider-scoped IDs.
            if !balanced_brackets(model) {
                return None;
            }
            Some(vec!["--model".to_owned(), model.to_owned()])
        }
        "codex" => {
            // Codex (`codex -c model="<id>"`) takes model slugs (`gpt-5.4`,
            // `gpt-5.3-codex`, `o3`) and provider-qualified names
            // (`org/model:tag`); reject bracket syntax from other tools.
            if model.contains('[') || model.contains(']') {
                return None;
            }
            Some(vec!["-c".to_owned(), format!("model=\"{model}\"")])
        }
        _ => None,
    }
}

/// Outcome of mapping a session's active model (`reported_model` for its
/// resumed conversation, else launch `spec.model`) to reconnect CLI flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconnectModel {
    /// Apply these exact CLI arguments (replacing any stale launch model
    /// option) and record `model` on the relaunched `AgentSpec`.
    Apply { model: String, args: Vec<String> },
    /// A model id was recorded for this session, but it does not map to a
    /// safe CLI flag for this runtime: keep the existing launch command
    /// unchanged and log once rather than failing reconnect.
    Unmapped { model: String },
    /// No active model was recorded for this conversation.
    None,
}

/// Split a Claude model identifier into `(base, suffix)` when it ends with a
/// balanced context-window modifier such as `[1m]` (e.g.
/// `claude-opus-4-6[1m]` -> `("claude-opus-4-6", Some("[1m]"))`).
pub fn claude_split_context_window(model: &str) -> (&str, Option<&str>) {
    let trimmed = model.trim();
    if trimmed.ends_with(']')
        && balanced_brackets(trimmed)
        && let Some(open) = trimmed.rfind('[')
        && open > 0
    {
        return (&trimmed[..open], Some(&trimmed[open..]));
    }
    (trimmed, None)
}

/// Whether a Claude launch/settings model base (`candidate_base`, e.g.
/// `claude-opus-4-6` or alias `opus`) refers to the same base model as a
/// reported bare model id (`reported_base`, e.g. `claude-opus-4-6`).
pub fn claude_same_model_base(candidate_base: &str, reported_base: &str) -> bool {
    let cand = candidate_base.trim().to_ascii_lowercase();
    let rep = reported_base.trim().to_ascii_lowercase();
    if cand.is_empty() || rep.is_empty() {
        return false;
    }
    if cand == rep {
        return true;
    }
    if CLAUDE_MODELS.iter().any(|(alias, _)| *alias == cand) {
        let family_prefix = format!("claude-{cand}-");
        let family_exact = format!("claude-{cand}");
        return rep.starts_with(&family_prefix) || rep == family_exact;
    }
    false
}

/// Preserve a Claude `[…]` context-window suffix (such as `[1m]`) on a bare
/// reported model id when a launch flag, `spec.model`, or Claude settings
/// candidate carries that suffix for the same base model. If `model` already
/// carries a `[…]` suffix, or no candidate matches the same base model with a
/// suffix, returns `model` unchanged.
pub fn preserve_claude_context_window(model: &str, candidates: &[&str]) -> String {
    let (base, existing_suffix) = claude_split_context_window(model);
    if existing_suffix.is_some() {
        return model.trim().to_owned();
    }
    for &candidate in candidates {
        let (cand_base, Some(suffix)) = claude_split_context_window(candidate) else {
            continue;
        };
        if claude_same_model_base(cand_base, base) {
            let combined = format!("{base}{suffix}");
            if reconnect_model_args("claude-code", &combined).is_some() {
                return combined;
            }
        }
    }
    base.to_owned()
}

/// User-facing notice shown once (CLI stderr and desktop status toast) when a
/// recorded model id does not map to a safe CLI reconnect flag.
pub fn unmapped_reconnect_model_notice(runtime: &str, model: &str) -> String {
    let safe_model: String = model.chars().filter(|c| !c.is_control()).take(80).collect();
    format!(
        "Recorded {runtime} model `{safe_model}` does not map to a CLI flag; bringing the session back on the tool's current default instead — choose its model inside the session."
    )
}

/// Resolve the reconnect model choice for `record` when resuming `session` on
/// `runtime`, delegating directly to [`crate::AgentRecord::effective_model_for`]
/// so `ps`, the app, and reconnect never drift on model selection.
pub fn reconnect_model(
    runtime: &str,
    record: &crate::AgentRecord,
    session: &str,
) -> ReconnectModel {
    let Some(chosen) = record.effective_model_for(session) else {
        if let Some(raw) = record.unvalidated_model_for(session) {
            return ReconnectModel::Unmapped {
                model: raw.to_owned(),
            };
        }
        return ReconnectModel::None;
    };
    match reconnect_model_args(runtime, chosen) {
        Some(args) => ReconnectModel::Apply {
            model: chosen.to_owned(),
            args,
        },
        None => ReconnectModel::Unmapped {
            model: chosen.to_owned(),
        },
    }
}

/// Claude Code's `--model` aliases, each the latest of its kind.
pub const CLAUDE_MODELS: &[(&str, &str)] = &[
    ("opus", "Opus"),
    ("sonnet", "Sonnet"),
    ("haiku", "Haiku"),
    ("fable", "Fable"),
];

/// One model a provider offers, with the efforts it takes (none listed:
/// the provider's own).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub efforts: Vec<String>,
}

/// What a provider offers on this machine, and what it uses unless told
/// otherwise.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoices {
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    pub models: Vec<ModelOption>,
    /// The efforts of a model that lists none of its own.
    pub efforts: Vec<String>,
}

impl ModelChoices {
    /// The efforts `model` takes: its own when the provider lists them,
    /// else the provider's.
    pub fn efforts_for(&self, model: Option<&str>) -> &[String] {
        model
            .and_then(|model| self.models.iter().find(|m| m.id == model))
            .map(|m| m.efforts.as_slice())
            .filter(|efforts| !efforts.is_empty())
            .unwrap_or(&self.efforts)
    }
}

/// A model or effort as the CLI takes it: one word of letters, digits and
/// `. _ - : / [ ]`, so it can never be read as another option.
pub fn plain_choice(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && !value.starts_with('-')
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/' | '[' | ']')
        })
}

/// A model or effort the person's own arguments set, in the order given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Setting {
    Model,
    Effort,
    /// Codex's `model_provider`.
    Provider,
    /// A Codex flag that has it choose its provider by a name the
    /// arguments do not give (`--oss`, `--local-provider`, `--profile`):
    /// the value is the flag.
    ProviderChosen,
}

/// Every model and effort `given` sets for `runtime`, in argument order, in
/// each spelling the CLI takes: `-m X`, `-mX`, `-m=X`, `--model X`,
/// `--model=X`; for Codex also `-c`/`--config` with `model=` or
/// `model_reasoning_effort=` (spaces around `=` allowed, quotes taken off);
/// for Claude `--effort X` and `--effort=X`; for Codex `model_provider=`
/// too, and the flags that choose its provider by a name they do not give.
/// The last of each is the one in force. A `-c` value is read as
/// Codex reads one that is not quoted TOML: as the raw string.
fn settings(runtime: &str, given: &[String]) -> Vec<(Setting, String)> {
    let mut found = Vec::new();
    let mut args = given.iter();
    // The value an option takes: after `=`, attached, or the next argument.
    let value =
        |arg: &str, long: &str, short: Option<&str>, args: &mut std::slice::Iter<'_, String>| {
            if arg == long || short == Some(arg) {
                return args.next().cloned();
            }
            if let Some(rest) = arg.strip_prefix(long).and_then(|r| r.strip_prefix('=')) {
                return Some(rest.to_owned());
            }
            let short = short?;
            arg.strip_prefix(short)
                .filter(|rest| !rest.is_empty())
                .map(|rest| rest.strip_prefix('=').unwrap_or(rest).to_owned())
        };
    while let Some(arg) = args.next() {
        // Past `--` everything is the program's own text, never an option.
        if arg == "--" {
            break;
        }
        match runtime {
            "codex" => {
                if let Some(model) = value(arg, "--model", Some("-m"), &mut args) {
                    found.push((Setting::Model, model));
                } else if let Some(setting) = value(arg, "--config", Some("-c"), &mut args)
                    && let Some((key, raw)) = setting.split_once('=')
                {
                    let raw = raw.trim().trim_matches('"').trim_matches('\'').to_owned();
                    match key.trim() {
                        "model" => found.push((Setting::Model, raw)),
                        "model_reasoning_effort" => found.push((Setting::Effort, raw)),
                        "model_provider" => found.push((Setting::Provider, raw)),
                        _ => {}
                    }
                } else if arg == "--oss" {
                    found.push((Setting::ProviderChosen, "--oss".to_owned()));
                } else if value(arg, "--local-provider", None, &mut args).is_some() {
                    found.push((Setting::ProviderChosen, "--local-provider".to_owned()));
                } else if value(arg, "--profile", Some("-p"), &mut args).is_some() {
                    found.push((Setting::ProviderChosen, "--profile".to_owned()));
                }
            }
            "claude-code" | "antigravity" => {
                if let Some(model) = value(arg, "--model", None, &mut args) {
                    found.push((Setting::Model, model));
                } else if let Some(effort) = value(arg, "--effort", None, &mut args) {
                    found.push((Setting::Effort, effort));
                }
            }
            _ => {}
        }
    }
    found
}

/// The arguments that make `runtime`'s CLI use `model` and `effort`, to go
/// before the person's own `given` ones. A choice the person's arguments
/// already make is left to them, so nothing is said twice. A runtime with
/// no such options takes none.
pub fn choice_args(
    runtime: &str,
    model: Option<&str>,
    effort: Option<&str>,
    given: &[String],
) -> Result<Vec<String>, &'static str> {
    for value in [model, effort].into_iter().flatten() {
        if !plain_choice(value) {
            return Err("A model or effort is one word");
        }
    }
    let set = settings(runtime, given);
    let says = |which: Setting| set.iter().any(|(setting, _)| *setting == which);
    let model = model.filter(|_| !says(Setting::Model));
    let effort = effort.filter(|_| !says(Setting::Effort));
    let mut args = Vec::new();
    match runtime {
        "codex" => {
            if let Some(model) = model {
                args.extend(["--model".to_owned(), model.to_owned()]);
            }
            if let Some(effort) = effort {
                args.extend([
                    "-c".to_owned(),
                    format!("model_reasoning_effort=\"{effort}\""),
                ]);
            }
        }
        "claude-code" | "antigravity" => {
            if let Some(model) = model {
                args.extend(["--model".to_owned(), model.to_owned()]);
            }
            if let Some(effort) = effort {
                args.extend(["--effort".to_owned(), effort.to_owned()]);
            }
        }
        _ => {}
    }
    Ok(args)
}

/// The model and effort the person's own arguments `given` put in force
/// for `runtime`: the last of each, where they set one.
pub fn given_choices(runtime: &str, given: &[String]) -> (Option<String>, Option<String>) {
    (
        last_setting(runtime, given, Setting::Model),
        last_setting(runtime, given, Setting::Effort),
    )
}

/// The provider `given` puts in force for `runtime`: Codex's last
/// `model_provider=`, where one is given and no flag of
/// [`provider_chosen_by`]'s leaves the provider unknown. Never a default.
pub fn given_provider(runtime: &str, given: &[String]) -> Option<String> {
    if provider_chosen_by(runtime, given).is_some() {
        return None;
    }
    last_setting(runtime, given, Setting::Provider)
}

/// The flag of `given`'s, for Codex, that has it choose its provider by a
/// name the arguments do not give: `--oss` (its configured local provider),
/// `--local-provider`, or `--profile` (a profile file may name one). The
/// command then states a provider that is not known from it.
pub fn provider_chosen_by(runtime: &str, given: &[String]) -> Option<String> {
    settings(runtime, given)
        .into_iter()
        .find(|(setting, _)| *setting == Setting::ProviderChosen)
        .map(|(_, flag)| flag)
}

fn last_setting(runtime: &str, given: &[String], which: Setting) -> Option<String> {
    settings(runtime, given)
        .into_iter()
        .rev()
        .find(|(setting, _)| *setting == which)
        .map(|(_, value)| value)
        .filter(|value| plain_choice(value))
}

/// The program a launch command runs as its provider's CLI and the
/// arguments it gives it: the command's own, or, for a supervised Codex
/// terminal (`agentdocker codex-input [--resume <uuid>] -- codex …`), the
/// Codex program's, or, for a managed Antigravity wrapper (`agentdocker agy
/// --managed-program <agy> … -- …`), the `agy` program's.
pub(crate) fn provider_command(command: &[String]) -> (Option<&str>, &[String]) {
    match command {
        [_, wrapper, separator, program, rest @ ..]
            if wrapper == "codex-input" && separator == "--" =>
        {
            (Some(program), rest)
        }
        [
            _,
            wrapper,
            resume_flag,
            _uuid,
            separator,
            program,
            rest @ ..,
        ] if wrapper == "codex-input" && resume_flag == "--resume" && separator == "--" => {
            (Some(program), rest)
        }
        [_, wrapper, tail @ ..] if wrapper == "agy" => {
            if let Some(sep) = tail.iter().position(|arg| arg == "--") {
                let prefix = &tail[..sep];
                let program = prefix
                    .windows(2)
                    .find_map(|pair| (pair[0] == "--managed-program").then_some(pair[1].as_str()));
                if let Some(program) = program {
                    return (Some(program), &tail[sep + 1..]);
                }
            }
            (Some(&command[0]), &command[1..])
        }
        [program, rest @ ..] => (Some(program), rest),
        [] => (None, &[]),
    }
}

/// Whether a launch command runs Codex: its provider program's file name
/// is `codex`, whatever runtime the launch was given.
fn runs_codex(command: &[String]) -> bool {
    provider_command(command)
        .0
        .and_then(|program| std::path::Path::new(program).file_name())
        .is_some_and(|name| name == "codex")
}

/// Hold a launch's `spec` to what its command gives the provider's CLI,
/// so that its provider and model, which a launch marks as its run's, are
/// what the process is given. For a launch of runtime `codex`, or one whose
/// command runs a program named `codex` at any runtime (`run` names its
/// runtime `custom` unless told):
/// - a model the launch names (`run --model`) must be the one its command
///   states (`-m`/`--model`, or `-c model=`, the last in force): one it
///   leaves unstated reaches Codex nowhere, and one it contradicts is not
///   what runs. A launch never adds it to the command, which may be a
///   wrapper of the person's.
/// - a provider the command states (`-c model_provider=`) is the one the
///   launch names, where it names any; one the command leaves unstated is
///   kept as the launch names it, for what the provider label groups. One
///   chosen by a flag that does not name it ([`provider_chosen_by`]) is
///   not known, so a launch that names a provider is refused.
/// - what the command states and the launch leaves unnamed is the
///   launch's.
///
/// Other runtimes are left as they are.
pub fn hold_to_command(spec: &mut crate::AgentSpec) -> Result<(), String> {
    if spec.runtime != "codex" && !runs_codex(&spec.command) {
        return Ok(());
    }
    let (_, given) = provider_command(&spec.command);
    let (stated_model, _) = given_choices("codex", given);
    let stated_provider = given_provider("codex", given);
    match (spec.model.clone(), stated_model) {
        (Some(named), Some(stated)) if named != stated => {
            return Err(format!(
                "the launch names model {named}, but its Codex command runs {stated}"
            ));
        }
        (Some(named), None) => {
            return Err(format!(
                "the launch names model {named}, which its Codex command does not give Codex: \
                 state it in the command (-m {named}) or leave the model out"
            ));
        }
        (None, Some(stated)) => spec.model = Some(stated),
        _ => {}
    }
    if let Some(flag) = provider_chosen_by("codex", given) {
        return match &spec.provider {
            Some(named) => Err(format!(
                "the launch names provider {named}, but its Codex command chooses its \
                 provider with {flag}, which does not say which: leave the provider out"
            )),
            None => Ok(()),
        };
    }
    match (spec.provider.clone(), stated_provider) {
        (Some(named), Some(stated)) if named != stated => Err(format!(
            "the launch names provider {named}, but its Codex command runs {stated}"
        )),
        (None, Some(stated)) => {
            spec.provider = Some(stated);
            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    #[test]
    fn each_cli_is_told_its_model_and_effort_its_own_way() {
        assert_eq!(
            choice_args("codex", Some("gpt-6-astra"), Some("high"), &[]).unwrap(),
            words(&[
                "--model",
                "gpt-6-astra",
                "-c",
                "model_reasoning_effort=\"high\""
            ])
        );
        assert_eq!(
            choice_args("claude-code", Some("opus"), Some("max"), &[]).unwrap(),
            words(&["--model", "opus", "--effort", "max"])
        );
        assert_eq!(
            choice_args("claude-code", None, None, &[]).unwrap(),
            Vec::<String>::new(),
            "no choice, the provider's own"
        );
        assert_eq!(
            choice_args("aider", Some("x"), Some("high"), &[]).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn what_the_persons_own_arguments_say_is_left_to_them() {
        let given = words(&["-m", "o9", "--config", "model_reasoning_effort=\"low\""]);
        assert!(
            choice_args("codex", Some("gpt-6-astra"), Some("high"), &given)
                .unwrap()
                .is_empty()
        );
        let given = words(&["--model=sonnet"]);
        assert_eq!(
            choice_args("claude-code", Some("opus"), Some("high"), &given).unwrap(),
            words(&["--effort", "high"])
        );
    }

    #[test]
    fn the_persons_own_arguments_say_which_model_and_effort() {
        assert_eq!(
            given_choices(
                "codex",
                &words(&["-m", "o9", "-c", "model_reasoning_effort=\"low\""])
            ),
            (Some("o9".into()), Some("low".into()))
        );
        assert_eq!(
            given_choices("codex", &words(&["--config=model=\"o8\""])),
            (Some("o8".into()), None)
        );
        assert_eq!(
            given_choices("claude-code", &words(&["--model=opus", "--effort", "max"])),
            (Some("opus".into()), Some("max".into()))
        );
        assert_eq!(given_choices("claude-code", &[]), (None, None));
    }

    #[test]
    fn every_spelling_of_a_setting_counts_and_the_last_is_in_force() {
        let codex = |args: &[&str]| given_choices("codex", &words(args));
        assert_eq!(
            codex(&["-c=model_reasoning_effort=low"]),
            (None, Some("low".into()))
        );
        assert_eq!(
            codex(&["-c", "model_reasoning_effort = \"high\""]),
            (None, Some("high".into()))
        );
        assert_eq!(codex(&["-mo9"]), (Some("o9".into()), None));
        assert_eq!(codex(&["-m=o9"]), (Some("o9".into()), None));
        assert_eq!(
            codex(&[
                "--config=model_reasoning_effort=low",
                "-c",
                "model_reasoning_effort=max",
                "-m",
                "a",
                "--model=b"
            ]),
            (Some("b".into()), Some("max".into())),
            "argument order, the last in force"
        );
        assert!(
            choice_args(
                "codex",
                None,
                Some("high"),
                &words(&["-c=model_reasoning_effort=low"])
            )
            .unwrap()
            .is_empty(),
            "the inline short form already says it"
        );
        assert_eq!(
            given_choices("claude-code", &words(&["--effort=low", "--effort", "max"])),
            (None, Some("max".into()))
        );
    }

    fn launch(
        runtime: &str,
        command: &[&str],
        model: Option<&str>,
        provider: Option<&str>,
    ) -> crate::AgentSpec {
        crate::AgentSpec {
            runtime: runtime.into(),
            command: words(command),
            model: model.map(str::to_owned),
            provider: provider.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn a_codex_launch_is_held_to_the_model_its_command_gives_codex() {
        let held = |mut spec: crate::AgentSpec| hold_to_command(&mut spec).map(|()| spec);
        // Named and stated alike, in each spelling, the last in force; an
        // unquoted -c value is the raw string, as Codex takes it.
        for command in [
            &["codex", "-m", "gpt-6"][..],
            &["codex", "--model=gpt-6"],
            &["codex", "-c", "model=gpt-6"],
            &["codex", "-c", "model=\"gpt-6\""],
            &["codex", "-m", "o9", "--config=model=gpt-6"],
        ] {
            let spec = held(launch("codex", command, Some("gpt-6"), None)).unwrap();
            assert_eq!(spec.model.as_deref(), Some("gpt-6"), "{command:?}");
        }
        let unstated = held(launch("codex", &["codex"], Some("gpt-6"), None)).unwrap_err();
        assert!(unstated.contains("does not give Codex"), "{unstated}");
        assert!(unstated.contains("-m gpt-6"), "{unstated}");
        let wrapper = held(launch("codex", &["my-codex.sh"], Some("gpt-6"), None)).unwrap_err();
        assert!(
            wrapper.contains("does not give Codex"),
            "a wrapper is never rewritten"
        );
        let other = held(launch("codex", &["codex", "-m", "o9"], Some("gpt-6"), None)).unwrap_err();
        assert!(other.contains("runs o9"), "{other}");
        assert!(
            held(launch(
                "codex",
                &["codex", "--", "-m", "gpt-6"],
                Some("gpt-6"),
                None
            ))
            .is_err(),
            "past `--` nothing is a setting"
        );
        // Stated with none named: the launch's.
        let spec = held(launch("codex", &["codex", "-m", "o9"], None, None)).unwrap();
        assert_eq!(spec.model.as_deref(), Some("o9"));
        let spec = held(launch("codex", &["codex"], None, None)).unwrap();
        assert_eq!(spec.model, None, "neither says: none");
        // A supervised terminal: the Codex program's own arguments count.
        let supervised = [
            "/bin/agentdocker",
            "codex-input",
            "--",
            "codex",
            "-c",
            "model=\"gpt-6\"",
        ];
        let spec = held(launch("codex", &supervised, Some("gpt-6"), None)).unwrap();
        assert_eq!(spec.model.as_deref(), Some("gpt-6"));
        let spec = held(launch("codex", &supervised, None, None)).unwrap();
        assert_eq!(spec.model.as_deref(), Some("gpt-6"));
        // A command that runs Codex is held at any runtime: `run` names
        // its runtime `custom` unless told.
        let custom = held(launch("custom", &["codex"], Some("gpt-6"), None)).unwrap_err();
        assert!(custom.contains("does not give Codex"), "{custom}");
        let custom = held(launch(
            "custom",
            &["/opt/tools/codex", "-m", "o9"],
            Some("gpt-6"),
            None,
        ))
        .unwrap_err();
        assert!(custom.contains("runs o9"), "{custom}");
        let spec = held(launch(
            "custom",
            &["/opt/tools/codex", "-m", "o9"],
            None,
            None,
        ))
        .unwrap();
        assert_eq!(spec.model.as_deref(), Some("o9"));
        let spec = held(launch("custom", &supervised, None, None)).unwrap();
        assert_eq!(spec.model.as_deref(), Some("gpt-6"));
        // Another program at another runtime is left as it is.
        let spec = held(launch("claude-code", &["claude"], Some("opus"), None)).unwrap();
        assert_eq!(spec.model.as_deref(), Some("opus"));
        for command in [&["my-codex.sh"][..], &["sleep", "-m", "o9"]] {
            let spec = held(launch("custom", command, Some("gpt-6"), None)).unwrap();
            assert_eq!(spec.model.as_deref(), Some("gpt-6"), "{command:?}");
        }
    }

    #[test]
    fn a_codex_launch_takes_the_provider_its_command_states() {
        let held = |mut spec: crate::AgentSpec| hold_to_command(&mut spec).map(|()| spec);
        let spec = held(launch(
            "codex",
            &["codex", "-c", "model_provider=\"oss\""],
            None,
            None,
        ))
        .unwrap();
        assert_eq!(spec.provider.as_deref(), Some("oss"));
        let spec = held(launch("codex", &["codex"], None, Some("openai"))).unwrap();
        assert_eq!(
            spec.provider.as_deref(),
            Some("openai"),
            "unstated: kept as named"
        );
        let spec = held(launch("codex", &["codex"], None, None)).unwrap();
        assert_eq!(spec.provider, None, "never a default");
        let other = held(launch(
            "codex",
            &["codex", "-c", "model_provider=oss"],
            None,
            Some("openai"),
        ))
        .unwrap_err();
        assert!(other.contains("runs oss"), "{other}");
        assert_eq!(
            given_provider(
                "codex",
                &words(&["-c", "model_provider=a", "--config=model_provider=b"])
            ),
            Some("b".into())
        );
        assert_eq!(
            given_provider("claude-code", &words(&["-c", "model_provider=a"])),
            None
        );
        // A flag that chooses the provider without naming it: a launch
        // naming one is refused, and none is filled.
        for (command, flag) in [
            (&["codex", "--oss"][..], "--oss"),
            (&["codex", "--local-provider", "ollama"], "--local-provider"),
            (&["codex", "-p", "work"], "--profile"),
            (
                &["codex", "--profile=work", "-c", "model_provider=openai"],
                "--profile",
            ),
        ] {
            let refused = held(launch("codex", command, None, Some("openai"))).unwrap_err();
            assert!(refused.contains(flag), "{command:?}: {refused}");
            let spec = held(launch("codex", command, None, None)).unwrap();
            assert_eq!(spec.provider, None, "{command:?}");
        }
        assert_eq!(
            given_provider("codex", &words(&["--oss", "-c", "model_provider=a"])),
            None
        );
        assert_eq!(
            given_choices("codex", &words(&["-p", "work", "--oss", "-m", "o9"])),
            (Some("o9".into()), None),
            "the model is still read beside them"
        );
    }

    #[test]
    fn text_after_the_option_terminator_is_never_a_setting() {
        let given = words(&["--", "--model=sonnet", "--effort", "max"]);
        assert_eq!(given_choices("claude-code", &given), (None, None));
        assert_eq!(
            choice_args("claude-code", Some("opus"), Some("high"), &given).unwrap(),
            words(&["--model", "opus", "--effort", "high"]),
            "the chips still say it"
        );
        assert_eq!(
            given_choices("codex", &words(&["--", "-m", "o9"])),
            (None, None)
        );
    }

    #[test]
    fn a_choice_is_one_word_never_another_option() {
        for bad in ["", "--dangerously-bypass", "a b", "x;rm", &"m".repeat(65)] {
            assert!(
                choice_args("codex", Some(bad), None, &[]).is_err(),
                "{bad:?}"
            );
        }
        assert!(plain_choice("claude-opus-5-5[1m]"));
        assert!(plain_choice("org/model:tag"));
    }

    #[test]
    fn a_model_takes_its_own_efforts_or_the_providers() {
        let choices = ModelChoices {
            models: vec![
                ModelOption {
                    id: "a".into(),
                    name: "A".into(),
                    efforts: vec!["low".into(), "ultra".into()],
                },
                ModelOption {
                    id: "b".into(),
                    name: "B".into(),
                    efforts: vec![],
                },
            ],
            efforts: vec!["medium".into()],
            ..ModelChoices::default()
        };
        assert_eq!(choices.efforts_for(Some("a")), ["low", "ultra"]);
        assert_eq!(choices.efforts_for(Some("b")), ["medium"]);
        assert_eq!(choices.efforts_for(None), ["medium"]);
    }

    #[test]
    fn antigravity_model_and_effort_options_follow_agy_cli_contract() {
        assert_eq!(
            choice_args(
                "antigravity",
                Some("gemini-4-neon-xhigh"),
                Some("xhigh"),
                &[]
            )
            .unwrap(),
            words(&["--model", "gemini-4-neon-xhigh", "--effort", "xhigh"])
        );
        let given = words(&["--model=gemini-4-carbon-high", "--effort", "high"]);
        assert_eq!(
            given_choices("antigravity", &given),
            (Some("gemini-4-carbon-high".into()), Some("high".into()))
        );
        assert!(
            choice_args(
                "antigravity",
                Some("gemini-4-neon-xhigh"),
                Some("xhigh"),
                &given
            )
            .unwrap()
            .is_empty()
        );
        assert_eq!(
            antigravity_model_effort("gemini-4-neon-xhigh"),
            Some("xhigh")
        );
        assert_eq!(
            antigravity_model_effort("gemini-4-carbon-high"),
            Some("high")
        );
        assert_eq!(antigravity_model_effort("claude-opus-5-5-low"), Some("low"));
        assert_eq!(
            antigravity_model_effort("gemini-pro-orchestrator-neon"),
            None
        );
        assert_eq!(antigravity_model_effort("-high"), None);
    }

    #[test]
    fn reconnect_model_table_maps_each_runtime_and_rejects_unmappable_ids() {
        use crate::evidence::{ReportSource, ReportedModel};

        assert_eq!(
            reconnect_model_args("antigravity", "gemini-4-neon-xhigh"),
            Some(words(&["--model", "gemini-4-neon-xhigh"]))
        );
        assert_eq!(
            reconnect_model_args("antigravity", "gemini-pro-orchestrator-neon"),
            Some(words(&["--model", "gemini-pro-orchestrator-neon"]))
        );
        assert_eq!(
            reconnect_model_args("claude-code", "claude-opus-4-6[1m]"),
            Some(words(&["--model", "claude-opus-4-6[1m]"]))
        );
        assert_eq!(
            reconnect_model_args("claude-code", "us.anthropic.claude-sonnet-4-6-v1:0"),
            Some(words(&["--model", "us.anthropic.claude-sonnet-4-6-v1:0"]))
        );
        assert_eq!(
            reconnect_model_args("codex", "gpt-5.4"),
            Some(words(&["-c", "model=\"gpt-5.4\""]))
        );
        assert_eq!(
            reconnect_model_args("codex", "openai/gpt-5.4:latest"),
            Some(words(&["-c", "model=\"openai/gpt-5.4:latest\""]))
        );

        // Unmappable IDs return None instead of passing strings a tool may reject.
        for (runtime, bad) in [
            ("antigravity", "Gemini Neon (XHigh)"),
            ("antigravity", "claude-opus-4-6[1m]"),
            ("antigravity", "provider/model"),
            ("antigravity", "unknown"),
            ("antigravity", "default"),
            ("claude-code", "<synthetic>"),
            ("claude-code", "claude-opus-4-6["),
            ("claude-code", "claude-opus-4-6[]"),
            ("claude-code", "-flag"),
            ("codex", "claude-opus-4-6[1m]"),
            ("codex", "none"),
            ("opencode", "claude-opus-4-6"),
        ] {
            assert_eq!(
                reconnect_model_args(runtime, bad),
                None,
                "{runtime}: {bad:?} must not map"
            );
        }

        // Stale report from another conversation falls back to launch spec.model;
        // unmapped report for the current conversation yields Unmapped.
        let now = chrono::Utc::now();
        let mut spec = crate::AgentSpec {
            runtime: "antigravity".into(),
            model: Some("gemini-4-carbon-high".into()),
            ..Default::default()
        };
        spec.labels.insert("session_id".into(), "conv-2".into());
        let mut rec = crate::AgentRecord::new(spec, false, now);
        rec.reported_model = Some(ReportedModel {
            model: "gemini-4-neon-xhigh".into(),
            session: "conv-1".into(),
            turn: "step-1".into(),
            observed_at: now,
            source: ReportSource::AntigravityHook,
        });
        assert_eq!(
            reconnect_model("antigravity", &rec, "conv-2"),
            ReconnectModel::Apply {
                model: "gemini-4-carbon-high".into(),
                args: words(&["--model", "gemini-4-carbon-high"]),
            }
        );
        // An invalid report beside a valid spec.model matches effective_model_for
        // (falls back to spec.model rather than drifting).
        rec.reported_model.as_mut().unwrap().session = "conv-2".into();
        rec.reported_model.as_mut().unwrap().model = "Gemini Neon (XHigh)".into();
        assert_eq!(
            rec.effective_model_for("conv-2"),
            Some("gemini-4-carbon-high")
        );
        assert_eq!(
            reconnect_model("antigravity", &rec, "conv-2"),
            ReconnectModel::Apply {
                model: "gemini-4-carbon-high".into(),
                args: words(&["--model", "gemini-4-carbon-high"]),
            }
        );
        // With no valid spec.model, the invalid report yields Unmapped so
        // reconnect logs once and keeps existing launch options.
        rec.spec.model = None;
        assert_eq!(rec.effective_model_for("conv-2"), None);
        assert_eq!(
            reconnect_model("antigravity", &rec, "conv-2"),
            ReconnectModel::Unmapped {
                model: "Gemini Neon (XHigh)".into(),
            }
        );

        // Claude context-window suffix preservation ([1m]).
        assert_eq!(
            preserve_claude_context_window("claude-opus-4-6", &["claude-opus-4-6[1m]"]),
            "claude-opus-4-6[1m]"
        );
        assert_eq!(
            preserve_claude_context_window("claude-opus-4-6", &["opus[1m]"]),
            "claude-opus-4-6[1m]"
        );
        assert_eq!(
            preserve_claude_context_window("claude-opus-4-6", &["claude-sonnet-4-6[1m]"]),
            "claude-opus-4-6"
        );
        assert_eq!(
            preserve_claude_context_window("claude-opus-4-6[1m]", &["claude-opus-4-6"]),
            "claude-opus-4-6[1m]"
        );
        let notice = unmapped_reconnect_model_notice("claude-code", "bad\u{001b}model");
        assert!(notice.contains("badmodel"));
        assert!(notice.contains("tool's current default"));
        assert!(notice.contains("inside the session"));
    }
}
