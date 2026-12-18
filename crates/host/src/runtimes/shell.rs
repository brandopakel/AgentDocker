//! The person's shell: guided terminal start and idle wake when typing
//! `claude`, `codex`, or `agy` in an interactive terminal. `agentdocker setup
//! --shell` previews one marked block in the shell's startup file. Setup can take
//! it back or upgrade earlier blocks in place.
use std::path::{Path, PathBuf};

use agentdocker_core::runtime::{RUNTIMES, Wiring};

use super::Roots;

pub const BEGIN: &str = "# >>> agentdocker >>>";
pub const END: &str = "# <<< agentdocker <<<";
pub const MARKER: &str = "AGENTDOCKER_SHELL_WRAPPERS";
pub const MARKER_VERSION: &str = "v1";
/// The flag Claude Code takes during the research preview, naming our
/// MCP server entry.
pub const CLAUDE_CHANNEL_FLAG: &str = "--dangerously-load-development-channels server:agentdocker";

/// Detailed state of the shell startup block, distinguishing an earlier
/// recognised AgentDocker install (`Legacy`, upgradable in place) from an
/// unknown/modified block (`Unverified`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellState {
    Unsupported,
    Missing,
    Legacy,       // Claude alone
    BeforeMarker, // all three tools, without evidence of loading
    Current,
    Unverified,
}

/// The person's login shell: `$SHELL` when a shell set it, else the
/// passwd entry, which is what a daemon or an app started by launchd or
/// systemd — with no shell in its environment — has to go by.
pub fn login_shell() -> Option<String> {
    login_shell_of(std::env::var_os("SHELL"))
}

/// The login shell of a process whose `$SHELL` is `shell`.
pub(super) fn login_shell_of(shell: Option<std::ffi::OsString>) -> Option<String> {
    if let Some(shell) = shell
        && !shell.is_empty()
    {
        return Some(shell.to_string_lossy().into_owned());
    }
    passwd_shell()
}

#[cfg(unix)]
fn passwd_shell() -> Option<String> {
    // SAFETY: getpwuid_r writes into buffers we own and returns a pointer
    // into them; nothing is retained past this function.
    unsafe {
        let mut entry: libc::passwd = std::mem::zeroed();
        let mut buffer = vec![0u8; 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let status = libc::getpwuid_r(
            libc::getuid(),
            &mut entry,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        );
        if status != 0 || result.is_null() || entry.pw_shell.is_null() {
            return None;
        }
        let shell = std::ffi::CStr::from_ptr(entry.pw_shell)
            .to_string_lossy()
            .into_owned();
        (!shell.is_empty()).then_some(shell)
    }
}

#[cfg(not(unix))]
fn passwd_shell() -> Option<String> {
    None
}

/// A shell whose startup file we know how to extend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shell {
    pub name: &'static str,
    pub rc: PathBuf,
}

/// The person's login shell from `$SHELL`, when it is one of the three we
/// know; anything else is not supported rather than guessed at.
pub fn shell(roots: &Roots) -> Option<Shell> {
    let name = roots.shell.as_deref()?;
    let name = Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(name);
    let (name, rc) = match name {
        "zsh" => (
            "zsh",
            roots.zdotdir.as_ref().unwrap_or(&roots.home).join(".zshrc"),
        ),
        "bash" => ("bash", roots.home.join(".bashrc")),
        "fish" => ("fish", roots.home.join(".config/fish/config.fish")),
        _ => return None,
    };
    Some(Shell { name, rc })
}

/// Earlier `agentdocker setup --shell` blocks recognised as valid prior
/// installs (upgradable in place without reading `Unverified`).
pub fn legacy_blocks(shell: &str) -> Vec<String> {
    let body = match shell {
        "fish" => format!(
            "function claude\n    AGENTDOCKER_CLAUDE_CHANNEL_INPUT=1 command claude {CLAUDE_CHANNEL_FLAG} $argv\nend"
        ),
        _ => format!(
            "claude() {{ AGENTDOCKER_CLAUDE_CHANNEL_INPUT=1 command claude {CLAUDE_CHANNEL_FLAG} \"$@\"; }}"
        ),
    };
    vec![format!(
        "{BEGIN} wake idle Claude Code sessions: every `claude` carries the channel flag (agentdocker setup --shell)\n{body}\n{END}\n"
    )]
}

/// The guided-start shell block for `shell`: wraps every runtime with a
/// [`agentdocker_core::runtime::LaunchBinding`] (`claude`, `codex`, `agy`),
/// delegating to `agentdocker start --from-shell <runtime> -- "$@"` only when
/// `agentdocker` is on `PATH` and falling straight back to `command <cli>`
/// otherwise (never `|| command <cli>`, which would re-run after non-zero exit).
pub fn block(shell: &str) -> String {
    // Diagnostic evidence only. A nested shell may inherit this value,
    // so the caller must also check the direct parent's PID and identity.
    let marker = match shell {
        "fish" => format!("set -gx {MARKER} {MARKER_VERSION}:fish:$fish_pid\n"),
        _ => format!("export {MARKER}={MARKER_VERSION}:{shell}:$$\n"),
    };
    guided_block(shell, &marker)
}

fn guided_block(shell: &str, marker: &str) -> String {
    let wrapped: Vec<(&str, &str)> = RUNTIMES
        .iter()
        .filter(|spec| spec.launch_binding.is_some())
        .filter_map(|spec| spec.clis.first().map(|cli| (*cli, spec.name)))
        .collect();
    let body = match shell {
        "fish" => wrapped
            .iter()
            .map(|(cli, runtime)| {
                format!(
                    "function {cli}\n    if type -q agentdocker\n        agentdocker start --from-shell {runtime} -- $argv\n    else\n        command {cli} $argv\n    end\nend"
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => wrapped
            .iter()
            .map(|(cli, runtime)| {
                format!(
                    "{cli}() {{ if command -v agentdocker >/dev/null 2>&1; then agentdocker start --from-shell {runtime} -- \"$@\"; else command {cli} \"$@\"; fi; }}"
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    format!(
        "{BEGIN} guided terminal start for claude, codex and agy (agentdocker setup --shell)\n{body}\n{marker}{END}\n"
    )
}

/// The current block in a startup file, when one is there.
pub fn current_block(text: &str) -> Option<&str> {
    let start = text.find(BEGIN)?;
    let end = text[start..].find(END)? + start + END.len();
    let end = text[end..]
        .find('\n')
        .map(|offset| end + offset + 1)
        .unwrap_or(text.len());
    Some(&text[start..end])
}

/// Detailed shell-block status for the person's login shell.
pub fn state(roots: &Roots) -> ShellState {
    let Some(shell) = shell(roots) else {
        return ShellState::Unsupported;
    };
    file_state(&shell)
}

pub fn file_state(shell: &Shell) -> ShellState {
    match super::health::read_configuration(&shell.rc) {
        Ok(text) => match current_block(&text) {
            Some(found) if found == block(shell.name) => ShellState::Current,
            Some(found) if found == guided_block(shell.name, "") => ShellState::BeforeMarker,
            Some(found) if legacy_blocks(shell.name).iter().any(|old| old == found) => {
                ShellState::Legacy
            }
            Some(_) => ShellState::Unverified,
            None => ShellState::Missing,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ShellState::Missing,
        Err(_) => ShellState::Unverified,
    }
}

/// Whether the person's terminal launches have a recognised AgentDocker shell block.
pub fn wiring(roots: &Roots) -> Wiring {
    match state(roots) {
        ShellState::Unsupported => Wiring::Unsupported,
        ShellState::Missing => Wiring::Missing,
        ShellState::Legacy | ShellState::BeforeMarker | ShellState::Current => Wiring::Wired,
        ShellState::Unverified => Wiring::Unverified,
    }
}

/// Per-runtime shell-wrapper wiring: an earlier `claude`-only legacy block
/// reads `Wired` for `claude-code` and `Missing` for `codex`/`antigravity`.
pub fn wiring_for(runtime: &str, roots: &Roots) -> Wiring {
    match state(roots) {
        ShellState::Unsupported => Wiring::Unsupported,
        ShellState::Missing => Wiring::Missing,
        ShellState::BeforeMarker | ShellState::Current => Wiring::Wired,
        ShellState::Legacy => {
            if runtime == "claude-code" {
                Wiring::Wired
            } else {
                Wiring::Missing
            }
        }
        ShellState::Unverified => Wiring::Unverified,
    }
}

/// The startup file with our block: replaced in place when an older one
/// is there, appended after a blank line otherwise. Nothing else moves.
/// `text` with the marked block taken out, and the blank line `with_block`
/// put before it when it was appended; `None` when there is no block.
pub fn without_block(text: &str) -> Option<String> {
    let found = current_block(text)?;
    let start = text.find(found)?;
    let (head, tail) = (&text[..start], &text[start + found.len()..]);
    let head = if tail.is_empty() {
        head.strip_suffix('\n')
            .filter(|h| h.ends_with('\n'))
            .unwrap_or(head)
    } else {
        head
    };
    Some(format!("{head}{tail}"))
}

pub fn with_block(before: Option<&str>, shell: &str) -> String {
    let block = block(shell);
    match before {
        Some(text) => match current_block(text) {
            Some(found) => text.replacen(found, &block, 1),
            None => {
                let mut after = text.to_owned();
                if !after.is_empty() && !after.ends_with('\n') {
                    after.push('\n');
                }
                if !after.is_empty() && !after.ends_with("\n\n") {
                    after.push('\n');
                }
                after.push_str(&block);
                after
            }
        },
        None => block,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(shell: Option<&str>, home: &Path) -> Roots {
        Roots {
            home: home.to_owned(),
            codex_home: None,
            claude_config_dir: None,
            path: vec![],
            install_dirs: vec![],
            desktop_dirs: vec![],
            app_dirs: vec![],
            browser_dirs: vec![],
            shell: shell.map(str::to_owned),
            zdotdir: None,
            versions: false,
            hook_stamps: None,
        }
    }

    #[test]
    fn each_shell_records_its_own_pid_and_keeps_the_previous_wrappers_installed() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, marker) in [
            ("zsh", "export AGENTDOCKER_SHELL_WRAPPERS=v1:zsh:$$"),
            ("bash", "export AGENTDOCKER_SHELL_WRAPPERS=v1:bash:$$"),
            (
                "fish",
                "set -gx AGENTDOCKER_SHELL_WRAPPERS v1:fish:$fish_pid",
            ),
        ] {
            let roots = roots(Some(name), tmp.path());
            let rc = shell(&roots).unwrap().rc;
            std::fs::create_dir_all(rc.parent().unwrap()).unwrap();
            let current = block(name);
            assert!(current.ends_with(&format!("{marker}\n{END}\n")));
            let old = current.replace(&format!("{marker}\n"), "");
            std::fs::write(&rc, &old).unwrap();
            assert_eq!(state(&roots), ShellState::BeforeMarker);
            assert_eq!(wiring_for("codex", &roots), Wiring::Wired);
            assert_eq!(with_block(Some(&old), name), current);
            assert_eq!(without_block(&old).as_deref(), Some(""));
        }
    }

    #[test]
    fn the_block_is_appended_once_replaced_in_place_and_recognised() {
        let tmp = tempfile::tempdir().unwrap();
        let roots = roots(Some("/bin/zsh"), tmp.path());
        assert_eq!(wiring(&roots), Wiring::Missing, "no file yet");
        let rc = tmp.path().join(".zshrc");
        std::fs::write(&rc, "export PATH=$HOME/bin:$PATH").unwrap();
        assert_eq!(wiring(&roots), Wiring::Missing);
        let after = with_block(Some("export PATH=$HOME/bin:$PATH"), "zsh");
        assert!(after.starts_with("export PATH=$HOME/bin:$PATH\n\n# >>> agentdocker >>>"));
        assert!(after.contains(
            "claude() { if command -v agentdocker >/dev/null 2>&1; then agentdocker start --from-shell claude-code -- \"$@\"; else command claude \"$@\"; fi; }"
        ));
        assert!(after.contains(
            "codex() { if command -v agentdocker >/dev/null 2>&1; then agentdocker start --from-shell codex -- \"$@\"; else command codex \"$@\"; fi; }"
        ));
        assert!(after.contains(
            "agy() { if command -v agentdocker >/dev/null 2>&1; then agentdocker start --from-shell antigravity -- \"$@\"; else command agy \"$@\"; fi; }"
        ));
        assert!(
            !after.contains("|| command"),
            "never re-run on non-zero exit"
        );
        assert!(after.ends_with("# <<< agentdocker <<<\n"));
        std::fs::write(&rc, &after).unwrap();
        assert_eq!(state(&roots), ShellState::Current);
        assert_eq!(wiring(&roots), Wiring::Wired);
        assert_eq!(wiring_for("claude-code", &roots), Wiring::Wired);
        assert_eq!(wiring_for("codex", &roots), Wiring::Wired);
        assert_eq!(wiring_for("antigravity", &roots), Wiring::Wired);

        // Previous claude-only install is recognised as Legacy (not Unverified)
        // and upgrades in place while keeping surrounding rc text untouched.
        let legacy = format!(
            "alias ll='ls -l'\n{}export EDITOR=vi\n",
            legacy_blocks("zsh")[0]
        );
        std::fs::write(&rc, &legacy).unwrap();
        assert_eq!(state(&roots), ShellState::Legacy);
        assert_eq!(wiring(&roots), Wiring::Wired);
        assert_eq!(wiring_for("claude-code", &roots), Wiring::Wired);
        assert_eq!(wiring_for("codex", &roots), Wiring::Missing);
        assert_eq!(wiring_for("antigravity", &roots), Wiring::Missing);
        let upgraded = with_block(Some(&legacy), "zsh");
        assert!(upgraded.starts_with("alias ll='ls -l'\n# >>> agentdocker >>>"));
        assert!(upgraded.ends_with("# <<< agentdocker <<<\nexport EDITOR=vi\n"));
        assert_eq!(current_block(&upgraded), Some(block("zsh").as_str()));

        // An unrecognised/edited block still reads Unverified and can be replaced.
        let old = format!(
            "alias ll='ls -l'\n{BEGIN} old\nclaude() {{ command claude; }}\n{END}\nexport EDITOR=vi\n"
        );
        std::fs::write(&rc, &old).unwrap();
        assert_eq!(state(&roots), ShellState::Unverified);
        assert_eq!(wiring(&roots), Wiring::Unverified);
        let replaced = with_block(Some(&old), "zsh");
        assert!(replaced.starts_with("alias ll='ls -l'\n# >>> agentdocker >>>"));
        assert!(replaced.ends_with("# <<< agentdocker <<<\nexport EDITOR=vi\n"));
        assert_eq!(current_block(&replaced), Some(block("zsh").as_str()));
        assert_eq!(with_block(None, "zsh"), block("zsh"));
    }

    /// `$SHELL` when set; the passwd entry otherwise, which never panics
    /// and on a machine with a login shell names one.
    #[test]
    fn the_login_shell_comes_from_the_environment_or_the_passwd_entry() {
        if let Some(shell) = std::env::var_os("SHELL").filter(|s| !s.is_empty()) {
            assert_eq!(login_shell().as_deref(), shell.to_str());
        }
        let from_passwd = passwd_shell();
        if cfg!(unix)
            && let Some(shell) = from_passwd
        {
            assert!(shell.starts_with('/'), "{shell}");
        }
    }

    #[test]
    fn shells_are_known_by_name_and_fish_gets_its_own_syntax() {
        let home = Path::new("/h");
        assert_eq!(
            shell(&roots(Some("/opt/homebrew/bin/fish"), home)).unwrap(),
            Shell {
                name: "fish",
                rc: home.join(".config/fish/config.fish")
            }
        );
        assert_eq!(
            shell(&roots(Some("bash"), home)).unwrap().rc,
            home.join(".bashrc")
        );
        assert!(shell(&roots(Some("/bin/tcsh"), home)).is_none());
        assert!(shell(&roots(None, home)).is_none());
        assert_eq!(wiring(&roots(Some("/bin/tcsh"), home)), Wiring::Unsupported);
        assert!(block("fish").contains("function claude\n"));
        assert!(block("fish").contains("function codex\n"));
        assert!(block("fish").contains("function agy\n"));
        assert!(block("fish").contains("if type -q agentdocker\n"));
        assert!(block("fish").contains("$argv\n"));
    }
    #[test]
    fn the_block_comes_out_as_it_went_in() {
        let rc = "export PATH=$HOME/bin:$PATH\n";
        let with = with_block(Some(rc), "zsh");
        assert_eq!(without_block(&with).as_deref(), Some(rc));
        let middle = format!("{with}alias ll='ls -l'\n");
        assert_eq!(
            without_block(&middle).as_deref(),
            Some(format!("{rc}\nalias ll='ls -l'\n").as_str())
        );
        assert_eq!(without_block(rc), None);
        assert_eq!(
            without_block(&with_block(None, "fish")).as_deref(),
            Some("")
        );
    }
}
