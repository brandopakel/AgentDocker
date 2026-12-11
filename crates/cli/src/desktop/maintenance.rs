//! Reviewed cleanup of owned launchers and unused pinned releases, and of
//! what earlier commands left in the installation's own folder (`sweep`).
// The installer, updates and retained versions run on macOS and Linux;
// on Windows only the refusal in `run` is live, and the rest waits its slice.
#![cfg_attr(windows, allow(dead_code))]
use super::*;
use agentdocker_host::{installation, lock};

mod purge;
mod services;
mod sweep;

pub(super) use purge::run_purge;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Entry {
    pub(super) path: PathBuf,
    pub(super) reason: &'static str,
}

#[derive(Serialize)]
struct Plan {
    operation: &'static str,
    current: Option<String>,
    remove: Vec<PathBuf>,
    retained: Vec<Entry>,
    keep: Option<usize>,
    /// What commands left in the installation's folder, which a prune
    /// removes with the unused releases: see `sweep`. Absent when there
    /// is none, so a plan with nothing to sweep is the plan it was.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sweep: Vec<sweep::Leftover>,
    /// What is in the swept places and stays, each with why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unswept: Vec<Entry>,
    /// Owned user services removed by `--purge`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    services: Vec<purge::PurgeService>,
    /// Owned temporary files/dirs removed by `--purge`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    temp_files: Vec<PathBuf>,
    /// Known AgentDocker entries inside `$AGENTDOCKER_HOME` removed by `--purge`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    state_home: Vec<PathBuf>,
    /// Read-only `state.db` counts surfaced on `--purge --preview`.
    #[serde(skip_serializing_if = "Option::is_none")]
    state_db: Option<agentd::StateDbSummary>,
    /// Repositories with AgentDocker footprints surfaced before uninstall/purge.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    repo_leftovers: Vec<crate::repo::RepoLeftoverSummary>,
    /// Blocking live AgentDocker processes detected before purge.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    live_processes: Vec<purge::LiveProcess>,
    /// True when the bounded scan of `layout.bin` hit its entry cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    bin_scan_truncated: Option<bool>,
    /// External OS/provider items AgentDocker cannot remove itself.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    external_preserved: Vec<&'static str>,
}

impl Plan {
    fn id(&self) -> Result<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self)?)))
    }
}

/// Validating an inactive payload uses its recorded content identity, not a
/// new signing/notarization decision. Changed or unrecognized files stay put.
fn checked_version(layout: &Layout, directory: &Path) -> Result<u32> {
    checked_version_at(&layout.root, directory)
}

fn checked_version_at(root: &Path, directory: &Path) -> Result<u32> {
    let id = directory
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid release name")?;
    installation::pin_path(root, id)?;
    ensure!(
        directory.symlink_metadata()?.is_dir(),
        "release directory is not a regular directory"
    );
    let payload = directory.join(if cfg!(target_os = "macos") {
        "AgentDocker.app"
    } else {
        "agentdocker-desktop"
    });
    let entries = std::fs::read_dir(directory)?.collect::<std::io::Result<Vec<_>>>()?;
    ensure!(
        entries.len() == 1 && entries[0].path() == payload,
        "release directory has unrecognized contents; preserved"
    );
    ensure!(
        payload.symlink_metadata()?.is_dir(),
        "release payload is not a regular directory"
    );
    ensure!(
        tree_hash(&payload)? == id,
        "retained release was changed; preserved"
    );
    let metadata = payload.join(if cfg!(target_os = "macos") {
        "Contents/Resources/build.json"
    } else {
        "build.json"
    });
    let file = agentdocker_host::files::open_regular(&metadata)?;
    ensure!(
        file.metadata()?.len() <= 1024 * 1024,
        "oversized release metadata"
    );
    let value: serde_json::Value = serde_json::from_reader(file.take(1024 * 1024))?;
    ensure!(
        value["format"] == 1 && value["product"] == "agentdocker",
        "unknown release metadata; preserved"
    );
    Ok(value["installation_lock"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0))
}

fn plan<T: Into<services::References>>(
    layout: &Layout,
    keep: Option<usize>,
    applying: bool,
    inspect_services: impl FnOnce() -> Result<T>,
) -> Result<(Plan, installation::VersionInventoryGuard)> {
    plan_keeping(layout, keep, applying, None, inspect_services)
}

/// `plan` for a command that has moved the pointer: `replaced` is the
/// generation it named when the command began, which that command's own
/// sweep keeps (see `sweep::found`).
fn plan_keeping<T: Into<services::References>>(
    layout: &Layout,
    keep: Option<usize>,
    applying: bool,
    replaced: Option<&Path>,
    inspect_services: impl FnOnce() -> Result<T>,
) -> Result<(Plan, installation::VersionInventoryGuard)> {
    if keep.is_some() {
        layout.preflight()?;
    } else {
        layout.preflight_paths()?;
    }
    let active = layout.active()?;
    let mut plan = Plan {
        operation: if keep.is_some() { "prune" } else { "uninstall" },
        current: active.as_ref().map(|a| a.current.id.clone()),
        remove: Vec::new(),
        retained: Vec::new(),
        keep,
        sweep: Vec::new(),
        unswept: Vec::new(),
        services: Vec::new(),
        temp_files: Vec::new(),
        state_home: Vec::new(),
        state_db: None,
        repo_leftovers: Vec::new(),
        live_processes: Vec::new(),
        bin_scan_truncated: None,
        external_preserved: Vec::new(),
    };
    let pins = installation::VersionInventoryGuard::default();
    let Some(keep) = keep else {
        let references: services::References = inspect_services()?.into();
        ensure!(
            !references.any,
            "a daemon or connector user service is installed; remove its registration before removing desktop launchers"
        );
        // The pointer goes first: the installation is deactivated before
        // anything of it is removed, so an uninstall that stops part-way
        // never reads as an active installation with pieces missing. What
        // it leaves then is no active release and some launchers or
        // commands, which this plan lists again when it is run again.
        if active.is_some() {
            plan.remove.push(layout.root.join("current"));
        }
        // Scan ~/.local/bin for every owned symlink (including binaries
        // dropped by later builds / dangling links); edited or foreign files
        // are preserved with a reason rather than refusing the whole uninstall.
        let bin_scan = layout.scan_bin_links()?;
        plan.remove.extend(bin_scan.owned);
        for (path, reason) in bin_scan.preserved {
            plan.retained.push(Entry { path, reason });
        }
        if bin_scan.truncated {
            plan.bin_scan_truncated = Some(true);
            plan.retained.push(Entry {
                path: layout.bin.clone(),
                reason: "bin directory exceeded 1000-entry scan cap; check for remaining symlinks",
            });
        }
        // Classify the launcher independently: an edited or foreign app/entry
        // stays in `retained` instead of blocking removal of the rest.
        match layout.classify_application()? {
            None => {}
            Some(true) => plan.remove.push(layout.application.clone()),
            Some(false) => plan.retained.push(Entry {
                path: layout.application.clone(),
                reason: if cfg!(target_os = "macos") {
                    "edited or foreign application bundle; preserved"
                } else {
                    "edited or foreign desktop entry; preserved"
                },
            }),
        }
        if let Some(legacy) = &layout.legacy_application
            && legacy.symlink_metadata().is_ok()
        {
            if layout.path_is_replaceable(legacy)? {
                plan.remove.push(legacy.clone());
            } else {
                plan.retained.push(Entry {
                    path: legacy.clone(),
                    reason: "edited or foreign legacy launcher; preserved",
                });
            }
        }
        return Ok((plan, pins));
    };
    ensure!(keep <= 1000, "keep count exceeds 1000 versions");
    let leftovers = sweep::found(layout, active.as_ref(), replaced);
    plan.sweep = leftovers.remove;
    plan.unswept = leftovers.kept;
    let versions = layout.root.join("versions");
    let mut directories = match std::fs::read_dir(&versions) {
        Ok(entries) => entries.take(1001).collect::<std::io::Result<Vec<_>>>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((plan, pins)),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        directories.len() <= 1000,
        "retained version inventory exceeds 1000 entries"
    );
    // Directory modification time only chooses additional retention order;
    // content hashes and lifetime pins, never timestamps, authorize removal.
    directories.sort_by_key(|entry| {
        std::cmp::Reverse((
            entry.metadata().and_then(|m| m.modified()).ok(),
            entry.file_name(),
        ))
    });
    let mut extra = 0;
    let launcher = layout.copied_launcher_version()?;
    let protected = |id: &str| {
        active
            .as_ref()
            .is_some_and(|a| a.current.id == id || a.previous.as_ref().is_some_and(|p| p.id == id))
            || launcher.as_deref() == Some(id)
    };
    let candidates: Vec<_> = directories
        .iter()
        .filter_map(|entry| {
            let id = entry.file_name().to_str()?.to_owned();
            (id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) && !protected(&id))
                .then_some(id)
        })
        .collect();
    let pins = installation::reserve_versions_for_inventory(&layout.root, &candidates, applying)?;
    let service_references: services::References = inspect_services()?.into();
    for entry in directories {
        let path = entry.path();
        let id = entry.file_name().to_string_lossy().into_owned();
        let protected = active
            .as_ref()
            .is_some_and(|a| a.current.id == id || a.previous.as_ref().is_some_and(|p| p.id == id));
        let reason = if protected {
            Some("active or rollback version")
        } else if launcher.as_deref() == Some(&id) {
            Some("visible application supplies the managed launcher")
        } else if service_references.retains(&id) {
            Some("installed user service may reference retained binaries")
        } else if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            Some("unrecognized directory; preserved")
        } else if checked_version(layout, &path)? != installation::LOCK_FORMAT {
            Some("older release has no lifetime pin contract")
        } else if extra < keep {
            extra += 1;
            Some("additional retained version")
        } else if pins.is_busy(&id) {
            Some("running process uses this version")
        } else {
            plan.remove.push(path.clone());
            None
        };
        if let Some(reason) = reason {
            plan.retained.push(Entry { path, reason });
        }
    }
    plan.remove.sort();
    plan.retained.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((plan, pins))
}

/// Carry out a reviewed plan. On a Mac that registers bundles, each removed
/// bundle is forgotten as it goes, and after an uninstall every retained
/// build too, since none is active; the command reports what was told.
fn apply(layout: &Layout, plan: &Plan) -> Result<()> {
    if plan.operation == "uninstall" {
        layout.preflight_paths()?;
        // Read before the pointer goes: a program started through the
        // command in the bin folder is found through the pointer, and
        // the release it is in is kept.
        let program = std::env::current_exe()
            .ok()
            .and_then(|path| path.canonicalize().ok());
        for path in &plan.remove {
            let removed = remove_owned(layout, path)
                .with_context(|| stopped(layout, path, program.as_deref()))?;
            ensure!(removed, "{}", stopped(layout, path, program.as_deref()));
        }
        layout.settle_launch_services();
    } else {
        layout.preflight()?;
        dirs::secure_state_dir(&layout.root.join("retired"))?;
        for path in &plan.remove {
            checked_version(layout, path)?;
            // A no-op wherever bundles are not registered.
            layout.forget_stored(&path.join("AgentDocker.app"));
            // Keep the staging directory on any verification/cleanup failure.
            // Never let a TempDir destructor erase an unexpectedly changed tree.
            let stage = tempfile::tempdir_in(layout.root.join("retired"))?.keep();
            let moved = stage.join(path.file_name().context("release lacks a name")?);
            std::fs::rename(path, &moved)?;
            std::fs::File::open(layout.root.join("versions"))?.sync_all()?;
            checked_version(layout, &moved)
                .with_context(|| format!("changed release retained at {}", moved.display()))?;
            // Marked as verified before the deletion begins, so that one
            // that stops is finished by the next sweep.
            sweep::discard(&stage, Some(&moved))?;
        }
        for leftover in &plan.sweep {
            sweep::remove(layout, leftover)?;
        }
    }
    Ok(())
}

/// Remove one thing an uninstall plan lists, re-verifying ownership of that
/// specific path right before unlinking it (never failing for an unrelated
/// edited/foreign entry elsewhere). Returns `Ok(true)` if removed (or already
/// gone) and `Ok(false)` if the entry changed since preview and was preserved.
pub(super) fn remove_owned(layout: &Layout, path: &Path) -> Result<bool> {
    layout.preflight_paths()?;
    if path.symlink_metadata().is_err() {
        return Ok(true);
    }
    let owned = if path == layout.root.join("current") {
        path.symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
    } else if path.parent() == Some(layout.bin.as_path()) {
        layout.is_owned_link(path)?
    } else if path == layout.application {
        layout.classify_application()? == Some(true)
    } else if layout.legacy_application.as_deref() == Some(path) {
        layout.path_is_replaceable(path)?
    } else {
        false
    };
    if !owned {
        return Ok(false);
    }
    if path.symlink_metadata()?.is_dir() {
        layout.launch_services(Registration::Unregister, path);
        std::fs::remove_dir_all(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    std::fs::File::open(path.parent().context("launcher has no parent")?)?.sync_all()?;
    Ok(true)
}

/// What an uninstall says when it stops at `path`. The pointer is the
/// first thing it removes, so while the pointer is there nothing was
/// removed; once it is gone no release is active, a command still in
/// the bin folder runs nothing, and the way to finish is the same
/// uninstall, typed with a program that still runs: this one, unless it
/// was itself in what the uninstall was removing (the application) or its
/// path cannot be written in a command; either way the person is then
/// told where a program is, never given the bare command alone.
fn stopped(layout: &Layout, path: &Path, program: Option<&Path>) -> String {
    if layout.root.join("current").symlink_metadata().is_ok() {
        return format!(
            "the uninstall stopped at {} and removed nothing: the installation is as it was",
            path.display()
        );
    }
    let named = program
        .filter(|program| program.is_file())
        .and_then(Path::to_str);
    let again = match named {
        Some(program) => layout.uninstall_with(Some(program)),
        None => format!(
            "{}, typed with the `agentdocker` of a package or of a release kept under {}",
            layout.uninstall_with(None),
            layout.root.join("versions").display()
        ),
    };
    format!(
        "the uninstall stopped at {}. It had deactivated the installation: no release is active, and any command left in {} runs nothing. Run it again to remove what is left: {again}",
        path.display(),
        layout.bin.display()
    )
}

fn service_installed(layout: &Layout) -> Result<services::References> {
    services::inventory(layout)
}

/// The caller still holds the activation's installation lock. Cleanup is
/// best-effort after that successful switch: a damaged old payload or an I/O
/// failure must not make the caller retry an already-committed activation.
///
/// `replaced` is the generation the pointer named before this activation
/// moved it: this cleanup keeps it, for a reader that followed the pointer
/// just before, and the next one removes it.
pub(super) fn after_activation(
    layout: &Layout,
    _install_lock: &lock::Lock,
    replaced: Option<&Path>,
) -> serde_json::Value {
    let result = (|| {
        let _services = installation::service_inventory_guard(&layout.root, true)?;
        clean_up(layout, replaced, || service_installed(layout))
    })();
    match result {
        Ok(plan) => {
            let mut report = json!({
                "completed": true,
                "removed_versions": plan.remove.len(),
                "retained_versions": plan.retained.len(),
                "swept": plan.sweep.len(),
            });
            if !plan.unswept.is_empty() {
                report["unswept"] = json!(plan.unswept);
            }
            report
        }
        Err(error) => json!({
            "completed": false,
            "error": format!("{error:#}"),
            "summary": "activation succeeded; unused-build cleanup did not finish",
        }),
    }
}

/// What an activation's cleanup does: a prune that keeps no additional
/// release, and the sweep with it. Returns the plan it carried out.
fn clean_up<T: Into<services::References>>(
    layout: &Layout,
    replaced: Option<&Path>,
    service: impl FnOnce() -> Result<T>,
) -> Result<Plan> {
    let (plan, _pins) = plan_keeping(layout, Some(0), true, replaced, service)?;
    if !plan.remove.is_empty() || !plan.sweep.is_empty() {
        apply(layout, &plan)?;
    }
    Ok(plan)
}

/// The sweep alone, as a prune after the last activation makes it: every
/// generation the pointer does not name goes. For the tests that read
/// the installation while it is activated over and over.
#[cfg(test)]
pub(super) fn sweep_now(layout: &Layout) -> Result<usize> {
    let active = layout.active()?;
    let found = sweep::found(layout, active.as_ref(), None);
    for leftover in &found.remove {
        sweep::remove(layout, leftover)?;
    }
    Ok(found.remove.len())
}

/// The releases a cleanup removed and kept, for the tests that count them.
#[cfg(test)]
fn prune_activated<T: Into<services::References>>(
    layout: &Layout,
    service: impl FnOnce() -> Result<T>,
) -> Result<(usize, usize)> {
    let plan = clean_up(layout, None, service)?;
    Ok((plan.remove.len(), plan.retained.len()))
}

pub(super) fn run(
    layout: &Layout,
    keep: Option<usize>,
    preview: bool,
    expected: Option<&str>,
) -> Result<()> {
    run_with(layout, keep, preview, expected, || {
        service_installed(layout)
    })
}

/// `run` with the service inventory supplied by the caller, so a test can
/// exercise the lock and plan without a user service manager to ask.
fn run_with<T: Into<services::References>>(
    layout: &Layout,
    keep: Option<usize>,
    preview: bool,
    expected: Option<&str>,
    inspect_services: impl FnOnce() -> Result<T>,
) -> Result<()> {
    // Refuse redirected or foreign installation paths before creating a lock.
    if keep.is_some() {
        layout.preflight()?;
    } else {
        layout.preflight_paths()?;
    }
    let _install_lock = if !preview {
        layout.ensure_root()?;
        dirs::private_file(&layout.root.join("install.lock"), true, false)?;
        Some(
            lock::try_exclusive(&layout.root.join("install.lock"))?
                .context("another desktop installation is in progress")?,
        )
    } else {
        None
    };
    if keep.is_some() {
        layout.preflight()?;
    } else {
        layout.preflight_paths()?;
    }
    let _services = installation::service_inventory_guard(&layout.root, !preview)?;
    let (plan, _pins) = plan(layout, keep, !preview, inspect_services)?;
    let id = plan.id()?;
    if let Some(expected) = expected {
        ensure!(id == expected, "maintenance plan changed; review again");
    }
    let applied = !preview && (!plan.remove.is_empty() || !plan.sweep.is_empty());
    if applied {
        apply(layout, &plan)?;
    }
    let mut report = json!({
        "maintenance":plan, "plan_id":id, "preview":preview,
        "sessions":"running sessions continue; versions with lifetime pins are retained",
        "settings":"daemon state, provider configuration and service registration are preserved",
        "provider_configuration":"tools keep AgentDocker's MCP entries and hooks; `agentdocker setup --remove` takes them out (and `setup --undo` puts them back)",
    });
    if let Some(registration) = layout.launch_services_report().filter(|_| applied) {
        report["launch_services"] = registration;
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn fixture() -> (tempfile::TempDir, Layout) {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout::new(temp.path().to_owned()).unwrap();
        layout.ensure_root().unwrap();
        (temp, layout)
    }

    pub(super) fn retained(layout: &Layout, marker: &str, pin: u32) -> Release {
        let mut release = super::super::tests::release(layout, marker);
        let payload = layout.payload(&release);
        let metadata = payload.join(if cfg!(target_os = "macos") {
            "Contents/Resources/build.json"
        } else {
            "build.json"
        });
        std::fs::create_dir_all(metadata.parent().unwrap()).unwrap();
        std::fs::write(
            metadata,
            json!({"format":1,"product":"agentdocker","installation_lock":pin,
                "launcher_redirect": release.launcher_redirect})
            .to_string(),
        )
        .unwrap();
        let old = payload.parent().unwrap().to_owned();
        release.id = tree_hash(&payload).unwrap();
        release.tree_sha256 = release.id.clone();
        release.installation_lock = pin;
        std::fs::rename(old, layout.root.join("versions").join(&release.id)).unwrap();
        release
    }

    /// A plan's id is the hash of its JSON, and a preview is applied by
    /// naming that id: the bytes are a contract between the two runs, and
    /// with the app, which passes the id back. They are pinned here: the
    /// field names, their order, what is left out when empty, and the
    /// hash of exactly those bytes.
    #[test]
    fn a_plans_serialization_and_its_id_are_pinned() {
        let plan = |operation, current: Option<&str>, remove: &[&str], keep| Plan {
            operation,
            current: current.map(str::to_owned),
            remove: remove.iter().map(PathBuf::from).collect(),
            retained: Vec::new(),
            keep,
            sweep: Vec::new(),
            unswept: Vec::new(),
            services: Vec::new(),
            temp_files: Vec::new(),
            state_home: Vec::new(),
            state_db: None,
            repo_leftovers: Vec::new(),
            live_processes: Vec::new(),
            bin_scan_truncated: None,
            external_preserved: Vec::new(),
        };
        let mut prune = plan(
            "prune",
            Some("release-id"),
            &["/prefix/versions/old"],
            Some(1),
        );
        prune.retained.push(Entry {
            path: "/prefix/versions/kept".into(),
            reason: "additional retained version",
        });
        let mut swept = plan("prune", Some("release-id"), &[], Some(0));
        swept.sweep.push(sweep::Leftover {
            path: "/prefix/generations/left".into(),
            kind: "generation",
        });
        swept.unswept.push(Entry {
            path: "/prefix/retired/other".into(),
            reason: "unrecognized; preserved",
        });
        let uninstall = plan(
            "uninstall",
            None,
            &["/prefix/current", "/prefix/.local/bin/agentdocker"],
            None,
        );
        let pinned = [
            (
                &prune,
                r#"{"operation":"prune","current":"release-id","remove":["/prefix/versions/old"],"retained":[{"path":"/prefix/versions/kept","reason":"additional retained version"}],"keep":1}"#,
                "30d105c9f757ce49b88c73106e0abfc81c04b0ceb8b1e4bee127f7e511277d9b",
            ),
            (
                &swept,
                r#"{"operation":"prune","current":"release-id","remove":[],"retained":[],"keep":0,"sweep":[{"path":"/prefix/generations/left","kind":"generation"}],"unswept":[{"path":"/prefix/retired/other","reason":"unrecognized; preserved"}]}"#,
                "b97fa02e02f8f40c4c7c033f575e8eaaec3edfc2357e7a556f2e740b4f1cd560",
            ),
            (
                &uninstall,
                r#"{"operation":"uninstall","current":null,"remove":["/prefix/current","/prefix/.local/bin/agentdocker"],"retained":[],"keep":null}"#,
                "5d086bb43697f775a9669d626a9397c66bd4d2fdd92b972b46bc5618552f49a0",
            ),
        ];
        for (plan, bytes, id) in pinned {
            assert_eq!(serde_json::to_string(plan).unwrap(), bytes);
            assert_eq!(plan.id().unwrap(), id, "{bytes}");
        }
    }

    #[test]
    fn pruning_keeps_active_previous_running_and_legacy_releases() {
        let (_temp, layout) = fixture();
        let old = retained(&layout, "old", 1);
        let busy = retained(&layout, "busy", 1);
        let legacy = retained(&layout, "legacy", 0);
        let previous = retained(&layout, "previous", 1);
        let current = retained(&layout, "current", 1);
        layout
            .activate(current.clone(), Some(previous.clone()))
            .unwrap();
        dirs::secure_state_dir(&layout.root.join("pins")).unwrap();
        let pinned = lock::try_shared(&installation::pin_path(&layout.root, &busy.id).unwrap())
            .unwrap()
            .unwrap();
        let (review, _) = plan(&layout, Some(0), false, || Ok(false)).unwrap();
        assert_eq!(review.remove, [layout.root.join("versions").join(&old.id)]);
        assert_eq!(review.retained.len(), 4);
        assert!(
            !installation::pin_path(&layout.root, &old.id)
                .unwrap()
                .exists(),
            "preview must not create pins"
        );
        let (action, locks) = plan(&layout, Some(0), true, || Ok(false)).unwrap();
        assert_eq!(review.id().unwrap(), action.id().unwrap());
        apply(&layout, &action).unwrap();
        drop(locks);
        assert!(!layout.payload(&old).exists());
        for release in [&busy, &legacy, &previous, &current] {
            assert!(layout.payload(release).exists());
        }
        assert!(
            installation::pin_path(&layout.root, &old.id)
                .unwrap()
                .exists()
        );
        drop(pinned);
        // Other tests may have forked with the pin descriptor before drop;
        // their exec closes it. Wait for that bounded release, as lock's own
        // tests do, while still requiring precisely the former busy version.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let (next, _) = plan(&layout, Some(0), false, || Ok(false)).unwrap();
            if !next.remove.is_empty() {
                assert_eq!(next.remove, [layout.root.join("versions").join(&busy.id)]);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "release pin never cleared"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn exact_stopped_service_keeps_only_its_version_through_unrelated_deletion() {
        let (_temp, layout) = fixture();
        let needed = retained(&layout, "stopped-service", 1);
        let unrelated = retained(&layout, "unused-version", 1);
        let current = retained(&layout, "active", 1);
        layout.activate(current, None).unwrap();
        let selected = layout
            .payload(&needed)
            .join(layout.binary_subdir())
            .join("agentd");
        let (review, reservations) = plan(&layout, Some(0), true, || {
            let mut refs = services::References::default();
            refs.include(&layout.root, &selected)?;
            Ok(refs)
        })
        .unwrap();
        assert_eq!(
            review.remove,
            [layout.root.join("versions").join(&unrelated.id)]
        );
        assert!(
            lock::try_shared(&installation::pin_path(&layout.root, &unrelated.id).unwrap())
                .unwrap()
                .is_none()
        );
        apply(&layout, &review).unwrap();
        assert!(selected.is_file());
        assert!(!layout.payload(&unrelated).exists());
        drop(reservations);
        let (next, _) = plan(&layout, Some(0), false, || Ok(false)).unwrap();
        assert_eq!(next.remove, [layout.root.join("versions").join(&needed.id)]);
    }

    #[test]
    fn repeated_activation_prunes_only_unused_owned_builds() {
        let (_temp, layout) = fixture();
        let legacy = retained(&layout, "legacy", 0);
        let busy = retained(&layout, "running", 1);
        dirs::secure_state_dir(&layout.root.join("pins")).unwrap();
        let _pin = lock::try_shared(&installation::pin_path(&layout.root, &busy.id).unwrap())
            .unwrap()
            .unwrap();
        let unknown = layout.root.join("versions/user-files");
        std::fs::create_dir(&unknown).unwrap();
        std::fs::write(unknown.join("keep"), "private content").unwrap();
        let _install = lock::try_exclusive(&layout.root.join("install.lock"))
            .unwrap()
            .unwrap();
        let mut previous = None;
        for n in 0..12 {
            let current = retained(&layout, &format!("release-{n}"), 1);
            layout.activate(current.clone(), previous.clone()).unwrap();
            let (removed, kept) = prune_activated(&layout, || Ok(false)).unwrap();
            assert_eq!(removed, usize::from(n >= 2));
            assert_eq!(kept, if n == 0 { 4 } else { 5 });
            assert!(layout.payload(&current).exists());
            if let Some(rollback) = &previous {
                assert!(layout.payload(rollback).exists());
            }
            assert!(layout.payload(&legacy).exists());
            assert!(layout.payload(&busy).exists());
            assert_eq!(
                std::fs::read_to_string(unknown.join("keep")).unwrap(),
                "private content"
            );
            previous = Some(current);
        }
        assert_eq!(
            std::fs::read_dir(layout.root.join("versions"))
                .unwrap()
                .count(),
            5
        );
    }

    #[test]
    fn automatic_cleanup_preserves_service_references_and_changed_builds() {
        let (_temp, layout) = fixture();
        let old = retained(&layout, "old", 1);
        let current = retained(&layout, "active", 1);
        layout.activate(current.clone(), None).unwrap();
        let before = layout.active().unwrap();
        let _install = lock::try_exclusive(&layout.root.join("install.lock"))
            .unwrap()
            .unwrap();
        assert_eq!(prune_activated(&layout, || Ok(true)).unwrap(), (0, 2));
        assert!(layout.payload(&old).exists());

        let changed = layout.payload(&old).join("user-file");
        std::fs::write(&changed, "preserve").unwrap();
        assert!(prune_activated(&layout, || Ok(false)).is_err());
        assert_eq!(layout.active().unwrap(), before);
        assert!(layout.payload(&current).exists());
        assert_eq!(std::fs::read_to_string(changed).unwrap(), "preserve");
    }

    #[test]
    fn a_stopped_connector_registration_protects_only_its_unpinned_executable() {
        let (_temp, layout) = fixture();
        let old = retained(&layout, "connector-executable", 1);
        let unused = retained(&layout, "unrelated", 1);
        let current = retained(&layout, "active", 1);
        layout.activate(current, None).unwrap();
        let mut references = services::References::default();
        references
            .include(&layout.root, &layout.payload(&old))
            .unwrap();
        assert!(references.any && references.retains(&old.id));
        assert!(!references.retains(&unused.id));
        assert!(plan(&layout, None, false, || Ok(references)).is_err());
        assert_eq!(
            prune_activated(&layout, || {
                let mut references = services::References::default();
                references.include(&layout.root, &layout.payload(&old))?;
                Ok(references)
            })
            .unwrap(),
            (1, 2)
        );
        assert!(layout.payload(&old).exists());
        assert!(!layout.payload(&unused).exists());
        assert_eq!(
            prune_activated(&layout, || Ok(services::References::default())).unwrap(),
            (1, 1)
        );
    }

    #[test]
    fn cached_registration_without_a_definition_still_protects_stopped_binaries() {
        let (_temp, layout) = fixture();
        let old = retained(&layout, "stopped-loaded-service", 1);
        let current = retained(&layout, "active", 1);
        layout.activate(current, None).unwrap();
        assert_eq!(
            prune_activated(&layout, || Ok(services::References::from(true))).unwrap(),
            (0, 2)
        );
        assert!(layout.payload(&old).exists());
        assert!(
            plan(&layout, None, false, || Ok(services::References::from(
                true
            )))
            .is_err()
        );
        // A failed query does not authorize deletion. Only a positively empty
        // inventory releases the protection; exercise the production planner.
        assert!(
            prune_activated::<services::References>(&layout, || bail!("manager unavailable"))
                .is_err()
        );
        assert!(layout.payload(&old).exists());
        assert_eq!(
            prune_activated(&layout, || Ok(services::References::default())).unwrap(),
            (1, 1)
        );
        assert!(!layout.payload(&old).exists());
    }

    #[test]
    fn legacy_registrar_finishing_during_inventory_cannot_expose_its_build() {
        let (_temp, layout) = fixture();
        let old = retained(&layout, "legacy-registrar", 1);
        let current = retained(&layout, "active", 1);
        layout.activate(current, None).unwrap();
        dirs::secure_state_dir(&layout.root.join("pins")).unwrap();
        let registrar = lock::try_shared(&installation::pin_path(&layout.root, &old.id).unwrap())
            .unwrap()
            .unwrap();
        let (review, pins) = plan(&layout, Some(0), true, || {
            // Inventory sees absence, then the older registrar finishes and
            // releases its pin. Reservation must precede this observation.
            drop(registrar);
            Ok(services::References::default())
        })
        .unwrap();
        assert!(pins.is_busy(&old.id));
        assert!(review.remove.is_empty());
        assert!(layout.payload(&old).exists());
        drop(pins);
        let (next, _) = plan(&layout, Some(0), true, || {
            let mut references = services::References::default();
            references.include(&layout.root, &layout.payload(&old))?;
            Ok(references)
        })
        .unwrap();
        assert!(next.remove.is_empty());
        assert!(next.retained.iter().any(|entry| entry.path
            == layout.root.join("versions").join(&old.id)
            && entry.reason == "installed user service may reference retained binaries"));
    }

    #[test]
    fn inactive_build_is_reserved_before_service_inventory_until_deletion() {
        let (_temp, layout) = fixture();
        let old = retained(&layout, "inactive-service-candidate", 1);
        let current = retained(&layout, "active", 1);
        layout.activate(current, None).unwrap();
        let pin = installation::pin_path(&layout.root, &old.id).unwrap();
        let (action, pins) = plan(&layout, Some(0), true, || {
            // A legacy process starting after reservation cannot obtain its
            // lifetime pin and therefore cannot publish a new registration.
            assert!(lock::try_shared(&pin)?.is_none());
            Ok(false)
        })
        .unwrap();
        assert_eq!(action.remove, [layout.root.join("versions").join(&old.id)]);
        assert!(lock::try_shared(&pin).unwrap().is_none());
        apply(&layout, &action).unwrap();
        assert!(!layout.payload(&old).exists());
        drop(pins);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pruning_protects_a_compatible_launcher_after_successive_legacy_activations() {
        let (_temp, layout) = fixture();
        let modern = retained(&layout, "modern", 1);
        let mut first = retained(&layout, "older one", 1);
        let mut second = retained(&layout, "older two", 1);
        first.launcher_redirect = 0;
        second.launcher_redirect = 0;
        layout.activate(modern.clone(), None).unwrap();
        layout
            .activate(first.clone(), Some(modern.clone()))
            .unwrap();
        layout.activate(second, Some(first)).unwrap();
        let (review, _) = plan(&layout, Some(0), false, || Ok(false)).unwrap();
        assert!(review.remove.is_empty());
        assert!(review.retained.iter().any(|entry| entry.path
            == layout.root.join("versions").join(&modern.id)
            && entry.reason == "visible application supplies the managed launcher"));
        let (removal, _) = plan(&layout, None, true, || Ok(false)).unwrap();
        apply(&layout, &removal).unwrap();
        let (review, _) = plan(&layout, Some(0), false, || Ok(false)).unwrap();
        assert!(
            review
                .remove
                .contains(&layout.root.join("versions").join(modern.id))
        );
    }

    /// Launch Services requests are recorded, never made: a pruned build is
    /// forgotten before it is removed, and an uninstall forgets the removed
    /// launcher and then every retained build, since none is active.
    #[cfg(target_os = "macos")]
    #[test]
    fn pruning_and_uninstalling_forget_the_bundles_they_remove() {
        use super::super::launch_services::Registrar;
        let (_temp, mut layout) = fixture();
        let (registrar, calls) = Registrar::recorder();
        layout.registrar = registrar;
        let take = || std::mem::take(&mut *calls.lock().unwrap());
        let old = retained(&layout, "old", 1);
        let previous = retained(&layout, "previous", 1);
        let current = retained(&layout, "current", 1);
        layout.activate(previous.clone(), None).unwrap();
        layout
            .activate(current.clone(), Some(previous.clone()))
            .unwrap();
        take();

        run_with(&layout, Some(0), false, None, || Ok(false)).unwrap();
        assert!(!layout.payload(&old).exists());
        assert_eq!(
            take(),
            [(Registration::Unregister, layout.payload(&old))],
            "a pruned build is forgotten, and nothing else"
        );

        run_with(&layout, None, false, None, || Ok(false)).unwrap();
        assert!(!layout.application.exists());
        let mut made = take();
        assert_eq!(
            made.remove(0),
            (Registration::Unregister, layout.application.clone())
        );
        made.sort_by(|a, b| a.1.cmp(&b.1));
        let mut retained = vec![layout.payload(&previous), layout.payload(&current)];
        retained.sort();
        assert_eq!(
            made,
            retained
                .into_iter()
                .map(|bundle| (Registration::Unregister, bundle))
                .collect::<Vec<_>>(),
            "nothing is registered once the installation is gone"
        );
    }

    #[test]
    fn uninstall_removes_only_owned_launchers_and_is_resumable() {
        let (_temp, layout) = fixture();
        let release = retained(&layout, "current", 1);
        layout.activate(release.clone(), None).unwrap();
        let settings = layout.prefix.join("provider-settings.json");
        std::fs::write(&settings, "keep settings").unwrap();
        let (review, _) = plan(&layout, None, false, || Ok(false)).unwrap();
        assert!(layout.active().unwrap().is_some());
        apply(&layout, &review).unwrap();
        assert!(layout.active().unwrap().is_none());
        assert!(layout.payload(&release).exists());
        assert_eq!(std::fs::read_to_string(settings).unwrap(), "keep settings");
        assert!(
            plan(&layout, None, false, || Ok(false))
                .unwrap()
                .0
                .remove
                .is_empty()
        );
        for (link, _) in layout.links() {
            assert!(link.symlink_metadata().is_err());
        }
    }

    /// An uninstall deactivates before it removes: the pointer is the
    /// first thing to go. Stopped after any step, no release is active,
    /// what is left reads as an operation that stopped (never as an
    /// installation in use with pieces missing), and running it again
    /// removes the rest. Before, the pointer went last, and an uninstall
    /// stopped anywhere read as installed.
    #[test]
    fn an_uninstall_stopped_at_any_step_has_deactivated_and_finishes_when_run_again() {
        let steps = {
            let (_temp, layout) = fixture();
            let release = retained(&layout, "current", 1);
            layout.activate(release, None).unwrap();
            let (whole, _) = plan(&layout, None, false, || Ok(false)).unwrap();
            assert_eq!(
                whole.remove.first(),
                Some(&layout.root.join("current")),
                "the pointer is removed first: {:?}",
                whole.remove
            );
            whole.remove.len()
        };
        assert!(steps >= 5, "the pointer, three commands and the launcher");
        for stopped_after in 1..steps {
            let (_temp, layout) = fixture();
            let release = retained(&layout, "current", 1);
            layout.activate(release.clone(), None).unwrap();
            let (mut review, _) = plan(&layout, None, false, || Ok(false)).unwrap();
            let rest = review.remove.split_off(stopped_after);
            apply(&layout, &review).unwrap();

            assert!(
                layout.active().unwrap().is_none(),
                "stopped after {stopped_after}: deactivated"
            );
            let found = layout.condition(None);
            assert_eq!(
                found.installation, "interrupted",
                "stopped after {stopped_after}: {found:?}"
            );
            assert!(
                found.way_out[0].contains("an uninstall stopped before it had removed them"),
                "{:?}",
                found.way_out
            );
            // Run again, it plans exactly what was left, and finishes.
            let (again, _) = plan(&layout, None, false, || Ok(false)).unwrap();
            assert_eq!(again.remove, rest, "stopped after {stopped_after}");
            apply(&layout, &again).unwrap();
            let found = layout.condition(None);
            assert_eq!(
                (found.installation, found.launcher, found.links),
                ("deactivated", "missing", "none"),
                "stopped after {stopped_after}: {found:?}"
            );
            assert!(found.way_out.is_empty());
            assert!(layout.payload(&release).exists(), "the release is kept");
        }
    }

    /// A removal that fails, rather than a process that dies: the
    /// uninstall says where it stopped and what that left. On the pointer
    /// itself nothing was removed and the installation is as it was; on
    /// anything after it the installation is deactivated, and the message
    /// gives the uninstall to run again typed with the program that is
    /// running, since the command in the bin folder runs nothing by then.
    #[cfg(unix)]
    #[test]
    fn an_uninstall_that_fails_says_what_it_left_and_how_to_finish() {
        use std::os::unix::fs::PermissionsExt;
        // Permission bits do not stop the superuser from unlinking.
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let writable = |path: &Path, yes: bool| {
            let mode = if yes { 0o700 } else { 0o500 };
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let (_temp, layout) = fixture();
        let release = retained(&layout, "current", 1);
        layout.activate(release, None).unwrap();
        let (whole, _) = plan(&layout, None, false, || Ok(false)).unwrap();

        // The pointer cannot be removed: nothing is.
        writable(&layout.root, false);
        let refused = apply(&layout, &whole);
        writable(&layout.root, true);
        let said = format!("{:#}", refused.unwrap_err());
        assert!(
            said.contains("removed nothing: the installation is as it was"),
            "{said}"
        );
        assert!(layout.active().unwrap().is_some());
        let found = layout.condition(layout.active().unwrap().as_ref());
        assert_eq!(
            (found.installation, found.links, found.way_out.len()),
            ("active", "complete", 0),
            "{found:?}"
        );
        assert_eq!(
            plan(&layout, None, false, || Ok(false)).unwrap().0.remove,
            whole.remove,
            "the same uninstall is still to do"
        );

        // A command cannot be removed: the pointer is gone by then.
        writable(&layout.bin, false);
        let refused = apply(&layout, &whole);
        writable(&layout.bin, true);
        let said = format!("{:#}", refused.unwrap_err());
        let program = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert!(
            said.contains(&format!(
                "the uninstall stopped at {}. It had deactivated the installation",
                layout.bin.join("agentdocker").display()
            )) && said.contains(&format!(
                "runs nothing. Run it again to remove what is left: `'{}' desktop --prefix '{}' uninstall`",
                program.display(),
                layout.prefix.display()
            )),
            "{said}"
        );
        // A program that is gone by then (it was in what was being
        // removed) is not named: the person is told where one is.
        let elsewhere = format!(
            "`agentdocker desktop --prefix '{}' uninstall`, typed with the `agentdocker` of a package or of a release kept under {}",
            layout.prefix.display(),
            layout.root.join("versions").display()
        );
        let gone = stopped(
            &layout,
            &layout.application,
            Some(&layout.application.join("agentdocker")),
        );
        assert!(gone.contains(&elsewhere), "{gone}");
        // Nor one whose path cannot be written in a command, though it is
        // there: the same words, not the bare command alone. (Only where a
        // file can have such a name.)
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            let unwritable = layout
                .prefix
                .join(std::ffi::OsStr::from_bytes(b"agentdocker-\xff"));
            std::fs::write(&unwritable, "a program").unwrap();
            let said = stopped(&layout, &layout.application, Some(&unwritable));
            assert!(said.contains(&elsewhere), "{said}");
        }
        assert!(layout.active().unwrap().is_none());
        let found = layout.condition(None);
        assert_eq!(
            (found.installation, found.links),
            ("interrupted", "complete"),
            "{found:?}"
        );
        assert!(
            found.way_out[0].contains("runs nothing while no release is active"),
            "{:?}",
            found.way_out
        );
        // Run again, as it says, it removes the rest.
        let (again, _) = plan(&layout, None, false, || Ok(false)).unwrap();
        assert_eq!(again.remove, whole.remove[1..]);
        apply(&layout, &again).unwrap();
        let found = layout.condition(None);
        assert_eq!(
            (found.installation, found.links, found.way_out.len()),
            ("deactivated", "none", 0),
            "{found:?}"
        );
    }

    #[test]
    fn an_absent_root_is_locked_before_non_preview_maintenance() {
        let temp = tempfile::tempdir().unwrap();
        let layout = Layout::new(temp.path().to_owned()).unwrap();
        // The service inventory is supplied, not asked of launchd or systemd:
        // a container or a CI runner without a user service manager must
        // still be able to check the lock and the plan.
        run_with(&layout, Some(0), true, None, || Ok(false)).unwrap();
        assert!(!layout.root.exists());
        run_with(&layout, Some(0), false, None, || Ok(false)).unwrap();
        let held = lock::try_exclusive(&layout.root.join("install.lock"))
            .unwrap()
            .unwrap();
        assert!(
            run_with(&layout, None, false, None, || Ok(false))
                .unwrap_err()
                .to_string()
                .contains("in progress")
        );
        drop(held);
    }

    #[test]
    fn escaped_installation_is_refused_before_creating_maintenance_state() {
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path().join("user");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(prefix.join(".local/share/agentdocker")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, prefix.join(".local/share/agentdocker/desktop"))
            .unwrap();
        let layout = Layout::new(prefix).unwrap();
        assert!(run(&layout, Some(0), false, None).is_err());
        assert_eq!(std::fs::read_dir(outside).unwrap().count(), 0);
    }

    #[test]
    fn changed_payload_or_foreign_launcher_is_preserved() {
        let (_temp, layout) = fixture();
        let release = retained(&layout, "changed", 1);
        layout.activate(release.clone(), None).unwrap();
        // A foreign regular file at one link name does NOT refuse the whole
        // uninstall: it stays in `retained` while the other owned launchers go.
        std::fs::remove_file(layout.bin.join("agentdocker")).unwrap();
        std::fs::write(layout.bin.join("agentdocker"), "foreign command").unwrap();
        // A dangling symlink for a binary dropped by a later build IS removed.
        let dropped = layout.bin.join("agentdocker-legacy-helper");
        symlink(
            layout
                .root
                .join("current/payload/bin/agentdocker-legacy-helper"),
            &dropped,
        )
        .unwrap();

        let (review, _) = plan(&layout, None, false, || Ok(false)).unwrap();
        assert!(
            review
                .retained
                .iter()
                .any(|e| e.path == layout.bin.join("agentdocker")),
            "foreign command must be reported in retained: {:?}",
            review.retained
        );
        assert!(
            review.remove.contains(&dropped),
            "dropped-binary link must be removed: {:?}",
            review.remove
        );
        assert!(
            review.remove.contains(&layout.bin.join("agentd")),
            "other owned links must still be removed: {:?}",
            review.remove
        );
        apply(&layout, &review).unwrap();
        assert_eq!(
            std::fs::read_to_string(layout.bin.join("agentdocker")).unwrap(),
            "foreign command"
        );
        assert!(dropped.symlink_metadata().is_err());
        assert!(layout.bin.join("agentd").symlink_metadata().is_err());
        assert!(layout.active().unwrap().is_none());

        // Pruning still refuses a changed retained payload.
        let (_temp2, layout2) = fixture();
        let changed = retained(&layout2, "changed", 1);
        std::fs::write(layout2.payload(&changed).join("foreign-file"), "preserve").unwrap();
        assert!(plan(&layout2, Some(0), false, || Ok(false)).is_err());
        assert!(layout2.payload(&changed).join("foreign-file").exists());
    }

    #[test]
    fn activation_changes_plan_and_user_services_prevent_orphaning_references() {
        let (_temp, layout) = fixture();
        let first = retained(&layout, "first", 1);
        let second = retained(&layout, "second", 1);
        let old = retained(&layout, "old", 1);
        layout.activate(first.clone(), None).unwrap();
        let (before, _) = plan(&layout, None, false, || Ok(false)).unwrap();
        layout.activate(second, Some(first)).unwrap();
        let (after, _) = plan(&layout, None, false, || Ok(false)).unwrap();
        assert_ne!(before.id().unwrap(), after.id().unwrap());
        assert!(plan(&layout, None, false, || Ok(true)).is_err());
        let (prune, _) = plan(&layout, Some(0), false, || Ok(true)).unwrap();
        assert!(prune.remove.is_empty());
        assert!(layout.payload(&old).exists());
        let (keep_extra, _) = plan(&layout, Some(1), false, || Ok(false)).unwrap();
        assert!(keep_extra.remove.is_empty());
    }
}
