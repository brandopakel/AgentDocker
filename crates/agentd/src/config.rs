//! The daemon's own configuration file, `agentd.toml` in its home, read in
//! one place for everything the daemon takes from it: retention windows,
//! webhook sinks and the experimental switches.
use agentdocker_core::config::{DaemonConfig, ExperimentalConfig, FILE_NAME};
use agentdocker_host::policy_file::{self, ReadPolicy};
use std::path::Path;
use tracing::warn;

/// The file as it stands: the defaults when there is none, its word when
/// it reads, and otherwise the reason, for the caller to say once. A TOML
/// error names the bytes, never the text: the file may hold what a sink
/// is called and where its secret lives.
pub(crate) fn read(home: &Path) -> Result<DaemonConfig, String> {
    let path = home.join(FILE_NAME);
    match policy_file::read_changed(&path, None) {
        Ok(ReadPolicy::Absent | ReadPolicy::Unchanged) => Ok(DaemonConfig::default()),
        Ok(ReadPolicy::Text { text, .. }) => toml::from_str::<DaemonConfig>(&text)
            .map_err(|error| format!("{}: {}", path.display(), redacted(&error))),
        Err(error) => Err(format!("cannot read {}: {}", path.display(), error.kind())),
    }
}

/// The experimental switches as this daemon applies them: the file's,
/// with this process's environment on top. A file that does not read
/// leaves the defaults; the retention tick says why, once.
pub(crate) fn experimental(home: &Path) -> ExperimentalConfig {
    read(home)
        .map(|config| config.experimental)
        .unwrap_or_default()
        .with_env(|name| std::env::var(name).ok())
}

/// How many concurrent holders `task:local-cargo-campaign` allows on this
/// machine (`[build] slots` in `agentd.toml`, default `1`). An out-of-range
/// value falls back to `1` for this key only; an unparseable file falls back
/// to `1` without widening past the default.
pub(crate) fn build_slots(home: &Path) -> usize {
    match read(home) {
        Ok(config) => match config.build.checked_slots() {
            Ok(slots) => slots,
            Err(reason) => {
                warn!(%reason, "invalid [build] slots in agentd.toml; falling back to 1");
                1
            }
        },
        Err(error) => {
            warn!(%error, "agentd.toml could not be read; using 1 build slot");
            1
        }
    }
}

fn redacted(error: &toml::de::Error) -> String {
    match error.span() {
        Some(span) => format!(
            "{FILE_NAME} is not valid TOML at bytes {}..{}",
            span.start, span.end
        ),
        None => format!("{FILE_NAME} is not valid TOML"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_is_read_once_for_everything_and_its_text_stays_out_of_the_notice() {
        let home = tempfile::tempdir().unwrap();
        let absent = read(home.path()).unwrap();
        assert_eq!(absent, DaemonConfig::default());
        assert!(experimental(home.path()).native_codex);
        std::fs::write(
            home.path().join(FILE_NAME),
            "[agents]\nretention = \"7d\"\n[experimental]\nreload = true\nsecret_input = true\n",
        )
        .unwrap();
        let config = read(home.path()).unwrap();
        assert_eq!(config.agents.retention, "7d");
        assert!(config.experimental.reload && config.experimental.secret_input);
        assert!(experimental(home.path()).reload);
        std::fs::write(
            home.path().join(FILE_NAME),
            "[[webhooks]]\nname = \"team\"\nsecret_file = \"/private/hook.secret\"\nurl = https://hooks.example/x\n",
        )
        .unwrap();
        let notice = read(home.path()).unwrap_err();
        assert!(notice.contains("is not valid TOML at bytes"), "{notice}");
        assert!(
            !notice.contains("hook.secret") && !notice.contains("hooks.example"),
            "{notice}"
        );
        assert_eq!(
            experimental(home.path()).reload,
            std::env::var(ExperimentalConfig::RELOAD_ENV).as_deref() == Ok("1"),
            "an unreadable file leaves the defaults, with the environment's word on top"
        );
    }

    #[test]
    fn build_slots_reads_agentd_toml_and_falls_back_safely_on_out_of_range_or_bad_toml() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(build_slots(home.path()), 1);

        std::fs::write(
            home.path().join(FILE_NAME),
            "[agents]\nretention = \"7d\"\n[build]\nslots = 2\n",
        )
        .unwrap();
        assert_eq!(build_slots(home.path()), 2);

        // Out-of-range slots falls back to 1 for [build] alone; other sections still parse.
        for bad in [0, 99] {
            std::fs::write(
                home.path().join(FILE_NAME),
                format!("[agents]\nretention = \"7d\"\n[build]\nslots = {bad}\n"),
            )
            .unwrap();
            let parsed = read(home.path()).unwrap();
            assert_eq!(parsed.agents.retention, "7d");
            assert_eq!(build_slots(home.path()), 1);
        }

        // Unparseable TOML falls back to 1.
        std::fs::write(home.path().join(FILE_NAME), "[build\nslots = 2\n").unwrap();
        assert_eq!(build_slots(home.path()), 1);
    }
}
