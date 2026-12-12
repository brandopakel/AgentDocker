//! Coordinate our configuration writers across daemon homes and saved plans.
//! Provider CLIs and editors do not participate; ownership checks still apply.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use agentdocker_host::{dirs, lock, project};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};

/// Another AgentDocker setup operation already holds a target configuration
/// lock. Distinct from an apply failure so callers leave the saved receipt
/// untouched.
#[derive(Debug)]
pub(crate) struct Contended(String);

impl std::fmt::Display for Contended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Contended {}

/// Whether `error` carries [`Contended`] anywhere in its cause chain.
pub(crate) fn is_contended(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<Contended>())
}

pub(crate) struct Guard {
    targets: BTreeSet<PathBuf>,
    _locks: Vec<lock::Lock>,
}

impl Guard {
    pub(crate) fn acquire(paths: impl IntoIterator<Item = PathBuf>) -> Result<Self> {
        let targets = paths
            .into_iter()
            .map(|path| project::try_canonical(&path))
            .collect::<std::io::Result<BTreeSet<_>>>()?;
        let mut locks = Vec::new();
        if !targets.is_empty() {
            // A fixed per-user namespace deliberately ignores AGENTDOCKER_HOME,
            // TMPDIR and provider profile overrides. Never unlink lock files:
            // replacing the inode would let concurrent writers both acquire it.
            // SAFETY: geteuid has no preconditions.
            let directory = lock_directory();
            dirs::ensure_private_dir(&directory)?;
            for target in &targets {
                let key = format!(
                    "{:x}",
                    Sha256::digest(target.as_os_str().as_encoded_bytes())
                );
                let path = directory.join(format!("{key}.lock"));
                dirs::private_file(&path, true, false)?;
                locks.push(match lock::try_exclusive_existing(&path)? {
                    Some(lock) => lock,
                    None => {
                        return Err(Contended(format!(
                            "another AgentDocker setup operation is editing {}; try again after it finishes",
                            target.display()
                        ))
                        .into());
                    }
                });
            }
        }
        Ok(Self {
            targets,
            _locks: locks,
        })
    }

    pub(crate) fn covers(&self, path: &Path) -> Result<()> {
        ensure!(
            self.targets.contains(&project::try_canonical(path)?),
            "configuration target changed after locking; create a fresh setup preview"
        );
        Ok(())
    }
}

/// Where configuration locks live: a per-user namespace under /tmp on
/// Unix (named by the effective uid), and the user's own temporary
/// directory on Windows, which is per-user already.
pub(crate) fn lock_directory() -> PathBuf {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        PathBuf::from(format!("/tmp/agentdocker-config-locks-{}", unsafe {
            libc::geteuid()
        }))
    }
    #[cfg(windows)]
    {
        std::env::temp_dir().join("agentdocker-config-locks")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_contend_missing_targets_are_stable_and_other_profiles_are_independent() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        std::fs::create_dir(&profile).unwrap();
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&profile, &alias).unwrap();
        let target = profile.join("config.json");
        let guard = Guard::acquire([target.clone()]).unwrap();
        let err = Guard::acquire([alias.join("config.json")])
            .err()
            .expect("alias must contend");
        assert!(is_contended(&err), "{err:#}");
        assert!(Guard::acquire([profile.join("other.json")]).is_ok());
        std::fs::write(&target, "{}").unwrap();
        guard.covers(&alias.join("config.json")).unwrap();
        assert!(Guard::acquire([target]).is_err());
        assert!(guard.covers(&profile.join("other.json")).is_err());
    }

    #[test]
    fn failed_multi_target_acquisition_releases_earlier_locks() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("a.json");
        let last = tmp.path().join("z.json");
        let _held = Guard::acquire([last.clone()]).unwrap();
        assert!(Guard::acquire([first.clone(), last]).is_err());
        assert!(Guard::acquire([first]).is_ok());
    }
}
