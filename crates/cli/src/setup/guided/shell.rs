//! A receipt describes a proposed write, a startup file describes the next
//! terminal, and only the caller can tell us about the terminal in front of us.
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use agentdocker_core::setup::{Phase, ReceiptSummary};
use agentdocker_host::{
    dirs, procinfo,
    runtimes::{
        Roots, setup_receipts,
        shell::{self, Shell, ShellState},
    },
};
use serde::Serialize;

use super::{Action, Plan, check_executable, check_file, parse_plan, receipt};

pub(crate) struct ShellStatus {
    selected: Option<Shell>,
    state: ShellState,
    default_zsh: PathBuf,
}

#[derive(Serialize)]
pub(crate) struct Report {
    installed: bool,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    check: Option<&'static str>,
}

pub(crate) fn shell_status() -> ShellStatus {
    ShellStatus::observe(&Roots::from_env())
}

impl ShellStatus {
    pub(super) fn observe(roots: &Roots) -> Self {
        let selected = shell::shell(roots);
        let state = selected
            .as_ref()
            .map_or(ShellState::Unsupported, shell::file_state);
        Self {
            selected,
            state,
            default_zsh: roots.home.join(".zshrc"),
        }
    }

    /// All three wrappers in the selected file. No process or receipt lookup
    /// is needed for the typed-launch hint in the session list.
    pub(crate) fn installed(&self) -> bool {
        matches!(self.state, ShellState::Current | ShellState::BeforeMarker)
    }

    pub(crate) fn inventory(&self) -> Report {
        let dir = dirs::home().join(agentdocker_core::paths::SETUP_DIR);
        let summaries = if matches!(self.state, ShellState::Missing | ShellState::Unverified) {
            setup_receipts::read_summaries(&dir)
        } else {
            Vec::new()
        };
        self.report(&dir, &summaries)
    }

    /// One-line footer for `agentdocker ps` when at least one listed live
    /// session reads "Messages may wait for its next prompt" because it was
    /// started outside AgentDocker's live channel. Reuses [`Self::reading`]
    /// so `ps`, `runtimes`, and `setup --health` share one shell reading.
    pub(crate) fn ps_footer(&self) -> Option<String> {
        let dir = dirs::home().join(agentdocker_core::paths::SETUP_DIR);
        let summaries = if matches!(self.state, ShellState::Missing | ShellState::Unverified) {
            setup_receipts::read_summaries(&dir)
        } else {
            Vec::new()
        };
        self.ps_footer_at(&dir, &summaries)
    }

    pub(super) fn ps_footer_at(&self, dir: &Path, summaries: &[ReceiptSummary]) -> Option<String> {
        let reading = match &self.selected {
            None => Reading::Unsupported,
            Some(selected) => self.reading(selected, dir, summaries),
        };
        reading.ps_footer()
    }

    pub(super) fn report(&self, dir: &Path, summaries: &[ReceiptSummary]) -> Report {
        let reading = match &self.selected {
            None => Reading::Unsupported,
            Some(selected) => self.reading(selected, dir, summaries),
        };
        let check = match &reading {
            Reading::NotLoaded(s) => Some(match s.name {
                "zsh" => "whence -w claude codex agy",
                _ => "type -t claude codex agy",
            }),
            _ => None,
        };
        Report {
            installed: self.installed(),
            message: reading.message(),
            check,
        }
    }

    fn reading<'a>(
        &'a self,
        selected: &'a Shell,
        dir: &Path,
        summaries: &'a [ReceiptSummary],
    ) -> Reading<'a> {
        match self.state {
            ShellState::Current => match interactive_parent(selected.name) {
                Some(pid)
                    if std::env::var(shell::MARKER).ok()
                        == Some(format!("{}:{}:{pid}", shell::MARKER_VERSION, selected.name)) =>
                {
                    Reading::Loaded(&selected.rc)
                }
                Some(_) => Reading::NotLoaded(selected),
                None => Reading::Installed(&selected.rc),
            },
            ShellState::BeforeMarker | ShellState::Legacy => Reading::Older(&selected.rc),
            ShellState::Unsupported => Reading::Unsupported,
            ShellState::Missing | ShellState::Unverified => {
                if let Some(plan) = preview(dir, summaries, &selected.rc) {
                    return plan;
                }
                // Older versions always chose ~/.zshrc, even with ZDOTDIR.
                if selected.name == "zsh" && self.default_zsh != selected.rc {
                    let other = Shell {
                        name: "zsh",
                        rc: self.default_zsh.clone(),
                    };
                    if matches!(
                        shell::file_state(&other),
                        ShellState::Current | ShellState::BeforeMarker
                    ) {
                        return Reading::Elsewhere(
                            &self.default_zsh,
                            &selected.rc,
                            interactive_parent(selected.name).is_some(),
                        );
                    }
                }
                Reading::Hint
            }
        }
    }
}

// A shell variable is inherited by scripts, nested shells and apps. Never
// follow the process tree looking for an ancestor that matches the marker.
fn interactive_parent(name: &str) -> Option<u32> {
    #[cfg(unix)]
    let pid = std::os::unix::process::parent_id();
    #[cfg(not(unix))]
    let pid = procinfo::parent_id();
    if procinfo::executable_path_of(pid).ok()?.file_name()? != name
        || std::env::var_os("AGENTDOCKER_AGENT_ID")
            .is_some_and(|id| !id.is_empty() && id != agentdocker_core::HUMAN)
        || crate::sender::provider_environment(|key| std::env::var_os(key)).is_some()
    {
        return None;
    }
    let args = procinfo::arguments(pid)?;
    // Explicit -i includes shells run with -ic. Otherwise require a terminal
    // and no command string or script argument. Unknown options fail closed.
    for arg in args.iter().skip(1) {
        if arg == "--interactive"
            || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('i'))
        {
            return Some(pid);
        }
        if !matches!(
            arg.as_str(),
            "-l" | "--login" | "-f" | "--norc" | "--noprofile"
        ) {
            return None;
        }
    }
    std::io::stdin().is_terminal().then_some(pid)
}

/// Use the newest prepared shell change for this exact path. Read only
/// private snapshots, never the read/write handle used by an apply.
fn preview<'a>(dir: &Path, summaries: &'a [ReceiptSummary], path: &Path) -> Option<Reading<'a>> {
    for summary in summaries
        .iter()
        .filter(|s| s.auxiliary && s.phase == Phase::Prepared && !s.removal)
    {
        let file = receipt(dir, &summary.id)
            .ok()
            .and_then(|p| dirs::open_private_snapshot(&p).ok());
        let Some(plan) = file.and_then(|file| parse_plan(file, &summary.id).ok()) else {
            continue;
        };
        let [change] = plan.changes.as_slice() else {
            continue;
        };
        if change.channel != "shell"
            || change.path != path
            || change.removal
            || !plan.delegated.is_empty()
        {
            continue;
        }
        return Some(
            if plan.phase == Phase::Prepared
                && check_executable(&plan).is_ok()
                && check_file(change, plan.phase).is_ok()
            {
                Reading::Prepared(&summary.id)
            } else {
                Reading::Stale
            },
        );
    }
    None
}

pub(super) fn ending(
    roots: &Roots,
    plan: &Plan,
    action: &Action<'_>,
    shell: bool,
) -> Option<String> {
    let change = plan
        .changes
        .iter()
        .find(|c| c.channel == "shell" && !c.removal);
    if shell && matches!(action, Action::Preview) {
        if change.is_some() {
            return Some(Reading::Preview(&plan.id).message());
        }
        let Some(selected) = shell::shell(roots) else {
            return Some(Reading::Unsupported.message());
        };
        return Some(
            if shell::file_state(&selected) == ShellState::Current {
                Reading::Installed(&selected.rc)
            } else {
                Reading::Stale
            }
            .message(),
        );
    }
    if !matches!(action, Action::Apply(_)) || plan.phase != Phase::Applied {
        return None;
    }
    let change = change?;
    // The apply may be a saved plan from an older release or another
    // environment. Verify the exact file in the receipt, not today's SHELL.
    let name = match change.path.file_name()?.to_str()? {
        ".zshrc" => "zsh",
        ".bashrc" => "bash",
        "config.fish" => "fish",
        _ => return None,
    };
    let selected = Shell {
        name,
        rc: change.path.clone(),
    };
    Some(
        match shell::file_state(&selected) {
            ShellState::Current => Reading::Installed(&selected.rc),
            ShellState::BeforeMarker | ShellState::Legacy => Reading::Older(&selected.rc),
            _ => Reading::Stale,
        }
        .message(),
    )
}

enum Reading<'a> {
    Preview(&'a str),
    Prepared(&'a str),
    Stale,
    Installed(&'a Path),
    Loaded(&'a Path),
    NotLoaded(&'a Shell),
    Elsewhere(&'a Path, &'a Path, bool),
    Older(&'a Path),
    Hint,
    Unsupported,
}

impl Reading<'_> {
    fn message(&self) -> String {
        match self {
            Self::Preview(id) => format!("Nothing changed. To install the wrappers, run `agentdocker setup --apply {id}`."),
            Self::Prepared(id) => format!("Nothing is installed yet. Run `agentdocker setup --apply {id}`."),
            Self::Stale => "The saved shell plan no longer matches. Run `agentdocker setup --shell` again.".into(),
            Self::Installed(file) => format!("The wrappers are in {}. New terminals that read this file load them.", file.display()),
            Self::Loaded(file) => format!("The wrappers are loaded in this shell (from {}).", file.display()),
            Self::NotLoaded(s) => format!("The wrappers are in {}; this shell has not loaded them. Open a new terminal.", s.rc.display()),
            Self::Elsewhere(file, selected, true) => format!("The wrappers are in {}, which this shell does not read (it reads {}). Run `agentdocker setup --shell` again.", file.display(), selected.display()),
            Self::Elsewhere(file, selected, false) => format!("The wrappers are in {}. The selected startup file is {}. Run `agentdocker setup --shell` again.", file.display(), selected.display()),
            Self::Older(file) => format!("The AgentDocker block in {} is an older version. Run `agentdocker setup --shell` to preview an update.", file.display()),
            Self::Hint => "`agentdocker setup --shell` wires `claude`, `codex`, and `agy` in your shell for guided terminal start and idle wake (previewed first; `setup --undo` takes it back).".into(),
            Self::Unsupported => format!("Your shell is not one `setup --shell` knows (zsh, bash, fish). Use `agentdocker start` in a project folder, or start Claude Code as `claude {}`.", shell::CLAUDE_CHANNEL_FLAG),
        }
    }

    fn ps_footer(&self) -> Option<String> {
        const PREFIX: &str =
            "Typed `claude`, `codex` and `agy` are not woken while idle on this machine.";
        match self {
            Self::Loaded(_) | Self::Installed(_) => None,
            Self::Hint => Some(format!("{PREFIX} Run `agentdocker setup --shell`.")),
            Self::Unsupported => Some(format!("{PREFIX} Start them with `agentdocker start`.")),
            Self::Preview(_)
            | Self::Prepared(_)
            | Self::Stale
            | Self::NotLoaded(_)
            | Self::Elsewhere(..)
            | Self::Older(_) => Some(format!("{PREFIX} {}", self.message())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_footer_covers_every_shell_reading() {
        let rc = PathBuf::from("/home/tester/.zshrc");
        let other = PathBuf::from("/home/tester/zdot/.zshrc");
        let zsh = Shell {
            name: "zsh",
            rc: rc.clone(),
        };
        assert_eq!(Reading::Loaded(&rc).ps_footer(), None);
        assert_eq!(Reading::Installed(&rc).ps_footer(), None);
        assert_eq!(
            Reading::Hint.ps_footer().as_deref(),
            Some(
                "Typed `claude`, `codex` and `agy` are not woken while idle on this machine. Run `agentdocker setup --shell`."
            )
        );
        assert_eq!(
            Reading::Unsupported.ps_footer().as_deref(),
            Some(
                "Typed `claude`, `codex` and `agy` are not woken while idle on this machine. Start them with `agentdocker start`."
            )
        );
        for (reading, expected_tail) in [
            (
                Reading::Prepared("plan-123"),
                "Nothing is installed yet. Run `agentdocker setup --apply plan-123`.",
            ),
            (
                Reading::Stale,
                "The saved shell plan no longer matches. Run `agentdocker setup --shell` again.",
            ),
            (
                Reading::NotLoaded(&zsh),
                "The wrappers are in /home/tester/.zshrc; this shell has not loaded them. Open a new terminal.",
            ),
            (
                Reading::Elsewhere(&rc, &other, true),
                "The wrappers are in /home/tester/.zshrc, which this shell does not read (it reads /home/tester/zdot/.zshrc). Run `agentdocker setup --shell` again.",
            ),
            (
                Reading::Elsewhere(&rc, &other, false),
                "The wrappers are in /home/tester/.zshrc. The selected startup file is /home/tester/zdot/.zshrc. Run `agentdocker setup --shell` again.",
            ),
            (
                Reading::Older(&rc),
                "The AgentDocker block in /home/tester/.zshrc is an older version. Run `agentdocker setup --shell` to preview an update.",
            ),
        ] {
            let line = reading.ps_footer().expect("footer expected");
            assert_eq!(
                line,
                format!(
                    "Typed `claude`, `codex` and `agy` are not woken while idle on this machine. {expected_tail}"
                )
            );
        }
    }
}
