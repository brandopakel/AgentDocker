//! The lifecycle of a saved setup plan (`agentdocker setup`): the phases a
//! receipt is stored in, and the one table of moves between them.
//!
//! The words are the stored and the printed form: a receipt's `phase` on
//! disk, and the `phase` of `setup --json`, `--show` and `--list`. They do
//! not change. A word this table does not know is refused, not guessed at:
//! a receipt that carries one cannot be read.
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Where a saved setup plan stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
    /// Saved for review; nothing of it has been written.
    Prepared,
    /// An apply recorded its start and not its end: it is running, or it
    /// was interrupted and the plan is partly written.
    Applying,
    /// Everything the plan writes is in place.
    Applied,
    /// An undo recorded its start and not its end: it is running, or it
    /// was interrupted and the plan is partly taken back.
    Undoing,
    /// Everything is as it was before the plan. Terminal: the snapshots
    /// are of a state that has passed, so it is never applied again.
    Undone,
    /// Stopped before a plan was written: nothing was planned or changed.
    /// Terminal: apply is refused with the recorded reason, and undo has
    /// nothing to take back.
    Refused,
}

/// What a plan's files hold while its receipt is at rest in a phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Files {
    /// Each file as the plan found it.
    Before,
    /// Each file as the plan leaves it.
    After,
    /// Each file one or the other: only a receipt that recorded a start
    /// can explain a mix.
    Either,
}

/// What an apply or an undo does to a plan in a phase that allows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// It is already where the move ends: nothing is written, the receipt
    /// included.
    Stay,
    /// Nothing of the plan was written, so only the receipt moves.
    Record(Phase),
    /// Record `through` durably, do the work, then record `to`.
    Work { through: Phase, to: Phase },
}

/// Why a plan in some phase cannot be applied. An undo is never refused
/// for the phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It was undone: its snapshots are stale, and a fresh preview is the
    /// way to apply again.
    Undone,
    /// Its undo started and did not finish. It is half undone, and
    /// finishing the undo is what settles it.
    UndoUnfinished,
    /// The setup run was refused before saving a plan: nothing was written
    /// and there is nothing to apply.
    Refused,
}

impl Phase {
    /// Every phase, in the order a plan can pass through them.
    pub const ALL: [Phase; 6] = [
        Phase::Prepared,
        Phase::Applying,
        Phase::Applied,
        Phase::Undoing,
        Phase::Undone,
        Phase::Refused,
    ];

    /// The stored and printed word.
    pub const fn as_str(self) -> &'static str {
        match self {
            Phase::Prepared => "prepared",
            Phase::Applying => "applying",
            Phase::Applied => "applied",
            Phase::Undoing => "undoing",
            Phase::Undone => "undone",
            Phase::Refused => "refused",
        }
    }

    /// What the plan's files must hold for a receipt at rest in this phase.
    pub const fn files(self) -> Files {
        match self {
            Phase::Prepared | Phase::Undone | Phase::Refused => Files::Before,
            Phase::Applied => Files::After,
            Phase::Applying | Phase::Undoing => Files::Either,
        }
    }

    /// Whether a start was recorded without its end. A receipt at rest in
    /// such a phase with nothing running on it was interrupted.
    pub const fn in_progress(self) -> bool {
        matches!(self.files(), Files::Either)
    }

    /// The transition table: what an apply (`undo` false) or an undo does
    /// from this phase, or why it may not.
    pub const fn next(self, undo: bool) -> Result<Step, Refusal> {
        match (self, undo) {
            (Phase::Prepared | Phase::Applying, false) => Ok(Step::Work {
                through: Phase::Applying,
                to: Phase::Applied,
            }),
            (Phase::Applied, false) => Ok(Step::Stay),
            (Phase::Undoing, false) => Err(Refusal::UndoUnfinished),
            (Phase::Undone, false) => Err(Refusal::Undone),
            (Phase::Refused, false) => Err(Refusal::Refused),
            (Phase::Prepared, true) => Ok(Step::Record(Phase::Undone)),
            (Phase::Applying | Phase::Applied | Phase::Undoing, true) => Ok(Step::Work {
                through: Phase::Undoing,
                to: Phase::Undone,
            }),
            (Phase::Undone | Phase::Refused, true) => Ok(Step::Stay),
        }
    }
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A phase word that names no phase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownPhase(pub String);

impl fmt::Display for UnknownPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown phase `{}`", self.0)
    }
}

impl std::error::Error for UnknownPhase {}

impl FromStr for Phase {
    type Err = UnknownPhase;

    fn from_str(word: &str) -> Result<Self, Self::Err> {
        Phase::ALL
            .into_iter()
            .find(|phase| phase.as_str() == word)
            .ok_or_else(|| UnknownPhase(word.to_owned()))
    }
}

impl Serialize for Phase {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// A phase is read from a receipt, so a word that names none is said as
/// what it makes of the receipt: unreadable.
impl<'de> Deserialize<'de> for Phase {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(|unknown: UnknownPhase| {
                serde::de::Error::custom(format_args!("unreadable setup receipt: {unknown}"))
            })
    }
}

/// Why a setup run stopped before a plan could be saved.
///
/// Kept as a structured kind on `refused` receipts so the recorded next
/// command comes from the classification rather than parsing error strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalKind {
    /// The running binary belongs to an inactive or superseded managed installation.
    InactiveExecutable,
    /// Claude Code's MCP configuration is disabled, malformed, or points elsewhere.
    ClaudeMcpNeedsReview,
    /// Claude Code MCP is missing and the `claude` CLI is unavailable to register it.
    ClaudeCliNeeded,
    /// Any other refusal before a plan could be saved (unreadable or malformed config).
    Other,
}

impl RefusalKind {
    /// The command that continues from this refusal, given the normalized
    /// runtime names passed to setup (empty for plain `agentdocker setup`).
    pub fn next_command(self, targets: &[String]) -> String {
        match self {
            RefusalKind::InactiveExecutable => {
                if targets.is_empty() {
                    "agentdocker setup".to_owned()
                } else {
                    format!("agentdocker setup {}", targets.join(" "))
                }
            }
            RefusalKind::ClaudeMcpNeedsReview => {
                "agentdocker setup claude-code --health".to_owned()
            }
            RefusalKind::ClaudeCliNeeded => "agentdocker setup claude-code --preview".to_owned(),
            RefusalKind::Other => {
                if targets.is_empty() {
                    "agentdocker setup --preview".to_owned()
                } else {
                    format!("agentdocker setup {} --preview", targets.join(" "))
                }
            }
        }
    }
}

/// Whether an unfinished setup attempt touched any tool configuration file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteState {
    /// Stopped before writing any tool file (`refused`, or `prepared` stopped in preflight).
    NeverWritten,
    /// Stopped after recording the start of an apply (`applying`): files may be partly written.
    PartlyWritten,
    /// Stopped after recording the start of an undo (`undoing`): files may be partly undone.
    PartlyUndone,
    /// A write state written by a newer release that this client does not recognize.
    #[serde(other)]
    Unknown,
}

/// The latest unfinished setup attempt that still applies to a runtime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnfinishedSetup {
    pub id: String,
    pub phase: Phase,
    pub write_state: WriteState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_command: Option<String>,
}

impl UnfinishedSetup {
    /// One-line human summary naming whether anything was written and the
    /// command(s) that go on from here.
    pub fn summary_line(&self) -> String {
        match self.write_state {
            WriteState::PartlyWritten => match self.reason.as_deref() {
                Some(reason) => format!(
                    "Setup {} stopped while applying (partly written): {reason}. Resume with `agentdocker setup --apply {}` or revert with `agentdocker setup --undo {}`",
                    self.id, self.id, self.id
                ),
                None => format!(
                    "Setup {} stopped while applying (partly written). Resume with `agentdocker setup --apply {}` or revert with `agentdocker setup --undo {}`",
                    self.id, self.id, self.id
                ),
            },
            WriteState::PartlyUndone => match self.reason.as_deref() {
                Some(reason) => format!(
                    "Setup {} stopped while undoing (partly undone): {reason}. Finish with `agentdocker setup --undo {}`",
                    self.id, self.id
                ),
                None => format!(
                    "Setup {} stopped while undoing (partly undone). Finish with `agentdocker setup --undo {}`",
                    self.id, self.id
                ),
            },
            WriteState::NeverWritten => {
                let next = self
                    .next_command
                    .as_deref()
                    .unwrap_or("agentdocker setup --preview");
                let verb = if self.phase == Phase::Refused {
                    "was refused"
                } else {
                    "stopped before writing"
                };
                match self.reason.as_deref() {
                    Some(reason) => format!(
                        "Setup {} {verb} (never written): {reason}. Next: `{next}`",
                        self.id
                    ),
                    None => format!("Setup {} {verb} (never written). Next: `{next}`", self.id),
                }
            }
            WriteState::Unknown => {
                let next = self
                    .next_command
                    .as_deref()
                    .unwrap_or("agentdocker setup --preview");
                match self.reason.as_deref() {
                    Some(reason) => format!(
                        "Setup {} did not complete: {reason}. Next: `{next}`",
                        self.id
                    ),
                    None => format!("Setup {} did not complete. Next: `{next}`", self.id),
                }
            }
        }
    }
}

/// Whether a setup receipt touches only auxiliary non-tool configuration
/// (`agentfile`, `git` pre-commit hook, or `shell`-only startup block),
/// including no-change `--shell` and `--git-hook` plans identified solely by
/// their notes.
///
/// Both the CLI's refusal-pruning pass and the host receipt reader call this
/// single rule so `--list`, `--health`, and `runtimes` never disagree on
/// whether an applied auxiliary receipt supersedes a tool refusal.
pub fn is_auxiliary<'a, I, J>(changes: I, has_delegated: bool, notes: J) -> bool
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
    J: IntoIterator<Item = &'a str>,
{
    if has_delegated {
        return false;
    }
    let mut any_change = false;
    for (runtime, channel) in changes {
        any_change = true;
        if !(runtime == "agentfile" || runtime == "git" || channel == "shell") {
            return false;
        }
    }
    if any_change {
        return true;
    }
    let mut any_note = false;
    for note in notes {
        any_note = true;
        if !(note.starts_with("shell:") || note.starts_with("git hook:")) {
            return false;
        }
    }
    any_note
}

/// Public metadata from one setup receipt, without private file snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiptSummary {
    pub id: String,
    pub phase: Phase,
    /// Normalized runtime names requested on the command line; empty means all
    /// installed runtimes.
    pub targets: Vec<String>,
    /// Runtime names touched by file changes or delegated steps in the plan.
    pub change_runtimes: Vec<String>,
    /// Whether every change/delegated step is a removal (`setup --remove`).
    pub removal: bool,
    /// Whether every step belongs to an auxiliary non-tool receipt
    /// (`agentfile`, `git`, or `shell`-only).
    pub auxiliary: bool,
    pub reason: Option<String>,
    pub next_command: Option<String>,
}

/// Whether `runtime` still has any supported local setup channel that is
/// missing, unverified, or outdated.
pub fn runtime_needs_setup(runtime: &crate::runtime::RuntimeInfo) -> bool {
    use crate::runtime::{SupportTier, Wiring};
    runtime.support_tier != SupportTier::InventoryOnly
        && !runtime.in_browser()
        && (matches!(runtime.mcp, Wiring::Missing | Wiring::Unverified)
            || matches!(runtime.hooks, Wiring::Missing | Wiring::Unverified)
            || runtime.hooks_outdated())
}

/// The latest unfinished setup attempt that still applies to `runtime`, from
/// `receipts_newest_first`.
///
/// Auxiliary receipts (`agentfile`, `git`, `shell`-only) and read-only
/// `prepared` previews (carrying no recorded failure reason) are ignored so
/// running `setup --preview` never masks a refusal or interrupted run. A newer
/// `applied` or `undone` receipt covering the runtime supersedes older
/// attempts.
pub fn latest_unfinished(
    receipts_newest_first: &[ReceiptSummary],
    runtime: &crate::runtime::RuntimeInfo,
) -> Option<UnfinishedSetup> {
    let name = runtime.name.as_str();
    let needs_setup = runtime_needs_setup(runtime);
    for receipt in receipts_newest_first {
        if receipt.auxiliary {
            continue;
        }
        if receipt.phase == Phase::Prepared && receipt.reason.is_none() {
            continue;
        }
        let explicitly_covers = receipt.targets.iter().any(|t| t == name)
            || receipt.change_runtimes.iter().any(|r| r == name);
        let covers_as_all = receipt.targets.is_empty()
            && (receipt.phase == Phase::Applied
                || (receipt.phase == Phase::Refused
                    && receipt.change_runtimes.is_empty()
                    && runtime.installed()
                    && needs_setup));
        if !explicitly_covers && !covers_as_all {
            continue;
        }
        match receipt.phase {
            Phase::Applied | Phase::Undone => return None,
            Phase::Applying => {
                return Some(UnfinishedSetup {
                    id: receipt.id.clone(),
                    phase: Phase::Applying,
                    write_state: WriteState::PartlyWritten,
                    reason: receipt.reason.clone(),
                    next_command: Some(format!("agentdocker setup --apply {}", receipt.id)),
                });
            }
            Phase::Undoing => {
                return Some(UnfinishedSetup {
                    id: receipt.id.clone(),
                    phase: Phase::Undoing,
                    write_state: WriteState::PartlyUndone,
                    reason: receipt.reason.clone(),
                    next_command: Some(format!("agentdocker setup --undo {}", receipt.id)),
                });
            }
            Phase::Refused | Phase::Prepared => {
                let per_agent = crate::runtime::spec(name)
                    .is_some_and(|s| s.mcp == crate::runtime::McpWiring::AgentConfig);
                if !needs_setup && !(explicitly_covers && per_agent) {
                    return None;
                }
                return Some(UnfinishedSetup {
                    id: receipt.id.clone(),
                    phase: receipt.phase,
                    write_state: WriteState::NeverWritten,
                    reason: receipt.reason.clone(),
                    next_command: receipt.next_command.clone(),
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every (phase, move) pair, pinned: the moves that are legal, where
    /// each goes, and the three an apply is refused for.
    #[test]
    fn every_phase_and_move_has_one_pinned_outcome() {
        use Phase::*;
        let applies = Ok(Step::Work {
            through: Applying,
            to: Applied,
        });
        let undoes = Ok(Step::Work {
            through: Undoing,
            to: Undone,
        });
        let table = [
            (Prepared, false, applies),
            (Prepared, true, Ok(Step::Record(Undone))),
            (Applying, false, applies),
            (Applying, true, undoes),
            (Applied, false, Ok(Step::Stay)),
            (Applied, true, undoes),
            (Undoing, false, Err(Refusal::UndoUnfinished)),
            (Undoing, true, undoes),
            (Undone, false, Err(Refusal::Undone)),
            (Undone, true, Ok(Step::Stay)),
            (Refused, false, Err(Refusal::Refused)),
            (Refused, true, Ok(Step::Stay)),
        ];
        for (phase, undo, outcome) in table {
            assert_eq!(phase.next(undo), outcome, "{phase}, undo={undo}");
        }
        for phase in Phase::ALL {
            for undo in [false, true] {
                assert!(
                    table.iter().any(|row| (row.0, row.1) == (phase, undo)),
                    "{phase}, undo={undo} is not in the table"
                );
            }
        }
    }

    /// An undo is never refused for the phase, undone and refused are
    /// terminal, and a move's work is recorded through the in-progress phase
    /// of its own direction.
    #[test]
    fn undone_is_terminal_and_work_passes_through_its_own_in_progress_phase() {
        for phase in Phase::ALL {
            assert!(phase.next(true).is_ok(), "{phase}");
            for undo in [false, true] {
                if let Ok(Step::Work { through, to }) = phase.next(undo) {
                    assert!(through.in_progress() && !to.in_progress());
                    assert_eq!(through.next(undo), phase.next(undo), "a resume");
                    assert_eq!(to.next(undo), Ok(Step::Stay));
                }
            }
        }
        assert_eq!(Phase::Undone.next(false), Err(Refusal::Undone));
        assert_eq!(Phase::Undone.next(true), Ok(Step::Stay));
        assert_eq!(Phase::Refused.next(false), Err(Refusal::Refused));
        assert_eq!(Phase::Refused.next(true), Ok(Step::Stay));
    }

    /// A settled phase names one state of the files; only a phase that
    /// recorded a start allows a mix.
    #[test]
    fn only_an_in_progress_phase_allows_a_mix_of_before_and_after() {
        use Phase::*;
        for (phase, files) in [
            (Prepared, Files::Before),
            (Applying, Files::Either),
            (Applied, Files::After),
            (Undoing, Files::Either),
            (Undone, Files::Before),
            (Refused, Files::Before),
        ] {
            assert_eq!(phase.files(), files, "{phase}");
            assert_eq!(phase.in_progress(), files == Files::Either, "{phase}");
        }
    }

    /// The six words read and write as a bare JSON string, and any other word
    /// is refused.
    #[test]
    fn the_six_words_round_trip_unchanged_and_an_unknown_word_is_refused() {
        use Phase::*;
        let words = [
            (Prepared, "prepared"),
            (Applying, "applying"),
            (Applied, "applied"),
            (Undoing, "undoing"),
            (Undone, "undone"),
            (Refused, "refused"),
        ];
        assert_eq!(words.map(|(phase, _)| phase), Phase::ALL);
        for (phase, word) in words {
            let json = format!("\"{word}\"");
            assert_eq!(serde_json::to_string(&phase).unwrap(), json);
            assert_eq!(serde_json::from_str::<Phase>(&json).unwrap(), phase);
            assert_eq!(serde_json::to_value(phase).unwrap(), word);
            assert_eq!(word.parse::<Phase>().unwrap(), phase);
            assert_eq!(phase.to_string(), word);
        }
        for unknown in ["paused", "Applied", "APPLIED", " applied", ""] {
            assert_eq!(
                unknown.parse::<Phase>(),
                Err(UnknownPhase(unknown.to_owned()))
            );
            let error = serde_json::from_value::<Phase>(serde_json::json!(unknown)).unwrap_err();
            assert!(
                error.to_string().contains(&format!(
                    "unreadable setup receipt: unknown phase `{unknown}`"
                )),
                "{error}"
            );
        }
        for other in ["null", "1", "{}", "[\"applied\"]"] {
            assert!(serde_json::from_str::<Phase>(other).is_err(), "{other}");
        }
    }

    fn runtime_fixture(
        name: &str,
        installed: bool,
        mcp: crate::runtime::Wiring,
        hooks: crate::runtime::Wiring,
    ) -> crate::runtime::RuntimeInfo {
        let (support_tier, missing_capabilities) = crate::runtime::support_of(name);
        crate::runtime::RuntimeInfo {
            name: name.into(),
            vendor: "fixture".into(),
            label: name.into(),
            cli: installed.then(|| "/bin/tool".into()),
            mcp,
            hooks,
            support_tier,
            missing_capabilities,
            ..Default::default()
        }
    }

    #[test]
    fn refusal_kind_derives_next_command_and_round_trips() {
        for (kind, word) in [
            (RefusalKind::InactiveExecutable, "inactive_executable"),
            (RefusalKind::ClaudeMcpNeedsReview, "claude_mcp_needs_review"),
            (RefusalKind::ClaudeCliNeeded, "claude_cli_needed"),
            (RefusalKind::Other, "other"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), word);
            assert_eq!(
                serde_json::from_value::<RefusalKind>(serde_json::json!(word)).unwrap(),
                kind
            );
        }
        assert_eq!(
            RefusalKind::InactiveExecutable.next_command(&[]),
            "agentdocker setup"
        );
        assert_eq!(
            RefusalKind::InactiveExecutable.next_command(&["codex".into()]),
            "agentdocker setup codex"
        );
        assert_eq!(
            RefusalKind::ClaudeMcpNeedsReview.next_command(&[]),
            "agentdocker setup claude-code --health"
        );
        assert_eq!(
            RefusalKind::ClaudeCliNeeded.next_command(&[]),
            "agentdocker setup claude-code --preview"
        );
        assert_eq!(
            RefusalKind::Other.next_command(&[]),
            "agentdocker setup --preview"
        );
        assert_eq!(
            RefusalKind::Other.next_command(&["claude-code".into(), "codex".into()]),
            "agentdocker setup claude-code codex --preview"
        );
    }

    #[test]
    fn unfinished_summary_distinguishes_partly_written_from_never_written() {
        let applying = UnfinishedSetup {
            id: "11111111-1111-4111-8111-111111111111".into(),
            phase: Phase::Applying,
            write_state: WriteState::PartlyWritten,
            reason: Some("claude mcp add failed".into()),
            next_command: Some(
                "agentdocker setup --apply 11111111-1111-4111-8111-111111111111".into(),
            ),
        };
        let line = applying.summary_line();
        assert!(line.contains("partly written"), "{line}");
        assert!(
            line.contains("agentdocker setup --apply 11111111-1111-4111-8111-111111111111"),
            "{line}"
        );
        assert!(
            line.contains("agentdocker setup --undo 11111111-1111-4111-8111-111111111111"),
            "{line}"
        );

        let refused = UnfinishedSetup {
            id: "22222222-2222-4222-8222-222222222222".into(),
            phase: Phase::Refused,
            write_state: WriteState::NeverWritten,
            reason: Some("Claude Code MCP configuration needs review".into()),
            next_command: Some("agentdocker setup claude-code --health".into()),
        };
        let line = refused.summary_line();
        assert!(line.contains("never written"), "{line}");
        assert!(!line.contains("partly written"), "{line}");
        assert!(
            line.contains("agentdocker setup claude-code --health"),
            "{line}"
        );

        let undoing = UnfinishedSetup {
            id: "33333333-3333-4333-8333-333333333333".into(),
            phase: Phase::Undoing,
            write_state: WriteState::PartlyUndone,
            reason: None,
            next_command: Some(
                "agentdocker setup --undo 33333333-3333-4333-8333-333333333333".into(),
            ),
        };
        let line = undoing.summary_line();
        assert!(line.contains("partly undone"), "{line}");
        assert!(
            line.contains("agentdocker setup --undo 33333333-3333-4333-8333-333333333333"),
            "{line}"
        );
    }

    #[test]
    fn latest_unfinished_respects_previews_auxiliary_receipts_and_supersession() {
        use crate::runtime::Wiring;
        let claude = runtime_fixture("claude-code", true, Wiring::Unverified, Wiring::Missing);
        let codex = runtime_fixture("codex", true, Wiring::Missing, Wiring::Missing);
        let cursor_uninstalled =
            runtime_fixture("cursor", false, Wiring::Missing, Wiring::Unsupported);
        let codex_wired = runtime_fixture("codex", true, Wiring::Wired, Wiring::Wired);

        let refused_plain = ReceiptSummary {
            id: "refused-1".into(),
            phase: Phase::Refused,
            targets: vec![],
            change_runtimes: vec![],
            removal: false,
            auxiliary: false,
            reason: Some("Claude Code MCP configuration needs review".into()),
            next_command: Some("agentdocker setup claude-code --health".into()),
        };
        let readonly_preview = ReceiptSummary {
            id: "preview-1".into(),
            phase: Phase::Prepared,
            targets: vec!["claude-code".into()],
            change_runtimes: vec!["claude-code".into()],
            removal: false,
            auxiliary: false,
            reason: None,
            next_command: None,
        };
        let auxiliary_shell = ReceiptSummary {
            id: "shell-1".into(),
            phase: Phase::Applying,
            targets: vec![],
            change_runtimes: vec!["claude-code".into()],
            removal: false,
            auxiliary: true,
            reason: Some("shell edit failed".into()),
            next_command: Some("agentdocker setup --apply shell-1".into()),
        };

        // Read-only previews and auxiliary receipts do not hide or fabricate an unfinished tool setup.
        let receipts = vec![auxiliary_shell, readonly_preview, refused_plain.clone()];
        let claude_hit = latest_unfinished(&receipts, &claude).expect("claude sees refusal");
        assert_eq!(claude_hit.id, "refused-1");
        assert_eq!(claude_hit.write_state, WriteState::NeverWritten);
        assert_eq!(
            latest_unfinished(&receipts, &codex).map(|u| u.id),
            Some("refused-1".into())
        );
        assert_eq!(
            latest_unfinished(&receipts, &cursor_uninstalled),
            None,
            "plain refusal never attaches to an uninstalled tool"
        );
        assert_eq!(
            latest_unfinished(&receipts, &codex_wired),
            None,
            "already-wired tool ignores stale NeverWritten refusal"
        );

        // A targeted Applied receipt for codex supersedes codex while leaving claude-code reported.
        let codex_applied = ReceiptSummary {
            id: "applied-codex".into(),
            phase: Phase::Applied,
            targets: vec!["codex".into()],
            change_runtimes: vec!["codex".into()],
            removal: false,
            auxiliary: false,
            reason: None,
            next_command: None,
        };
        let after_codex = vec![codex_applied, refused_plain.clone()];
        assert_eq!(latest_unfinished(&after_codex, &codex), None);
        assert_eq!(
            latest_unfinished(&after_codex, &claude).map(|u| u.id),
            Some("refused-1".into())
        );

        // A plain Applied receipt (empty targets) supersedes everything before it.
        let plain_applied = ReceiptSummary {
            id: "applied-all".into(),
            phase: Phase::Applied,
            targets: vec![],
            change_runtimes: vec!["claude-code".into()],
            removal: false,
            auxiliary: false,
            reason: None,
            next_command: None,
        };
        let after_plain = vec![plain_applied, refused_plain];
        assert_eq!(latest_unfinished(&after_plain, &claude), None);
        assert_eq!(latest_unfinished(&after_plain, &codex), None);

        // An Applying receipt still reports PartlyWritten even if MCP/hooks appear wired.
        let applying_codex = ReceiptSummary {
            id: "applying-codex".into(),
            phase: Phase::Applying,
            targets: vec!["codex".into()],
            change_runtimes: vec!["codex".into()],
            removal: false,
            auxiliary: false,
            reason: Some("skill write failed".into()),
            next_command: None,
        };
        let hit = latest_unfinished(&[applying_codex], &codex_wired)
            .expect("partly written apply stays visible until resumed or undone");
        assert_eq!(hit.write_state, WriteState::PartlyWritten);
        assert_eq!(hit.phase, Phase::Applying);
    }

    #[test]
    fn unknown_write_state_deserializes_and_summarizes_without_guessing_writes() {
        let decoded: WriteState = serde_json::from_value(serde_json::json!("migrating")).unwrap();
        assert_eq!(decoded, WriteState::Unknown);
        let unfinished = UnfinishedSetup {
            id: "44444444-4444-4444-8444-444444444444".into(),
            phase: Phase::Applying,
            write_state: decoded,
            reason: Some("future state".into()),
            next_command: Some("agentdocker setup --list".into()),
        };
        let line = unfinished.summary_line();
        assert!(line.contains("did not complete"), "{line}");
        assert!(
            !line.contains("never written") && !line.contains("partly written"),
            "{line}"
        );
        assert!(line.contains("agentdocker setup --list"), "{line}");
    }

    #[test]
    fn is_auxiliary_covers_changes_and_no_change_shell_or_git_hook_notes() {
        assert!(is_auxiliary(
            [("claude-code", "shell")],
            false,
            std::iter::empty()
        ));
        assert!(is_auxiliary(
            [("git", "pre-commit hook")],
            false,
            std::iter::empty()
        ));
        assert!(is_auxiliary(
            [("agentfile", "agentfile")],
            false,
            std::iter::empty()
        ));
        assert!(is_auxiliary(
            std::iter::empty(),
            false,
            ["shell: ~/.zshrc already starts every `claude` with the channel flag"]
        ));
        assert!(is_auxiliary(
            std::iter::empty(),
            false,
            ["git hook: /repo/.git/hooks/pre-commit already refuses commits"]
        ));
        assert!(!is_auxiliary(
            [("claude-code", "hooks")],
            false,
            std::iter::empty()
        ));
        assert!(!is_auxiliary(
            [("claude-code", "shell")],
            true,
            std::iter::empty()
        ));
        assert!(!is_auxiliary(std::iter::empty(), false, std::iter::empty()));
        assert!(!is_auxiliary(
            std::iter::empty(),
            false,
            ["Restart the selected provider session after applying."]
        ));
    }
}
