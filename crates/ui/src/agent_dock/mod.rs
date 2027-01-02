//! AgentDocker's always-visible dock: shows every non-ended session's state
//! and what waits on the person, and answers requests in place.
//!
//! All state, ordering, badges, words, spoken names and pointer layout live in
//! [`model`]. Platform renderers draw strictly from [`model::DockViewModel`].

pub mod model;

#[cfg(target_os = "macos")]
mod macos;

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use model::{DisplayChoice, DockAction, DockViewModel};

/// Whether this platform draws AgentDocker's dock today.
pub const fn offered() -> bool {
    cfg!(target_os = "macos")
}

fn actions() -> &'static Mutex<VecDeque<DockAction>> {
    static ACTIONS: OnceLock<Mutex<VecDeque<DockAction>>> = OnceLock::new();
    ACTIONS.get_or_init(Default::default)
}

/// Queue an interaction from the native dock surface and wake Iced on the main thread.
///
/// Transient hover and focus updates coalesce in place so rapid pointer traffic
/// never crowds out an explicit user action (`AnswerChoice`, `ConfirmPauseAll`,
/// `CopyCommand`, `OpenSession`, …).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn push_action(action: DockAction) {
    let mut queue = actions().lock().unwrap_or_else(|e| e.into_inner());
    enqueue_action(&mut queue, action);
    crate::wake::Wake::default().request_repaint();
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn enqueue_action(queue: &mut VecDeque<DockAction>, action: DockAction) {
    match action {
        DockAction::HoverChanged(hovered) => {
            if let Some(slot) = queue
                .iter_mut()
                .rev()
                .find(|existing| matches!(existing, DockAction::HoverChanged(_)))
            {
                *slot = DockAction::HoverChanged(hovered);
                return;
            }
            queue.push_back(DockAction::HoverChanged(hovered));
        }
        DockAction::KeyboardFocusChanged(focused) => {
            if let Some(slot) = queue
                .iter_mut()
                .rev()
                .find(|existing| matches!(existing, DockAction::KeyboardFocusChanged(_)))
            {
                *slot = DockAction::KeyboardFocusChanged(focused);
                return;
            }
            queue.push_back(DockAction::KeyboardFocusChanged(focused));
        }
        DockAction::MainWindowFrontmostChanged(frontmost) => {
            if let Some(slot) = queue
                .iter_mut()
                .rev()
                .find(|existing| matches!(existing, DockAction::MainWindowFrontmostChanged(_)))
            {
                *slot = DockAction::MainWindowFrontmostChanged(frontmost);
                return;
            }
            queue.push_back(DockAction::MainWindowFrontmostChanged(frontmost));
        }
        explicit => {
            queue.push_back(explicit);
        }
    }
}

/// Drain pending interactions emitted by the dock surface since the last tick.
pub(crate) fn take_actions() -> Vec<DockAction> {
    actions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect()
}

/// Synchronise the native dock surface with `shown` (`None` tears it down).
/// Runs on the main thread only.
#[cfg(target_os = "macos")]
pub(crate) fn sync(shown: Option<&DockViewModel>) {
    macos::sync(shown);
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn sync(_shown: Option<&DockViewModel>) {}

/// Move keyboard focus to AgentDocker's dock (invoked by `Window → Focus dock`
/// or Command Palette `Focus dock`).
#[cfg(target_os = "macos")]
pub(crate) fn focus() {
    macos::focus();
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn focus() {}

/// Available displays for the `Which screen` setting.
#[cfg(target_os = "macos")]
pub(crate) fn displays() -> Vec<DisplayChoice> {
    macos::displays()
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn displays() -> Vec<DisplayChoice> {
    Vec::new()
}

/// Install the `Window → Focus dock` menu item on macOS when the app menu exists.
#[cfg(target_os = "macos")]
pub(crate) fn install_menu_item() {
    macos::install_menu_item();
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn install_menu_item() {}

/// Install lightweight AppKit app/window lifecycle observers on macOS (after
/// launch finishes) so AgentDocker's dock hides immediately when AgentDocker's
/// own window becomes key of the frontmost app and returns on close, hide,
/// minimise, or deactivation with zero polling.
#[cfg(target_os = "macos")]
pub(crate) fn install_app_observers() {
    macos::install_app_observers();
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn install_app_observers() {}

/// Whether the desktop application is currently active (frontmost) on macOS.
/// Returns `true` off the main thread or on other platforms so unit tests and
/// non-macOS builds keep default focus assumptions.
#[cfg(target_os = "macos")]
pub(crate) fn app_is_active() -> bool {
    macos::app_is_active()
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn app_is_active() -> bool {
    true
}

/// Run a live macOS `NSAccessibility` pass on the built panel and write the
/// full Objective-C transcript to `output` (fixture-only).
#[cfg(target_os = "macos")]
pub(crate) fn run_accessibility_audit(output: &std::path::Path) -> anyhow::Result<()> {
    macos::run_accessibility_audit(output)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn run_accessibility_audit(_output: &std::path::Path) -> anyhow::Result<()> {
    anyhow::bail!("--audit-dock-a11y is only available on macOS")
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentdocker_core::MessageId;

    #[test]
    fn hover_and_focus_coalesce_and_never_crowd_out_user_actions() {
        let mut q = VecDeque::new();
        for i in 0..200 {
            enqueue_action(&mut q, DockAction::HoverChanged(i % 2 == 0));
            enqueue_action(&mut q, DockAction::KeyboardFocusChanged(i % 3 == 0));
        }
        assert_eq!(
            q.len(),
            2,
            "transient hover/focus updates coalesce to one each"
        );
        assert_eq!(q[0], DockAction::HoverChanged(false));
        assert_eq!(q[1], DockAction::KeyboardFocusChanged(false));

        let answer = DockAction::AnswerChoice {
            question_id: MessageId::from("q-1".to_owned()),
            value: "Approve".into(),
        };
        let pause = DockAction::ConfirmPauseAll;
        let copy = DockAction::CopyCommand("codex resume s-1".into());
        enqueue_action(&mut q, answer.clone());
        enqueue_action(&mut q, pause.clone());
        enqueue_action(&mut q, copy.clone());
        for i in 0..100 {
            enqueue_action(&mut q, DockAction::HoverChanged(i % 2 == 1));
        }
        assert!(q.contains(&answer));
        assert!(q.contains(&pause));
        assert!(q.contains(&copy));
        assert_eq!(q.len(), 5);
    }
}
