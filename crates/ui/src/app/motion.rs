//! One system preference per window. Only a change reaches the UI.
use super::Message;
use iced::futures::{SinkExt, Stream};
use std::time::Duration;

pub(super) fn changes() -> impl Stream<Item = Message> {
    iced::stream::channel(
        1,
        |mut output: iced::futures::channel::mpsc::Sender<Message>| async move {
            let mut last = None;
            loop {
                if let Ok(allowed) = tokio::task::spawn_blocking(read).await
                    && last != Some(allowed)
                {
                    if output.send(Message::MotionAllowed(allowed)).await.is_err() {
                        break;
                    }
                    last = Some(allowed);
                }
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        },
    )
}

#[cfg(target_os = "macos")]
fn read() -> bool {
    objc2::rc::autoreleasepool(|_| {
        !objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
    })
}

#[cfg(target_os = "linux")]
fn read() -> bool {
    use std::{env, fs, path::PathBuf};
    let kde = env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .any(|name| name.eq_ignore_ascii_case("KDE"));
    if kde {
        let config = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")));
        let globals = config.and_then(|dir| fs::read_to_string(dir.join("kdeglobals")).ok());
        return kde_motion(globals.as_deref().unwrap_or_default());
    }

    // Query the desktop schema directly. No desktop or schema means the
    // desktop has given us no preference.
    let enabled = std::process::Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "enable-animations"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok());
    gnome_motion(enabled.as_deref())
}

#[cfg(any(test, target_os = "linux"))]
fn gnome_motion(enabled: Option<&str>) -> bool {
    enabled.map(str::trim) != Some("false")
}

#[cfg(any(test, target_os = "linux"))]
fn kde_motion(globals: &str) -> bool {
    let mut kde = false;
    for line in globals.lines().map(str::trim) {
        if line.starts_with('[') {
            kde = line == "[KDE]";
        } else if kde
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "AnimationDurationFactor"
            && let Ok(factor) = value.trim().parse::<f32>()
        {
            return factor > 0.0;
        }
    }
    true
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn read() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn honor_desktop_settings_and_allow_motion_when_absent() {
        assert!(!gnome_motion(Some("false\n")));
        assert!(gnome_motion(Some("true")));
        assert!(gnome_motion(None));
        assert!(!kde_motion("[KDE]\nAnimationDurationFactor = 0.0\n"));
        assert!(kde_motion("[KDE]\nAnimationDurationFactor=0.5"));
        assert!(kde_motion("[KDE]\n[Other]\nAnimationDurationFactor=0"));
        assert!(kde_motion(""));
    }
}

mod rows;
pub(super) use rows::{Ink, Player, Rows, Target, step};
