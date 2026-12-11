//! Directories the daemon and its clients must agree on and be able to
//! trust: a socket directory under a shared temp root is safe to bind in
//! only if it is ours alone.

use std::io;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use agentdocker_core::paths;

#[cfg(windows)]
#[path = "dirs/windows.rs"]
pub(crate) mod windows;
#[cfg(windows)]
pub use windows::{
    check_private_dir, check_socket_parent, create_private_delete_on_close_file,
    create_private_file, ensure_private_dir, initialize_sqlite_protection, open_private,
    open_private_snapshot, private_file, read_private_file, secure_state_dir, sqlite_create_file,
};
#[cfg(windows)]
pub(crate) use windows::{current_sid, process_sid};

/// Protect app-owned state, including existing 0755 installations. Validate
/// the final component without following symlinks, then chmod the opened
/// directory rather than a second path lookup. Never recurse into its contents.
#[cfg(unix)]
pub fn secure_state_dir(dir: &Path) -> io::Result<()> {
    ensure_private_dir(dir)?;
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    validate_owner(&handle.metadata()?, dir)?;
    handle.set_permissions(std::fs::Permissions::from_mode(0o700))
}

/// Open an app-owned private regular file without truncation. Existing 0644
/// data is narrowed to 0600; symlinks, hard links and foreign/writable files
/// are refused before changing their contents or permissions.
#[cfg(unix)]
pub fn private_file(path: &Path, create: bool, append: bool) -> io::Result<std::fs::File> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => validate_file(&meta, path)?,
        Err(error) if create && error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .append(append)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    validate_file(&file.metadata()?, path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// Create a new private state file exclusively. Existing paths are refused;
/// on Windows the file belongs to the user even in an elevated process.
#[cfg(unix)]
pub fn create_private_file(path: &Path) -> io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    validate_file(&file.metadata()?, path)?;
    Ok(file)
}

/// Open an existing private file for reading only: a regular file with
/// one link, owned by this user, not writable by others, opened without
/// following a symlink, and checked again on the handle so what was
/// checked is what is read. Nothing is created or changed.
#[cfg(unix)]
pub fn open_private(path: &Path) -> io::Result<std::fs::File> {
    let meta = std::fs::symlink_metadata(path)?;
    validate_file(&meta, path)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    validate_file(&file.metadata()?, path)?;
    Ok(file)
}

/// Read a private atomic record through its opened handle. Replacement can
/// unlink that handle before validation; zero links still names an owned,
/// immutable snapshot. Multiple links, foreign owners, writable permissions
/// and final symlinks remain forbidden. This never opens a file for writing.
#[cfg(unix)]
pub fn open_private_snapshot(path: &Path) -> io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() > 1 {
        return Err(io::Error::other(
            "private snapshot must be a regular file without hard links",
        ));
    }
    validate_owner(&metadata, path)?;
    Ok(file)
}

#[cfg(unix)]
fn validate_owner(meta: &std::fs::Metadata, path: &Path) -> io::Result<()> {
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    if meta.uid() != me || meta.mode() & 0o022 != 0 {
        return Err(io::Error::other(format!(
            "{} must be owned by this user and not writable by others",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn validate_file(meta: &std::fs::Metadata, path: &Path) -> io::Result<()> {
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::Error::other(format!(
            "{} must be a regular file with one link",
            path.display()
        )));
    }
    validate_owner(meta, path)
}

/// Validate existing state without creating files or changing permissions.
/// Keeping the opened handle also avoids accepting a symlink at the final
/// path component. Maintenance inspection must never use `private_file`,
/// whose legacy-permission upgrade is intentionally a write.
#[cfg(unix)]
pub fn read_private_file(path: &Path) -> io::Result<std::fs::File> {
    validate_file(&std::fs::symlink_metadata(path)?, path)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    validate_file(&file.metadata()?, path)?;
    Ok(file)
}

#[cfg(unix)]
pub fn check_private_dir(path: &Path) -> io::Result<()> {
    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    validate_owner(&directory.metadata()?, path)
}

/// Create `dir` for this user alone (mode `0700`) when it is missing, and
/// refuse it when it is not a directory we own that nobody else can write
/// to. A pre-planted directory or symlink under `/tmp` fails here instead
/// of receiving our sockets.
#[cfg(unix)]
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if !meta.is_dir() => {
            return Err(io::Error::other(format!(
                "{} exists and is not a directory",
                dir.display()
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        Err(err) => return Err(err),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    if meta.uid() != me {
        return Err(io::Error::other(format!(
            "{} is owned by uid {}, not by this user ({me})",
            dir.display(),
            meta.uid()
        )));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(io::Error::other(format!(
            "{} is writable by others (mode {:o}); make it 0700",
            dir.display(),
            meta.mode() & 0o777
        )));
    }
    Ok(())
}

/// Validate managed fallback directories before trusting an existing socket.
/// Missing directories are left for autostart to create; explicit sockets outside
/// the managed /tmp namespace retain their existing caller-selected semantics.
#[cfg(unix)]
pub fn check_socket_parent(socket: &Path) -> io::Result<()> {
    let Some(parent) = socket.parent() else {
        return Ok(());
    };
    let managed_name = parent
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| {
            n.strip_prefix("agentdocker-")
                .is_some_and(|hash| hash.len() == 12 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        });
    let tmp = Path::new("/tmp");
    let canonical_tmp = tmp.canonicalize().unwrap_or_else(|_| tmp.into());
    if managed_name
        && (parent.parent() == Some(tmp) || parent.parent() == Some(canonical_tmp.as_path()))
    {
        match std::fs::symlink_metadata(parent) {
            Ok(_) => ensure_private_dir(parent)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// `$AGENTDOCKER_HOME`, else `%LOCALAPPDATA%\agentdocker` on Windows, else
/// `~/.agentdocker`. The one place the environment decides where state
/// lives; core derives every other path from the result.
pub fn default_home() -> PathBuf {
    if let Some(home) = std::env::var_os("AGENTDOCKER_HOME") {
        return PathBuf::from(home);
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|path| !path.is_empty()) {
        return PathBuf::from(local).join(paths::WINDOWS_HOME_DIR_NAME);
    }
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(paths::HOME_DIR_NAME)
}

/// The daemon's home as every process should spell it: the configured
/// path, canonical when it exists, so a symlinked `AGENTDOCKER_HOME` names
/// the same socket directory from the daemon, every client, and an
/// installed service alike.
pub fn home() -> PathBuf {
    canonical_home(default_home())
}

/// `$AGENTDOCKER_SOCKET`, else the home's own control socket.
pub fn socket_path(home: &Path) -> PathBuf {
    match std::env::var_os("AGENTDOCKER_SOCKET") {
        Some(socket) => PathBuf::from(socket),
        None => paths::socket_path(home),
    }
}

pub fn canonical_home(home: PathBuf) -> PathBuf {
    crate::project::canonical(&home)
}

/// Marker written inside an AgentDocker state home so purge knows a custom
/// `AGENTDOCKER_HOME` belongs to AgentDocker even if `state.db` is absent.
pub const HOME_MARKER: &str = paths::HOME_MARKER_FILE;

/// Best-effort marker recording that `home` is an AgentDocker state home.
pub fn mark_state_home(home: &Path) {
    let marker = home.join(HOME_MARKER);
    if marker.symlink_metadata().is_ok() {
        return;
    }
    if let Ok(mut file) = private_file(&marker, true, false) {
        let _ = std::io::Write::write_all(&mut file, b"agentdocker-home-v1\n");
    }
}

/// Whether `home` carries AgentDocker's home marker file as a private regular
/// file owned by this user.
pub fn has_state_home_marker(home: &Path) -> bool {
    let marker = home.join(HOME_MARKER);
    let Ok(mut file) = open_private(&marker) else {
        return false;
    };
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::Read::take(&mut file, 64), &mut text).is_ok()
        && text.trim() == "agentdocker-home-v1"
}

/// Where the desktop app writes temporary copies of project files opened in
/// external viewers (`$TMPDIR/agentdocker-files`).
pub fn app_temp_files_dir() -> PathBuf {
    std::env::temp_dir().join("agentdocker-files")
}

/// Result of inspecting or cleaning `$TMPDIR/agentdocker-files`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppTempCleanup {
    pub removed: Vec<PathBuf>,
    pub kept: Vec<(PathBuf, &'static str)>,
}

/// List owned temporary file folders under `dir` that are eligible for removal
/// (all when `max_age` is `None`, or entries older than `max_age`). Never
/// follows symlinks and skips any directory not privately owned by this user.
pub fn list_app_temp_files(dir: &Path, max_age: Option<std::time::Duration>) -> AppTempCleanup {
    let mut out = AppTempCleanup::default();
    match std::fs::symlink_metadata(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return out,
        Err(_) => {
            out.kept
                .push((dir.to_path_buf(), "cannot be read; preserved"));
            return out;
        }
        Ok(meta) if !meta.is_dir() => {
            out.kept
                .push((dir.to_path_buf(), "not a directory; preserved"));
            return out;
        }
        Ok(_) => {}
    }
    #[cfg(unix)]
    if check_private_dir(dir).is_err() {
        out.kept.push((
            dir.to_path_buf(),
            "not privately owned by this user; preserved",
        ));
        return out;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        out.kept
            .push((dir.to_path_buf(), "cannot be read; preserved"));
        return out;
    };
    let now = std::time::SystemTime::now();
    let mut items: Vec<PathBuf> = entries
        .take(1001)
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    if items.len() > 1000 {
        out.kept.push((
            dir.to_path_buf(),
            "more than 1000 entries; not swept automatically",
        ));
        return out;
    }
    items.sort();
    for path in items {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            out.kept.push((path, "cannot be read; preserved"));
            continue;
        };
        if meta.file_type().is_symlink() {
            out.kept
                .push((path, "symlink inside temp directory; preserved"));
            continue;
        }
        #[cfg(unix)]
        if validate_owner(&meta, &path).is_err() {
            out.kept
                .push((path, "not privately owned by this user; preserved"));
            continue;
        }
        if let Some(limit) = max_age {
            // Judge a temp copy folder by the newest mtime inside it so a copy
            // edited in place is not swept while the parent folder keeps its
            // creation timestamp. Fail closed (preserve) if mtime cannot be read.
            let Some(newest) = newest_mtime(&path, &meta) else {
                out.kept
                    .push((path, "cannot read modification time; preserved"));
                continue;
            };
            if now.duration_since(newest).unwrap_or_default() < limit {
                continue;
            }
        }
        out.removed.push(path);
    }
    out
}

/// Return the newest modification time of `path` and (when `path` is a
/// directory) its direct non-symlink children, bounded to 1000 entries.
/// Returns `None` if `path` or any child cannot be inspected.
fn newest_mtime(path: &Path, meta: &std::fs::Metadata) -> Option<std::time::SystemTime> {
    let mut newest = meta.modified().ok()?;
    if meta.is_dir() {
        let entries = std::fs::read_dir(path).ok()?;
        let mut count = 0usize;
        for entry in entries {
            count += 1;
            if count > 1000 {
                return None;
            }
            let child = entry.ok()?.path();
            let child_meta = std::fs::symlink_metadata(&child).ok()?;
            if child_meta.file_type().is_symlink() {
                continue;
            }
            if let Ok(m) = child_meta.modified()
                && m > newest
            {
                newest = m;
            }
        }
    }
    Some(newest)
}

/// Remove owned temporary copies under `dir` older than `max_age` (or all when
/// `None`), removing `dir` itself if left empty. Never follows symlinks.
pub fn clean_app_temp_files(dir: &Path, max_age: Option<std::time::Duration>) -> AppTempCleanup {
    let plan = list_app_temp_files(dir, max_age);
    let mut done = AppTempCleanup {
        removed: Vec::new(),
        kept: plan.kept,
    };
    for path in plan.removed {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            done.kept
                .push((path, "changed to symlink before removal; preserved"));
            continue;
        }
        let result = if meta.is_dir() {
            remove_owned_temp_subdir(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match result {
            Ok(()) => done.removed.push(path),
            Err(_) => done.kept.push((path, "could not be removed; preserved")),
        }
    }
    if dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        let _ = std::fs::remove_dir(dir);
    }
    done
}

/// Remove one `<file-id>` folder under `agentdocker-files`: only regular files
/// owned by this user, never following symlinks, then `remove_dir`.
fn remove_owned_temp_subdir(subdir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    check_private_dir(subdir)?;
    for entry in std::fs::read_dir(subdir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(io::Error::other("unexpected entry in temp copy folder"));
        }
        #[cfg(unix)]
        validate_owner(&meta, &path)?;
        std::fs::remove_file(&path)?;
    }
    std::fs::remove_dir(subdir)
}

/// The directory a home's sockets live in, existing and safe: the home
/// itself is simply created, a fallback under the runtime directory must
/// be private. Both binaries call this before binding or locking there.
pub fn socket_dir_ready(home: &Path) -> io::Result<PathBuf> {
    let dir = paths::socket_dir(home);
    if cfg!(windows) {
        secure_state_dir(&dir)?;
    } else if dir == home {
        std::fs::create_dir_all(&dir)?;
    } else {
        ensure_private_dir(&dir)?;
    }
    Ok(dir)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn private_state_creation_and_legacy_permissions_preserve_contents() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        secure_state_dir(&state).unwrap();
        let data = state.join("state.db");
        private_file(&data, true, false)
            .unwrap()
            .write_all(b"retained")
            .unwrap();
        assert_eq!(std::fs::metadata(&state).unwrap().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&data).unwrap().mode() & 0o777, 0o600);
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o644)).unwrap();
        secure_state_dir(&state).unwrap();
        private_file(&data, false, true)
            .unwrap()
            .write_all(b"-appended")
            .unwrap();
        assert_eq!(std::fs::read(&data).unwrap(), b"retained-appended");
        assert_eq!(std::fs::metadata(&state).unwrap().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&data).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn private_state_refuses_links_without_changing_their_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("unrelated");
        std::fs::write(&target, b"untouched").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let symlink = tmp.path().join("symlink");
        std::os::unix::fs::symlink(&target, &symlink).unwrap();
        assert!(private_file(&symlink, true, false).is_err());
        assert!(read_private_file(&symlink).is_err());
        let hardlink = tmp.path().join("hardlink");
        std::fs::hard_link(&target, &hardlink).unwrap();
        assert!(private_file(&hardlink, true, false).is_err());
        assert!(read_private_file(&hardlink).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o777, 0o644);
        let dir_link = tmp.path().join("directory-link");
        std::os::unix::fs::symlink(tmp.path(), &dir_link).unwrap();
        assert!(secure_state_dir(&dir_link).is_err());
        assert!(check_private_dir(&dir_link).is_err());
    }

    #[test]
    fn private_dir_is_created_0700_and_others_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let fresh = tmp.path().join("sockets");
        ensure_private_dir(&fresh).unwrap();
        let mode = std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        ensure_private_dir(&fresh).unwrap();

        let open = tmp.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = ensure_private_dir(&open).unwrap_err().to_string();
        assert!(err.contains("writable by others"), "{err}");

        let file = tmp.path().join("file");
        std::fs::write(&file, "x").unwrap();
        let err = ensure_private_dir(&file).unwrap_err().to_string();
        assert!(err.contains("not a directory"), "{err}");
    }

    #[test]
    fn a_symlinked_home_resolves_to_one_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(canonical_home(link), real.canonicalize().unwrap());
        let missing = tmp.path().join("not-yet");
        assert_eq!(
            canonical_home(missing.clone()),
            tmp.path().canonicalize().unwrap().join("not-yet"),
            "a new home uses its canonical parent"
        );
    }

    #[test]
    fn a_new_home_under_a_symlink_keeps_its_socket_after_creation() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let home = alias.join("h".repeat(120));
        let before = canonical_home(home.clone());
        std::fs::create_dir(&home).unwrap();
        assert_eq!(before, canonical_home(home));
        assert_eq!(
            paths::socket_dir(&before),
            paths::socket_dir(&real.join("h".repeat(120)).canonicalize().unwrap())
        );
    }

    #[test]
    fn socket_dir_ready_uses_the_home_when_it_fits_and_a_private_fallback_otherwise() {
        let tmp = tempfile::tempdir().unwrap();
        let short = tmp.path().join("h");
        assert_eq!(socket_dir_ready(&short).unwrap(), short);
        assert!(short.is_dir());

        let long = tmp.path().join("x".repeat(paths::SOCKET_PATH_MAX));
        std::fs::create_dir_all(&long).unwrap();
        let dir = socket_dir_ready(&long).unwrap();
        assert_ne!(dir, long);
        assert!(paths::fits_socket(&dir.join("container.sock")));
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn state_home_marker_recognizes_owned_file_and_refuses_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        secure_state_dir(&home).unwrap();
        assert!(!has_state_home_marker(&home));
        mark_state_home(&home);
        assert!(has_state_home_marker(&home));

        let fake_home = tmp.path().join("fake");
        secure_state_dir(&fake_home).unwrap();
        std::os::unix::fs::symlink(home.join(HOME_MARKER), fake_home.join(HOME_MARKER)).unwrap();
        assert!(!has_state_home_marker(&fake_home));
    }

    #[test]
    fn app_temp_files_cleanup_honors_age_and_refuses_symlinks_and_non_private_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("agentdocker-files");
        ensure_private_dir(&root).unwrap();

        // Subdirectory with old mtime (48h ago) AND old file inside -> swept.
        let old_dir = root.join("old-copy");
        ensure_private_dir(&old_dir).unwrap();
        let old_file = old_dir.join("notes.md");
        std::fs::write(&old_file, b"old").unwrap();

        // Subdirectory with old folder mtime (48h ago) BUT a recently edited
        // file inside -> must be KEPT by the 24h startup sweep!
        let edited_in_place = root.join("edited-in-place");
        ensure_private_dir(&edited_in_place).unwrap();
        std::fs::write(edited_in_place.join("notes.md"), b"edited just now").unwrap();

        let fresh_dir = root.join("fresh-copy");
        ensure_private_dir(&fresh_dir).unwrap();
        std::fs::write(fresh_dir.join("notes.md"), b"fresh").unwrap();

        // Backdate old_file, old_dir, and edited_in_place (parent folder only) via libc::utimes.
        let two_days_ago = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as libc::time_t
            - 48 * 3600;
        let times = [
            libc::timeval {
                tv_sec: two_days_ago,
                tv_usec: 0,
            },
            libc::timeval {
                tv_sec: two_days_ago,
                tv_usec: 0,
            },
        ];
        for target in [&old_file, &old_dir, &edited_in_place] {
            let c_path = std::ffi::CString::new(target.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: c_path is a NUL-terminated path and times is a valid 2-element array.
            assert_eq!(unsafe { libc::utimes(c_path.as_ptr(), times.as_ptr()) }, 0);
        }

        // Symlink inside root pointing to an outside file must be preserved, target untouched.
        let outside = tmp.path().join("precious.txt");
        std::fs::write(&outside, b"keep").unwrap();
        let link = root.join("link-to-outside");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        // Startup sweep (max_age = 24h): removes old_dir, keeps edited_in_place, fresh_dir, and symlink.
        let startup = clean_app_temp_files(&root, Some(std::time::Duration::from_secs(24 * 3600)));
        assert_eq!(startup.removed, vec![old_dir.clone()]);
        assert!(!old_dir.exists());
        assert!(
            edited_in_place.exists(),
            "in-place edited file must keep folder alive"
        );
        assert!(fresh_dir.exists());
        assert!(link.symlink_metadata().is_ok());
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
        assert!(startup.kept.iter().any(|(p, _)| p == &link));

        // Purge sweep (max_age = None): removes both remaining owned copies, still preserves symlink.
        let purge = clean_app_temp_files(&root, None);
        assert_eq!(
            purge.removed,
            vec![edited_in_place.clone(), fresh_dir.clone()]
        );
        assert!(!edited_in_place.exists());
        assert!(!fresh_dir.exists());
        assert!(link.symlink_metadata().is_ok());
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");

        // Remove the symlink and verify an empty dir gets removed on clean.
        std::fs::remove_file(&link).unwrap();
        clean_app_temp_files(&root, None);
        assert!(!root.exists());

        // Non-private (world-writable) directory is refused wholesale.
        let unsafe_dir = tmp.path().join("world-writable");
        std::fs::create_dir(&unsafe_dir).unwrap();
        std::fs::set_permissions(&unsafe_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let child = unsafe_dir.join("sub");
        std::fs::create_dir(&child).unwrap();
        let refused = clean_app_temp_files(&unsafe_dir, None);
        assert!(refused.removed.is_empty());
        assert!(refused.kept.iter().any(|(p, _)| p == &unsafe_dir));
        assert!(child.exists());
    }
}

#[cfg(test)]
mod private_creation_tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn private_creation_is_exclusive_and_readable_as_user_owned_state() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        secure_state_dir(&state).unwrap();
        let path = state.join("receipt");
        create_private_file(&path)
            .unwrap()
            .write_all(b"original")
            .unwrap();
        assert_eq!(
            create_private_file(&path).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let mut contents = String::new();
        read_private_file(&path)
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "original");
    }
}
