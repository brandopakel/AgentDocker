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
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn push_action(action: DockAction) {
    let mut queue = actions().lock().unwrap_or_else(|e| e.into_inner());
    if queue.len() < 64 {
        queue.push_back(action);
        crate::wake::Wake::default().request_repaint();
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
