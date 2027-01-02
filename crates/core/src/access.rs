//! The permissions step and evidence of explicit launch options. Settings
//! files, organisation policy and profiles are private to the tool.
use crate::agent::LAUNCHED_BY_LABEL;
use crate::runtime::{self, ResumeSyntax};
use crate::{AgentSpec, HUMAN};
use std::ops::Range;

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

const CODEX_FULL: &str = "--dangerously-bypass-approvals-and-sandbox";
const SKIP: &str = "--dangerously-skip-permissions";

pub fn full_access_flag(runtime: &str) -> Option<&'static str> {
    match runtime {
        "codex" => Some(CODEX_FULL),
        "claude-code" | "antigravity" => Some(SKIP),
        _ => None,
    }
}

/// Only option names reach the conflict notice. Never print a config value,
/// prompt or path, or remove a restriction when omitting bypasses on resume.
#[derive(Default)]
pub struct Options<'a> {
    pub conflict: Option<&'a str>,
    pub full: bool,
    pub resume: bool,
    bypasses: Vec<Range<usize>>,
}

pub fn options<'a>(runtime: &str, args: &'a [String]) -> Options<'a> {
    let mut result = Options::default();
    let Some(syntax) = runtime::spec(runtime).and_then(|spec| spec.resume) else {
        return result;
    };
    let values = match syntax {
        ResumeSyntax::Flags { value_flags, .. } | ResumeSyntax::Subcommand { value_flags, .. } => {
            value_flags
        }
    };
    let (mut never, mut unrestricted) = (false, false);
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        if arg == "--" || !arg.starts_with('-') || arg == "-" {
            result.resume |= runtime == "codex" && matches!(arg.as_str(), "resume" | "fork");
            break;
        }
        let start = i;
        i += 1;
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        if let ResumeSyntax::Flags {
            session_flags,
            continue_flags,
            fork_flags,
            ..
        } = syntax
            && (session_flags.contains(&flag)
                || continue_flags.contains(&flag)
                || fork_flags.contains(&flag)
                || (runtime == "claude-code" && flag == "--teleport"))
        {
            result.resume = true;
            break;
        }
        // A prompt or optional debug value must not hide (or become)
        // another option. Claude's separate variadics require the first
        // value even if it starts with a dash, just as on reconnect.
        if runtime == "claude-code" && matches!(flag, "--print" | "-p") {
            break;
        }
        if runtime == "claude-code" && inline.is_none() {
            let operand = |arg: &String| !arg.starts_with('-') || arg == "-";
            if matches!(
                flag,
                "--add-dir"
                    | "--allowedTools"
                    | "--allowed-tools"
                    | "--disallowedTools"
                    | "--disallowed-tools"
                    | "--tools"
                    | "--betas"
            ) {
                i += 1;
                while args.get(i).is_some_and(operand) {
                    i += 1;
                }
                continue;
            }
            if matches!(
                flag,
                "--debug" | "-d" | "--prompt-suggestions" | "--remote-control"
            ) {
                i += usize::from(args.get(i).is_some_and(operand));
                continue;
            }
        }
        let takes_value = (values.contains(&flag)
            && !(runtime == "antigravity" && flag == "--remote-agent"))
            || matches!(
                (runtime, flag),
                (
                    "claude-code",
                    "--dangerously-load-development-channels" | "--permission-prompt-tool"
                ) | ("antigravity", "-settings")
            );
        let value = inline.or_else(|| {
            if !takes_value {
                return None;
            }
            i += 1;
            args.get(i - 1).map(String::as_str)
        });
        let bypass = match (runtime, flag) {
            ("codex", CODEX_FULL | "--yolo") => {
                never = inline.is_none();
                unrestricted = never;
                never
            }
            ("codex", "-a" | "--ask-for-approval") => {
                never = value == Some("never");
                never
            }
            ("codex", "-s" | "--sandbox") => {
                unrestricted = value == Some("danger-full-access");
                unrestricted
            }
            ("codex", "-c" | "--config") => {
                let Some(setting) = value.filter(|s| codex_permission_override_root(s).is_some())
                else {
                    continue;
                };
                let Some((key, value)) = setting.split_once('=') else {
                    continue;
                };
                let value = value.trim().trim_matches(['"', '\'']);
                match key.trim().trim_matches(['"', '\'']) {
                    "approval_policy" => {
                        never = value == "never";
                        never
                    }
                    "sandbox_mode" => {
                        unrestricted = value == "danger-full-access";
                        unrestricted
                    }
                    _ => false,
                }
            }
            ("codex", "--full-auto" | "--approve-for-me") => {
                never = false;
                false
            }
            ("claude-code" | "antigravity", SKIP) => {
                result.full =
                    inline.is_none() || (runtime == "antigravity" && inline == Some("true"));
                result.full
            }
            ("claude-code", "--permission-mode") => {
                result.full = value == Some("bypassPermissions");
                result.full
            }
            ("claude-code", "--allow-dangerously-skip-permissions") => true,
            ("claude-code", "--settings" | "--restricted" | "--safe-mode")
            | ("antigravity", "--settings" | "-settings" | "--sandbox") => false,
            _ => continue,
        };
        result.conflict.get_or_insert(flag);
        if bypass {
            result.bypasses.push(start..i);
        }
    }
    result.full |= never && unrestricted;
    result
}

impl AgentSpec {
    /// Called at launch or verified registration. A client's own bit alone
    /// never establishes evidence, nor does the subsequent display reparse argv.
    pub fn record_access(&mut self) {
        let args = crate::model_choice::provider_command(&self.command).1;
        self.full_access = self
            .labels
            .get(LAUNCHED_BY_LABEL)
            .is_some_and(|by| by == HUMAN)
            && options(&self.runtime, args).full;
    }

    /// Remove just the bypass options from a reconstructed launch command.
    /// Native Codex restores the conversation's policy inside the tool.
    pub fn omit_reconnect_bypass(&mut self) -> bool {
        let args = crate::model_choice::provider_command(&self.command).1;
        let offset = self.command.len() - args.len();
        let parsed = options(&self.runtime, args);
        // Only the combination of never and unrestricted is the Codex
        // bypass. Keep a more restrictive pair exactly as it was.
        if self.runtime == "codex" && !parsed.full {
            return false;
        }
        let ranges = parsed.bypasses;
        let omitted = !ranges.is_empty();
        for range in ranges.into_iter().rev() {
            self.command.drain(offset + range.start..offset + range.end);
        }
        omitted
    }

    pub fn started_with_full_access(&self) -> bool {
        self.full_access
            && full_access_flag(&self.runtime).is_some()
            && self
                .labels
                .get(LAUNCHED_BY_LABEL)
                .is_some_and(|by| by == HUMAN)
    }

    pub fn access_detail(&self) -> Option<String> {
        let tool = runtime::spec(&self.runtime)?.label;
        self.started_with_full_access().then(|| format!(
            "Started with full access. {tool} or your organisation's rules can still restrict it."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn explicit_options_have_priority_but_only_actual_bypasses_count_as_full() {
        for (tool, args, full) in [
            ("codex", vec!["--yolo"], true),
            ("codex", vec![CODEX_FULL], true),
            ("codex", vec!["-a", "never", "-s=danger-full-access"], true),
            ("codex", vec!["-a=never", "-s", "read-only"], false),
            (
                "codex",
                vec![
                    "--sandbox=danger-full-access",
                    "--ask-for-approval",
                    "never",
                ],
                true,
            ),
            (
                "codex",
                vec!["--sandbox", "workspace-write", "--ask-for-approval=never"],
                false,
            ),
            ("codex", vec!["--full-auto"], false),
            (
                "codex",
                vec!["--yolo", "-c", "approval_policy=\"on-request\""],
                false,
            ),
            (
                "codex",
                vec![
                    "-c=approval_policy=never",
                    "--config",
                    "sandbox_mode='danger-full-access'",
                ],
                true,
            ),
            (
                "codex",
                vec!["--config=\"sandbox_workspace_write\".network_access=true"],
                false,
            ),
            (
                "codex",
                vec!["-c", "sandbox_workspace_write.writable_roots=[]"],
                false,
            ),
            ("codex", vec!["--config", "sandbox_mode=read-only"], false),
            ("claude-code", vec![SKIP], true),
            (
                "claude-code",
                vec!["--permission-mode", "bypassPermissions"],
                true,
            ),
            (
                "claude-code",
                vec!["--permission-mode=bypassPermissions"],
                true,
            ),
            ("claude-code", vec!["--permission-mode=plan"], false),
            (
                "claude-code",
                vec!["--allow-dangerously-skip-permissions"],
                false,
            ),
            ("antigravity", vec![SKIP], true),
            ("antigravity", vec!["--sandbox"], false),
            ("antigravity", vec!["--settings", "private"], false),
        ] {
            let args = words(&args);
            let found = options(tool, &args);
            assert!(found.conflict.is_some(), "{args:?}");
            assert_eq!(found.full, full, "{args:?}");
        }
    }

    #[test]
    fn arguments_are_parsed_before_the_prompt_and_only_for_supported_tools() {
        for (tool, flag) in [
            ("claude-code", SKIP),
            ("antigravity", SKIP),
            ("codex", "--yolo"),
        ] {
            for prefix in ["--model", "--", "my prompt"] {
                assert!(options(tool, &words(&[prefix, flag])).conflict.is_none());
            }
        }
        assert!(
            options(
                "claude-code",
                &words(&["--allowedTools", "Read", "Grep", SKIP])
            )
            .full
        );
        assert!(!options("claude-code", &words(&["--allowedTools", SKIP])).full);
        assert!(options("claude-code", &words(&["--debug", "hooks", SKIP])).full);
        assert!(!options("claude-code", &words(&["--print", SKIP])).full);
        for tool in ["custom", "opencode", ""] {
            assert!(full_access_flag(tool).is_none());
            assert!(!options(tool, &words(&[SKIP])).full);
        }
    }

    #[test]
    fn access_is_evidence_only_for_the_person_and_defaults_to_unknown() {
        let mut spec: AgentSpec = serde_json::from_str(r#"{"name":"earlier"}"#).unwrap();
        assert!(!spec.full_access);
        spec.runtime = "codex".into();
        spec.command = words(&["ad", "codex-input", "--", "codex", "--yolo"]);
        for who in ["agent", "unknown", HUMAN] {
            spec.labels.insert(LAUNCHED_BY_LABEL.into(), who.to_owned());
            spec.record_access();
            assert_eq!(spec.started_with_full_access(), who == HUMAN);
        }
        spec.command.clear();
        assert!(spec.access_detail().unwrap().contains("Codex"));
        spec.record_access();
        assert!(!spec.full_access);
    }

    #[test]
    fn a_bypass_is_omitted_without_eating_restrictions_or_flag_shaped_values() {
        let mut spec = AgentSpec {
            runtime: "claude-code".into(),
            command: words(&[
                "claude",
                "--mcp-config",
                "cfg",
                "--dangerously-load-development-channels",
                "server:agentdocker",
                "--model",
                SKIP,
                "--permission-mode",
                "bypassPermissions",
                "--disallowedTools",
                "Bash",
                "--allow-dangerously-skip-permissions",
                SKIP,
                "--resume",
                "session",
            ]),
            ..Default::default()
        };
        assert!(spec.omit_reconnect_bypass());
        assert_eq!(
            &spec.command[5..],
            words(&[
                "--model",
                SKIP,
                "--disallowedTools",
                "Bash",
                "--resume",
                "session"
            ])
        );
        spec.runtime = "antigravity".into();
        spec.command = words(&[
            "ad",
            "agy",
            "--managed-program",
            "agy",
            "--",
            "--sandbox",
            SKIP,
            "--conversation",
            "id",
        ]);
        assert!(spec.omit_reconnect_bypass());
        assert_eq!(
            &spec.command[5..],
            words(&["--sandbox", "--conversation", "id"])
        );
    }
}
