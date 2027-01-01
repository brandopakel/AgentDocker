//! `agentdocker desktop update`: read the published download feed, fetch the
//! archive for this machine, prove it is the one the feed describes, and hand
//! the extracted payload to the installer that already knows how to preview,
//! pin and activate a release.
//!
//! The feed is the one `packaging/desktop/feed.py` writes: one version across
//! all targets, each archive with its byte count and SHA-256. Fetching uses
//! the system `curl` with HTTPS-only, redirect-limited, size-capped options,
//! so no new network stack ships in the CLI. A `file://` feed exists for the
//! offline smoke and is accepted only alongside `--local-preview`, the same
//! flag that admits local builds with an ad hoc signature.
//!
//! Nothing here restarts a daemon or stops an agent. The report says whether
//! agents are live so the person can decide when to restart.
#![cfg_attr(windows, allow(dead_code))]
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentdocker_core::desktop_report::{UpdateFacts, UpdateOutcome, UpdateStep};
use agentdocker_core::{Request, Response};
use agentdocker_host::{command, dirs};
use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[cfg(windows)]
use super::windows::{Layout, perform};
use super::{Activation, Install, inspect_with_signing};
#[cfg(not(windows))]
use super::{Layout, perform};

/// Where releases advertise themselves. GitHub redirects this to the asset of
/// the newest release, so the URL never changes.
#[cfg(not(windows))]
pub const DEFAULT_FEED: &str =
    "https://github.com/brandopakel/AgentDocker/releases/latest/download/updates.json";
#[cfg(windows)]
pub const DEFAULT_FEED: &str =
    "https://github.com/brandopakel/AgentDocker/releases/latest/download/updates-windows.json";
/// Where the newest prerelease's feed is kept. GitHub's `latest` never
/// names a prerelease, so each prerelease also publishes its feed to this one
/// fixed release, which only moves forward.
#[cfg(not(windows))]
pub const PREVIEW_FEED: &str = "https://github.com/brandopakel/AgentDocker/releases/download/channel-preview/updates-preview.json";
#[cfg(windows)]
pub const PREVIEW_FEED: &str = "https://github.com/brandopakel/AgentDocker/releases/download/channel-preview-windows/updates-preview-windows.json";
/// Environment override for the feed, so a fixture can point the app at a
/// local feed without a flag reaching through the desktop screen.
pub const FEED_ENV: &str = "AGENTDOCKER_UPDATE_FEED";
const FEED_MAX_BYTES: u64 = 128 * 1024;
/// The largest archive the feed may ask us to download.
const ARCHIVE_MAX_BYTES: u64 = 80 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(300);

pub struct Options {
    /// One feed to read, from `--feed` or the environment. `None` reads the
    /// stable feed, and the preview channel too when this installation is a
    /// prerelease or preview builds are allowed.
    pub feed: Option<String>,
    pub check: bool,
    pub apply: bool,
    pub local_preview: bool,
    pub socket: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct Feed {
    format: u32,
    product: String,
    channel: String,
    #[serde(default)]
    policy: Value,
    releases: Vec<FeedRelease>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct FeedRelease {
    target: String,
    version: String,
    source_commit: String,
    state_schema: u32,
    #[serde(default)]
    signing: String,
    #[serde(default)]
    notarized: Option<bool>,
    archive: Archive,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Archive {
    name: String,
    sha256: String,
    bytes: u64,
    url: String,
}

impl Archive {
    fn matches(&self, path: &Path) -> Result<bool> {
        let metadata = match path.symlink_metadata() {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        Ok(metadata.is_file() && metadata.len() == self.bytes && file_sha256(path)? == self.sha256)
    }
}

/// The one name a release's archive has for `target`: the feed is
/// refused when it names another, so this, and this with `.part` while it
/// is being fetched, are the only files an update writes in a download's
/// folder.
pub(super) fn archive_name(target: &str) -> String {
    format!(
        "agentdocker-desktop-{target}.{}",
        if target.ends_with("apple-darwin") || target.ends_with("pc-windows-msvc") {
            "zip"
        } else {
            "tar.gz"
        }
    )
}

/// The Rust target triple the installer accepts on this machine.
pub(super) fn host_target() -> &'static str {
    if cfg!(windows) {
        return "x86_64-pc-windows-msvc";
    }
    match (cfg!(target_os = "macos"), cfg!(target_arch = "aarch64")) {
        (true, true) => "aarch64-apple-darwin",
        (true, false) => "x86_64-apple-darwin",
        (false, true) => "aarch64-unknown-linux-gnu",
        (false, false) => "x86_64-unknown-linux-gnu",
    }
}

/// `MAJOR.MINOR.PATCH[-pre][+build]`, compared the way semantic versioning
/// says: numbers first, a pre-release below its release, build ignored.
fn compare_versions(a: &str, b: &str) -> Result<Ordering> {
    Ok(parse_version(a)?.cmp_precedence(&parse_version(b)?))
}

pub(super) fn parse_version(value: &str) -> Result<Version> {
    ensure!(value.len() <= 64, "update version exceeds 64 bytes");
    Version::parse(value).context("update version is not a semantic version")
}

fn curl_binary() -> String {
    if cfg!(target_os = "macos") {
        "/usr/bin/curl".into()
    } else if cfg!(windows) {
        std::env::var_os("SystemRoot")
            .map(|root| {
                PathBuf::from(root)
                    .join("System32/curl.exe")
                    .to_string_lossy()
                    .into_owned()
            })
            .unwrap_or_else(|| "curl.exe".into())
    } else {
        "curl".into()
    }
}

/// The exact `curl` invocation for one download: HTTPS only, including after
/// redirects, a bounded size, and a bounded time.
fn curl_argv(url: &str, destination: &Path, max_bytes: u64) -> Vec<String> {
    vec![
        curl_binary(),
        "--fail".into(),
        "--silent".into(),
        "--show-error".into(),
        "--location".into(),
        "--max-redirs".into(),
        "5".into(),
        "--proto".into(),
        "=https".into(),
        "--proto-redir".into(),
        "=https".into(),
        "--tlsv1.2".into(),
        "--max-time".into(),
        FETCH_TIMEOUT.as_secs().to_string(),
        "--max-filesize".into(),
        max_bytes.to_string(),
        "--output".into(),
        destination.to_string_lossy().into_owned(),
        "--".into(),
        url.into(),
    ]
}

/// Read a URL into `destination`. `https://` goes through `curl`; `file://`
/// is copied and only when a local preview was asked for.
fn fetch(url: &str, destination: &Path, max_bytes: u64, local_preview: bool) -> Result<()> {
    let result = fetch_inner(url, destination, max_bytes, local_preview).and_then(|()| {
        let metadata = destination.symlink_metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() <= max_bytes,
            "download exceeds its byte limit"
        );
        Ok(())
    });
    if result.is_err() {
        let _ = std::fs::remove_file(destination);
    }
    result
}

fn fetch_inner(url: &str, destination: &Path, max_bytes: u64, local_preview: bool) -> Result<()> {
    if let Some(path) = url.strip_prefix("file://") {
        ensure!(
            local_preview,
            "file:// feeds and archives are for local previews; pass --local-preview"
        );
        let source = Path::new(path);
        let size = source.symlink_metadata()?.len();
        ensure!(
            source.symlink_metadata()?.is_file() && size <= max_bytes,
            "local update source must be a regular file within {max_bytes} bytes"
        );
        std::fs::copy(source, destination)?;
        return Ok(());
    }
    ensure!(
        url.starts_with("https://"),
        "update sources must use https:// (got {url})"
    );
    let output = command::run(
        Path::new("/"),
        &curl_argv(url, destination, max_bytes),
        FETCH_TIMEOUT,
    )
    .context("cannot run curl to fetch the update")?;
    ensure!(
        output.success,
        "download of {url} failed: {}",
        output.text.trim()
    );
    Ok(())
}

/// A stable Mac app with an ad hoc signature is trusted only from this
/// repository's stable feed and its exact versioned archive. Selection has
/// already checked the channel, version, target, name and digest format.
fn official_ad_hoc(feed_url: &str, release: &FeedRelease) -> bool {
    feed_url == DEFAULT_FEED
        && release.signing == "ad-hoc"
        && release.notarized == Some(false)
        && release.target.ends_with("apple-darwin")
        && release.archive.url
            == format!(
                "https://github.com/brandopakel/AgentDocker/releases/download/v{}/{}",
                release.version,
                archive_name(&release.target)
            )
}

/// The explicit flag says yes to any local preview. Staying on
/// the preview channel is consent to its next build, but only a preview
/// with an ad hoc signature (`local-preview`) skips the
/// assessment: a Developer-ID-signed preview is still assessed.
fn accepts_ad_hoc(local_preview: bool, preview_consent: bool, release: &FeedRelease) -> bool {
    local_preview
        || (preview_consent
            && matches!(
                release.signing.as_str(),
                "local-preview" | "unsigned-preview"
            ))
}

/// The feeds a check reads. A prerelease was installed from the preview
/// channel, so it keeps looking there; a stable one looks there only when
/// preview builds are allowed. Either way the stable feed is read too:
/// 0.2.0 supersedes 0.2.0-beta.3, and a beta user is offered it.
fn feeds_for(explicit: Option<&str>, local_preview: bool, baseline: &str) -> Result<Vec<String>> {
    if let Some(feed) = explicit {
        return Ok(vec![feed.to_owned()]);
    }
    let mut feeds = vec![DEFAULT_FEED.to_owned()];
    if local_preview || !parse_version(baseline)?.pre.is_empty() {
        feeds.push(PREVIEW_FEED.to_owned());
    }
    Ok(feeds)
}

/// Whether a fetch failed because nothing is published at that address: an
/// HTTP 404 for an `https://` feed (curl's `--fail` makes it an error), or a
/// missing file for a `file://` fixture. A missing `curl` is also an io
/// NotFound, so that arm is for `file://` alone: a machine that cannot
/// fetch anything must not be told nothing was published.
fn not_published(url: &str, error: &anyhow::Error) -> bool {
    if url.starts_with("file://") {
        return error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
            .any(|io| io.kind() == std::io::ErrorKind::NotFound);
    }
    format!("{error:#}").contains("returned error: 404")
}

fn file_sha256(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// Validate a feed and pick the release for this machine. A universal Mac
/// archive stands in when no architecture-specific one is listed.
/// `read_preview` lets a check read a preview feed so it can say one exists;
/// `local_preview` is the person's consent to preview builds and local
/// archives, which a download still needs.
fn select(
    feed: &Feed,
    target: &str,
    local_preview: bool,
    read_preview: bool,
) -> Result<FeedRelease> {
    ensure!(
        feed.format == 1 && feed.product == "agentdocker",
        "unsupported update feed"
    );
    ensure!(
        matches!(feed.channel.as_str(), "stable" | "preview"),
        "unknown feed channel {}",
        feed.channel
    );
    ensure!(
        feed.channel == "stable" || local_preview || read_preview,
        "this is a preview feed; pass --local-preview to accept preview builds"
    );
    ensure!(!feed.releases.is_empty(), "update feed is empty");
    let mut targets = BTreeSet::new();
    let first = &feed.releases[0];
    for entry in &feed.releases {
        ensure!(
            matches!(
                entry.target.as_str(),
                "aarch64-apple-darwin"
                    | "x86_64-apple-darwin"
                    | "universal-apple-darwin"
                    | "aarch64-unknown-linux-gnu"
                    | "x86_64-unknown-linux-gnu"
                    | "x86_64-pc-windows-msvc"
            ),
            "unsupported feed target"
        );
        ensure!(targets.insert(&entry.target), "duplicate feed target");
        let parsed = parse_version(&entry.version)?;
        ensure!(
            feed.channel != "stable" || parsed.pre.is_empty(),
            "stable feed contains a prerelease"
        );
        ensure!(
            entry.version == first.version
                && entry.source_commit == first.source_commit
                && entry.state_schema == first.state_schema,
            "feed mixes versions, source or schemas"
        );
        ensure!(
            entry.source_commit.len() == 40
                && entry.source_commit.bytes().all(|b| b.is_ascii_hexdigit()),
            "feed source is not a commit SHA"
        );
        ensure!(entry.state_schema > 0, "feed state schema must be positive");
        let mac = entry.target.ends_with("apple-darwin");
        let windows = entry.target.ends_with("pc-windows-msvc");
        ensure!(
            !windows || feed.channel == "preview",
            "Windows packages are currently preview-only"
        );
        ensure!(
            if mac && feed.channel == "stable" {
                matches!(
                    (entry.signing.as_str(), entry.notarized),
                    ("ad-hoc", Some(false)) | ("developer-id", Some(true))
                )
            } else if mac {
                matches!(entry.signing.as_str(), "developer-id" | "local-preview")
            } else if windows {
                entry.signing == "unsigned-preview"
            } else {
                entry.signing == "checksum"
            },
            "unknown feed signing policy"
        );
    }
    let release = feed
        .releases
        .iter()
        .find(|r| r.target == target)
        .or_else(|| {
            target
                .ends_with("apple-darwin")
                .then(|| {
                    feed.releases
                        .iter()
                        .find(|r| r.target == "universal-apple-darwin")
                })
                .flatten()
        })
        .with_context(|| format!("the feed lists no release for {target}"))?
        .clone();
    ensure!(
        release.archive.sha256.len() == 64
            && release
                .archive
                .sha256
                .chars()
                .all(|c| c.is_ascii_hexdigit()),
        "feed archive checksum is not a SHA-256"
    );
    ensure!(
        release.archive.bytes > 0 && release.archive.bytes <= ARCHIVE_MAX_BYTES,
        "feed archive size {} is outside the download budget",
        release.archive.bytes
    );
    ensure!(
        release.archive.name == archive_name(&release.target),
        "feed names an unexpected archive {}",
        release.archive.name
    );
    ensure!(
        release.archive.url.starts_with("https://")
            || (local_preview && release.archive.url.starts_with("file://")),
        "feed archive URL must be https://"
    );
    Ok(release)
}

/// How many agents the daemon reports live, without starting a daemon that
/// is not running. `None` when nothing answered.
fn live_agents(socket: Option<PathBuf>) -> Option<usize> {
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        runtime.block_on(async {
            let client = crate::client::Client::new(socket).with_start_timeout(None);
            match client
                .call(&Request::List {
                    all: false,
                    project: None,
                    labels: BTreeMap::new(),
                })
                .await
            {
                Ok(Response::Agents { agents, .. }) => Some(
                    agents
                        .iter()
                        .filter(|a| {
                            a.status.is_live() && a.spec.runtime != agentdocker_core::HUMAN_RUNTIME
                        })
                        .count(),
                ),
                _ => None,
            }
        })
    })
    .join()
    .ok()
    .flatten()
}

/// The entry names an archive listing tool printed, one per line.
fn listing(argv: &[String]) -> Result<Vec<String>> {
    let output = command::run_with_env(
        Path::new("/"),
        argv,
        FETCH_TIMEOUT,
        &[("LC_ALL", Some(std::ffi::OsStr::new("C")))],
    )?;
    ensure!(
        output.success,
        "cannot list the archive: {}",
        output.text.trim()
    );
    Ok(output
        .stdout
        .lines()
        .map(str::to_owned)
        .filter(|l| !l.is_empty())
        .collect())
}

/// Refuse an entry path that could write outside the extraction directory or
/// outside the payload: absolute, empty, `..` or `.` components, or a top
/// level other than the payload (and, on macOS, ditto's `__MACOSX` sidecar).
fn audit_entry_name(name: &str, payload: &str) -> Result<()> {
    ensure!(!name.is_empty(), "archive has an unnamed entry");
    ensure!(
        !name.starts_with('/') && !name.contains('\\') && !name.contains('\0'),
        "archive entry {name:?} has an unsafe path"
    );
    for part in name.split('/') {
        ensure!(
            part != ".." && part != ".",
            "archive entry {name:?} escapes its directory"
        );
    }
    let top = name.split('/').next().unwrap_or("");
    ensure!(
        top == payload || (cfg!(target_os = "macos") && top == "__MACOSX"),
        "archive entry {name:?} is outside the {payload} payload"
    );
    Ok(())
}

/// A hard-link entry an archive may carry: its own name and the earlier
/// regular-file entry it names. The daemon is the CLI's own file under the
/// name `agentd`, so a tar of a payload stores it as a link to that file.
#[derive(Debug, PartialEq, Eq)]
struct HardLink {
    name: String,
    target: String,
}

/// Refuse link and special entries: a link written first could redirect a
/// later entry outside the destination. The one exception, where `links` is
/// true (a tar listing), is a hard link to a regular-file entry the archive
/// listed before it under another name: its own name and its target pass
/// [`audit_entry_name`] like every entry, and the target is extracted
/// before the link is made ([`materialize_links`]). A symbolic link, a hard
/// link to a name the archive has not listed yet, to a directory, a special
/// file or another link, to itself or out of the archive is refused, as is
/// an archive that lists one name twice. `names` and `long_lines` are the
/// same entries in the same order.
fn audit_entry_modes(
    names: &[String],
    long_lines: &[String],
    payload: &str,
    links: bool,
) -> Result<Vec<HardLink>> {
    let refuse = |line: &str| {
        anyhow::anyhow!(
            "archive contains a link, special file or unknown mode: {}",
            line.trim()
        )
    };
    ensure!(
        names.len() == long_lines.len(),
        "archive listing has ambiguous entries"
    );
    let mut regular = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut hard_links = Vec::new();
    for (name, line) in names.iter().zip(long_lines) {
        ensure!(seen.insert(name.as_str()), "archive lists {name:?} twice");
        match line.chars().next().unwrap_or('?') {
            '-' => {
                regular.insert(name.as_str());
            }
            'd' => {}
            'h' if links => {
                let marker = format!(" {name} link to ");
                let target = line
                    .find(&marker)
                    .map(|at| &line[at + marker.len()..])
                    .ok_or_else(|| refuse(line))?;
                audit_entry_name(target, payload).map_err(|_| refuse(line))?;
                if target == name || !regular.contains(target) {
                    return Err(refuse(line));
                }
                hard_links.push(HardLink {
                    name: name.clone(),
                    target: target.to_owned(),
                });
            }
            _ => return Err(refuse(line)),
        }
    }
    Ok(hard_links)
}

/// The most an archive's payload may expand to, a hard link counted as the
/// copy of its target it may become.
const EXPANDED_BYTES: u64 = 210 * 1024 * 1024;

/// What an audited archive will write: the hard links it carries, which
/// extraction makes itself, and the bytes of every other entry, which the
/// archive tool writes.
#[derive(Debug)]
struct Audit {
    links: Vec<HardLink>,
    written: u64,
}

/// Look inside the archive before anything is written from it.
fn audit_archive(archive: &Path, payload: &str) -> Result<Audit> {
    let path = archive.to_string_lossy().into_owned();
    let zip = cfg!(target_os = "macos");
    let (names, long) = if zip {
        (
            listing(&["/usr/bin/unzip".into(), "-Z1".into(), path.clone()])?,
            listing(&["/usr/bin/unzip".into(), "-Z".into(), path])?,
        )
    } else {
        (
            listing(&["tar".into(), "-tzf".into(), path.clone()])?,
            listing(&["tar".into(), "-tvzf".into(), path])?,
        )
    };
    audit_listing(&names, long, payload, zip)
}

/// [`audit_archive`]'s judgement of a listing: `names` one per entry, and
/// `long` the same entries with their modes and sizes, as `unzip -Z` lists a
/// ZIP (`zip`) or GNU `tar -tv` a tar. Every name is checked, every mode
/// ([`audit_entry_modes`]), and the expanded size against
/// [`EXPANDED_BYTES`]: each entry's size, and each hard link (listed with
/// none) at its target's, since a filesystem that cannot link gets a copy.
fn audit_listing(names: &[String], long: Vec<String>, payload: &str, zip: bool) -> Result<Audit> {
    ensure!(
        !names.is_empty() && names.len() <= 4096,
        "archive must contain 1 to 4096 entries"
    );
    for name in names {
        audit_entry_name(name, payload)?;
    }
    // Reject every entry with an unknown type; only known zipinfo headers and
    // the numeric summary are excluded. Counts must agree with the name list.
    let modes: Vec<String> = long
        .into_iter()
        .filter(|l| {
            !(zip
                && (l.starts_with("Archive: ")
                    || l.starts_with("Zip file size: ")
                    || l.as_bytes().first().is_some_and(u8::is_ascii_digit)))
        })
        .collect();
    ensure!(
        modes.len() == names.len(),
        "archive listing has ambiguous entries"
    );
    // A ZIP has no hard links: only a tar listing may name one.
    let links = audit_entry_modes(names, &modes, payload, !zip)?;
    let add = |bytes: u64, size: u64| -> Result<u64> {
        let bytes = bytes.checked_add(size).context("archive size overflow")?;
        ensure!(
            bytes <= EXPANDED_BYTES,
            "archive exceeds the expanded payload budget"
        );
        Ok(bytes)
    };
    let mut sizes = BTreeMap::new();
    let mut written = 0u64;
    for (name, line) in names.iter().zip(&modes) {
        // zipinfo: mode/version/host/size; GNU tar: mode/owner/size.
        let size = line
            .split_whitespace()
            .nth(if zip { 3 } else { 2 })
            .context("archive listing lacks an entry size")?
            .parse::<u64>()
            .context("archive listing has an invalid entry size")?;
        sizes.insert(name.as_str(), size);
        written = add(written, size)?;
    }
    let mut expanded = written;
    for link in &links {
        let size = sizes
            .get(link.target.as_str())
            .copied()
            .context("archive link names no listed entry")?;
        expanded = add(expanded, size)?;
    }
    Ok(Audit { links, written })
}

/// Make each audited hard link inside `destination`, after everything else
/// was extracted: a hard link to the regular file its target names there,
/// or a copy of it where the filesystem cannot link, the copies together
/// within `budget` bytes. The target must be a regular file inside
/// `destination`, reached through no symbolic link, and the link's own name
/// must be free.
fn materialize_links(destination: &Path, links: &[HardLink], budget: u64) -> Result<()> {
    materialize_links_with(destination, links, budget, |target, path| {
        std::fs::hard_link(target, path)
    })
}

/// [`materialize_links`], linking with `link`: a test makes it fail to take
/// the copy path.
fn materialize_links_with(
    destination: &Path,
    links: &[HardLink],
    budget: u64,
    link: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    let root = destination.canonicalize()?;
    let mut remaining = budget;
    for entry in links {
        let target = destination.join(&entry.target);
        let path = destination.join(&entry.name);
        let metadata = target.symlink_metadata().with_context(|| {
            format!(
                "archive link {} names {}, which it did not extract",
                entry.name, entry.target
            )
        })?;
        ensure!(
            metadata.is_file() && target.canonicalize()? == root.join(&entry.target),
            "archive link {} does not name a regular file inside the payload",
            entry.name
        );
        let parent = path.parent().context("archive link has no parent")?;
        ensure!(
            parent.canonicalize()?.starts_with(&root),
            "archive link {} is outside the payload",
            entry.name
        );
        match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => bail!("archive link {} names an existing file", entry.name),
        }
        if link(&target, &path).is_err() {
            remaining = remaining
                .checked_sub(metadata.len())
                .context("archive exceeds the expanded payload budget")?;
            std::fs::copy(&target, &path)?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn extract(archive: &Path, destination: &Path) -> Result<PathBuf> {
    super::windows_archive::extract(archive, destination)
}

#[cfg(not(windows))]
fn extract(archive: &Path, destination: &Path) -> Result<PathBuf> {
    let payload_name = if cfg!(target_os = "macos") {
        "AgentDocker.app"
    } else {
        "agentdocker-desktop"
    };
    let audit = audit_archive(archive, payload_name)?;
    let links = &audit.links;
    if destination.exists() {
        std::fs::remove_dir_all(destination)?;
    }
    dirs::ensure_private_dir(destination)?;
    let argv: Vec<String> = if cfg!(target_os = "macos") {
        vec![
            "/usr/bin/ditto".into(),
            "-x".into(),
            "-k".into(),
            archive.to_string_lossy().into_owned(),
            destination.to_string_lossy().into_owned(),
        ]
    } else {
        let mut argv: Vec<String> = vec![
            "tar".into(),
            "-xzf".into(),
            archive.to_string_lossy().into_owned(),
            "-C".into(),
            destination.to_string_lossy().into_owned(),
        ];
        // Hard links are made here, not by tar: each excluded by its exact
        // name, anchored and without wildcards.
        if !links.is_empty() {
            argv.extend(["--anchored".into(), "--no-wildcards".into()]);
            argv.extend(links.iter().map(|link| format!("--exclude={}", link.name)));
        }
        argv
    };
    let output = command::run(Path::new("/"), &argv, FETCH_TIMEOUT)?;
    ensure!(
        output.success,
        "cannot extract the update: {}",
        output.text.trim()
    );
    // What the audit allowed beyond what the archive tool wrote: no more
    // may be copied.
    materialize_links(
        destination,
        links,
        EXPANDED_BYTES.saturating_sub(audit.written),
    )?;
    let payload = destination.join(payload_name);
    ensure!(
        payload.symlink_metadata()?.is_dir(),
        "the archive does not contain the desktop payload"
    );
    Ok(payload)
}

pub fn run(layout: &Layout, active: Option<&Activation>, options: Options) -> Result<()> {
    run_with_home(layout, active, options, &dirs::home())
}

fn run_with_home(
    layout: &Layout,
    active: Option<&Activation>,
    options: Options,
    state_home: &Path,
) -> Result<()> {
    let target = host_target();
    let installed = active.map(|a| a.current.version.as_str());
    let running = env!("CARGO_PKG_VERSION");
    let baseline = installed.unwrap_or(running);
    // A prerelease was installed from the preview channel, so it keeps
    // looking there; a stable one looks there only when preview builds are
    // allowed. Either way the stable feed is read too: 0.2.0 supersedes
    // 0.2.0-beta.3, and a beta user is offered it.
    let feeds = feeds_for(options.feed.as_deref(), options.local_preview, baseline)?;
    // A check must leave no trace, so the feeds land in scratch; only a
    // download creates the private staging area beside the versions.
    let scratch = tempfile::tempdir()?;
    let mut found: Option<(Feed, FeedRelease, String)> = None;
    let mut unpublished = Vec::new();
    for (index, url) in feeds.iter().enumerate() {
        let feed_file = scratch.path().join(format!("updates-{index}.json"));
        if let Err(error) = fetch(url, &feed_file, FEED_MAX_BYTES, options.local_preview) {
            // A channel nothing has been published to yet is an answer, not
            // a failure; anything else (no network, a refused TLS
            // handshake, a malformed URL) is.
            if not_published(url, &error) {
                unpublished.push(url.clone());
                continue;
            }
            return Err(error).context("cannot fetch the update feed");
        }
        let feed: Feed = serde_json::from_slice(&std::fs::read(&feed_file)?)
            .context("the update feed is not valid JSON of the expected shape")?;
        // Reading a preview feed is always allowed here, so `select`'s channel
        // gate does not refuse it: a check has to be able to say a preview
        // exists. The consent to download one is checked below
        // (`preview_consent_required`), before anything is staged.
        // Older public feeds omit the still-preview Windows target. An
        // absent default channel is not an error that hides another channel.
        if cfg!(windows)
            && options.feed.is_none()
            && !feed.releases.iter().any(|entry| entry.target == target)
        {
            unpublished.push(url.clone());
            continue;
        }
        let release = select(&feed, target, options.local_preview, true)?;
        let newer = match &found {
            None => true,
            Some((_, best, _)) => {
                compare_versions(&release.version, &best.version)? == Ordering::Greater
            }
        };
        if newer {
            found = Some((feed, release, url.clone()));
        }
    }
    let Some((feed, release, feed_url)) = found else {
        let mut update = json!({
            "feeds": feeds,
            "unpublished": unpublished,
            "published": false,
            "installed_version": installed,
            "running_version": running,
            "update_available": false,
            "note": "No release has been published to these update channels yet.",
        });
        worded(&mut update, UpdateStep::Checked);
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"update": update}))?
        );
        return Ok(());
    };
    let update_available = compare_versions(&release.version, baseline)? == Ordering::Greater;
    // A prerelease installation already chose the preview channel: moving
    // it from one beta to the next needs no new consent. A stable one
    // needs --local-preview before a preview build is downloaded, and the
    // installer's acceptance of an ad-hoc signature follows the same
    // consent. file:// sources stay behind the explicit flag alone.
    let on_preview = !parse_version(baseline)?.pre.is_empty();
    let preview_consent = options.local_preview || (feed.channel == "preview" && on_preview);
    let preview_consent_required = feed.channel == "preview" && !preview_consent;
    let minimum_schema = super::required_state_schema(active, state_home)?;
    ensure!(
        !update_available || release.state_schema >= minimum_schema,
        "update uses an older state schema ({}) than required ({minimum_schema}); binary replacement cannot roll back the database",
        release.state_schema
    );
    let schema_change = release.state_schema > minimum_schema;
    let live = live_agents(options.socket.clone());
    let guidance = if cfg!(windows) {
        "activation affects the next launch; running sessions and daemon continue unchanged"
    } else {
        match live {
            Some(0) => {
                "no agents are live; applying asks the daemon to reload, and `agentdocker daemon restart` switches it otherwise"
            }
            Some(_) => {
                "agents are live; applying asks the daemon to reload underneath them, and a refusal leaves it serving until `agentdocker daemon restart`"
            }
            None => "no daemon answered; the next launch starts the installed version",
        }
    };
    let mut update = json!({
        "feed": feed_url,
        "unpublished": unpublished,
        "published": true,
        "channel": feed.channel,
        "policy": feed.policy,
        "target": target,
        "installed_version": installed,
        "running_version": running,
        "available": {
            "version": release.version,
            "source_commit": release.source_commit,
            "state_schema": release.state_schema,
            "signing": release.signing,
            "notarized": release.notarized.unwrap_or(false),
            "archive": release.archive,
        },
        "update_available": update_available,
        "preview_consent_required": update_available && preview_consent_required,
        "state_schema_change": schema_change,
        "live_agents": live,
        "daemon": guidance,
    });
    if options.check || !update_available {
        worded(&mut update, UpdateStep::Checked);
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"update": update}))?
        );
        return Ok(());
    }
    ensure!(
        !preview_consent_required,
        "{} is a preview build; pass --local-preview to download and install preview builds",
        release.version
    );
    let official = official_ad_hoc(&feed_url, &release);
    ensure!(
        release.signing != "ad-hoc" || options.local_preview || official,
        "an ad hoc Mac app outside the official stable feed requires --local-preview; nothing installed"
    );
    // Download once per version; a complete, matching archive is reused.
    layout.ensure_root()?;
    let staging = layout.root.join("downloads");
    dirs::ensure_private_dir(&staging)?;
    let version_dir = staging.join(parse_version(&release.version)?.to_string());
    dirs::ensure_private_dir(&version_dir)?;
    let archive = version_dir.join(&release.archive.name);
    if !release.archive.matches(&archive)? {
        let partial = version_dir.join(format!("{}.part", release.archive.name));
        let _ = std::fs::remove_file(&partial);
        fetch(
            &release.archive.url,
            &partial,
            release.archive.bytes,
            options.local_preview,
        )
        .context("cannot download the update archive")?;
        if !release.archive.matches(&partial)? {
            let _ = std::fs::remove_file(&partial);
            bail!(
                "downloaded archive does not match the feed (expected {} bytes, sha256 {}); nothing installed",
                release.archive.bytes,
                release.archive.sha256
            );
        }
        std::fs::rename(&partial, &archive)?;
    }
    // A cached or fresh archive has now matched both the size and the
    // digest in the feed. A custom feed cannot opt into the stable exception.
    let accept_ad_hoc =
        accepts_ad_hoc(options.local_preview, preview_consent, &release) || official;
    let expected_signing = (feed.channel == "stable" && release.target.ends_with("apple-darwin"))
        .then_some(release.signing.as_str());
    update["downloaded"] = json!(archive);
    let extracted = if cfg!(windows) {
        version_dir.join(format!("payload-{}", uuid::Uuid::new_v4()))
    } else {
        version_dir.join("payload")
    };
    // A payload that fails any check is not kept around: the next attempt
    // downloads and extracts afresh rather than trusting a rejected tree.
    let checked = (|| -> Result<(PathBuf, super::Release)> {
        let payload = extract(&archive, &extracted)?;
        // The installer has already refused links, special files, foreign
        // targets and bad signatures inside the payload; here the payload
        // must also be the very release the feed described, and never a
        // downgrade.
        // Use the same already-established preview consent for staging and
        // activation. Otherwise an installed ad-hoc preview is offered its
        // successor, then staging incorrectly asks Gatekeeper to assess it.
        let (source, candidate) = inspect_with_signing(&payload, accept_ad_hoc, expected_signing)?;
        ensure!(
            candidate.version == release.version
                && candidate.source_commit == release.source_commit
                && candidate.state_schema == release.state_schema
                && candidate.target == release.target,
            "the archive's payload does not match the feed entry (version, source, schema or target)"
        );
        ensure!(
            compare_versions(&candidate.version, baseline)? == Ordering::Greater,
            "the payload is not newer than what is installed; nothing installed"
        );
        Ok((source, candidate))
    })();
    let (source, candidate) = match checked {
        Ok(found) => found,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&extracted);
            let _ = std::fs::remove_file(&archive);
            return Err(error);
        }
    };
    let expect_current = Some(active.map_or("none", |a| a.current.id.as_str()).to_owned());
    let performed = perform(
        layout,
        Install {
            active: active.cloned(),
            source,
            candidate: candidate.clone(),
            preview: !options.apply,
            local_preview: accept_ad_hoc,
            expect_release: Some(candidate.id.clone()),
            expect_current,
            socket: options.socket.clone(),
        },
    );
    // perform copies into the immutable version store. Dispose of this owned
    // extraction after preview/apply, including errors; retain only the archive.
    #[cfg(windows)]
    let cleanup = std::fs::remove_dir_all(&extracted);
    let mut report = performed?;
    #[cfg(windows)]
    if let Err(error) = cleanup {
        // Activation may already be published. A scratch-file sharing violation
        // must not turn a completed update into a false installation failure.
        report["extraction_cleanup"] = json!({"path": extracted, "error": error.to_string()});
    }
    worded(
        &mut update,
        if options.apply {
            UpdateStep::Applied
        } else {
            UpdateStep::Previewed
        },
    );
    report["update"] = update;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// An update report's `update` object with its outcome word, `outcome`,
/// beside the keys it has. The word is computed from those keys
/// (`desktop_report::UpdateOutcome`) and from how far the command went, so
/// it cannot say something they do not.
fn worded(update: &mut serde_json::Value, step: UpdateStep) {
    let facts = UpdateFacts {
        published: update["published"] == true,
        available: update["update_available"] == true,
        consent_required: update["preview_consent_required"] == true,
        step,
    };
    update["outcome"] = json!(UpdateOutcome::of(facts));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each report an update prints carries its outcome word beside the
    /// keys it had, computed from them: the three shapes the command
    /// prints, with the keys each has.
    #[test]
    fn each_update_report_says_its_outcome_beside_its_keys() {
        let word = |mut update: Value, step| {
            let before = update.clone();
            worded(&mut update, step);
            let said = update["outcome"].as_str().unwrap().to_owned();
            update.as_object_mut().unwrap().remove("outcome");
            assert_eq!(update, before, "every other key is as it was");
            said
        };
        // Nothing published: the report has no `preview_consent_required`.
        assert_eq!(
            word(
                json!({"published": false, "update_available": false, "feeds": []}),
                UpdateStep::Checked
            ),
            "not_published"
        );
        let published = |available: bool, consent: bool| json!({"published": true, "update_available": available, "preview_consent_required": consent});
        assert_eq!(
            word(published(false, false), UpdateStep::Checked),
            "up_to_date"
        );
        assert_eq!(
            word(published(true, false), UpdateStep::Checked),
            "available"
        );
        assert_eq!(
            word(published(true, true), UpdateStep::Checked),
            "needs_consent"
        );
        assert_eq!(
            word(published(true, false), UpdateStep::Previewed),
            "previewed"
        );
        assert_eq!(word(published(true, false), UpdateStep::Applied), "applied");
    }

    #[test]
    fn windows_updates_require_preview_policy_and_the_exact_zip_name() {
        let target = "x86_64-pc-windows-msvc";
        let mut offered = feed("preview", target, "https://example.test/preview.zip");
        offered.releases[0].signing = "unsigned-preview".into();
        offered.releases[0].archive.name = format!("agentdocker-desktop-{target}.zip");
        assert_eq!(
            select(&offered, target, false, true).unwrap().target,
            target
        );
        assert!(accepts_ad_hoc(false, true, &offered.releases[0]));
        assert!(!accepts_ad_hoc(false, false, &offered.releases[0]));
        offered.channel = "stable".into();
        assert!(select(&offered, target, true, true).is_err());
        offered.channel = "preview".into();
        offered.releases[0].signing = "checksum".into();
        assert!(select(&offered, target, true, true).is_err());
        offered.releases[0].signing = "unsigned-preview".into();
        offered.releases[0].archive.name = format!("agentdocker-desktop-{target}.tar.gz");
        assert!(select(&offered, target, true, true).is_err());
    }

    fn feed(channel: &str, target: &str, url: &str) -> Feed {
        serde_json::from_value(json!({
            "format": 1, "product": "agentdocker", "channel": channel,
            "policy": {"download": "manual"},
            "releases": [{
                "target": target, "version": "0.2.0", "source_commit": "a".repeat(40),
                "state_schema": 10, "signing": if target.ends_with("apple-darwin") {"developer-id"} else {"checksum"}, "notarized": target.ends_with("apple-darwin"),
                "archive": {"name": format!("agentdocker-desktop-{target}.{}", if target.ends_with("apple-darwin") {"zip"} else {"tar.gz"}),
                            "sha256": "b".repeat(64), "bytes": 12_345_678, "url": url}
            }]
        }))
        .unwrap()
    }

    #[test]
    fn stable_mac_ad_hoc_consent_is_limited_to_the_official_archive() {
        let target = "aarch64-apple-darwin";
        let url = "https://github.com/brandopakel/AgentDocker/releases/download/v0.2.0/agentdocker-desktop-aarch64-apple-darwin.zip";
        let mut offered = feed("stable", target, url);
        let signed = select(&offered, target, false, false).unwrap();
        assert!(!official_ad_hoc(DEFAULT_FEED, &signed));
        offered.releases[0].signing = "ad-hoc".into();
        offered.releases[0].notarized = Some(false);
        let mut entry = select(&offered, target, false, false).unwrap();
        assert!(official_ad_hoc(DEFAULT_FEED, &entry));
        for other in [
            PREVIEW_FEED,
            "https://example.invalid/updates.json",
            "file:///updates.json",
        ] {
            assert!(!official_ad_hoc(other, &entry));
        }
        for other in [
            url.replace("0.2.0", "0.2.1"),
            url.replace("aarch64", "x86_64"),
            url.replace("github.com", "example.invalid"),
            "file:///app.zip".into(),
        ] {
            entry.archive.url = other;
            assert!(!official_ad_hoc(DEFAULT_FEED, &entry));
        }
        // A preview feed cannot opt in by using the stable label.
        offered.channel = "preview".into();
        assert!(select(&offered, target, true, true).is_err());
    }

    #[test]
    fn mac_archive_must_match_the_size_digest_and_signed_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("download.zip");
        let mut archive = feed("stable", "aarch64-apple-darwin", "https://example.invalid/")
            .releases
            .remove(0)
            .archive;
        std::fs::write(&path, b"archive").unwrap();
        archive.sha256 = file_sha256(&path).unwrap();
        assert!(!archive.matches(&path).unwrap());
        archive.bytes = 7;
        assert!(archive.matches(&path).unwrap());
        std::fs::write(&path, b"changed").unwrap();
        assert!(!archive.matches(&path).unwrap());

        // Check the label mismatch before any platform verifier is invoked.
        let app = tmp.path().join("payload");
        let resources = if cfg!(target_os = "macos") {
            app.join("Contents/Resources")
        } else {
            app.clone()
        };
        std::fs::create_dir_all(&resources).unwrap();
        for label in [Value::Null, json!("local-preview"), json!("developer-id")] {
            let metadata = json!({"format": 1, "product":"agentdocker", "signing":label});
            std::fs::write(resources.join("build.json"), metadata.to_string()).unwrap();
            let err = inspect_with_signing(&app, true, Some("ad-hoc")).unwrap_err();
            assert!(err.to_string().contains("signing policy"), "{err}");
        }
    }

    #[test]
    fn stable_mac_policy_rejects_missing_and_contradictory_signing_metadata() {
        let target = "x86_64-apple-darwin";
        let mut offered = feed("stable", target, "https://example.invalid/app.zip");
        for (label, notarized) in [
            ("local-preview", Some(false)),
            ("ad-hoc", Some(true)),
            ("ad-hoc", None),
            ("developer-id", Some(false)),
            ("developer-id", None),
            ("", Some(false)),
        ] {
            let entry = &mut offered.releases[0];
            entry.signing = label.into();
            entry.notarized = notarized;
            assert!(!official_ad_hoc(DEFAULT_FEED, entry));
            assert!(select(&offered, target, true, true).is_err());
        }
    }

    #[test]
    fn newer_feed_cannot_downgrade_schema_without_managed_activation() {
        let tmp = tempfile::tempdir().unwrap();
        let target = host_target();
        let feed = tmp.path().join("feed.json");
        let payload = tmp.path().join("missing-archive");
        // The offer must clear the version check before we can test the schema check.
        let running = Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
        let newer = Version::new(running.major, running.minor, running.patch + 1).to_string();
        std::fs::write(&feed, serde_json::to_vec(&json!({
            "format":1,"product":"agentdocker","channel":"preview", "policy":{"download":"manual"},
            "releases":[{"target":target,"version":newer,"source_commit":"a".repeat(40),
                "state_schema":agentd::STATE_SCHEMA_VERSION-1,"signing":if cfg!(target_os="macos"){"local-preview"}else{"checksum"},"notarized":false,
                "archive":{"name":format!("agentdocker-desktop-{target}.{}",if cfg!(target_os="macos"){"zip"}else{"tar.gz"}),"sha256":"b".repeat(64),"bytes":12,
                    "url":format!("file://{}",payload.display())}}]
        })).unwrap()).unwrap();
        let layout = Layout::new(tmp.path().join("uninstalled")).unwrap();
        let error = run_with_home(
            &layout,
            None,
            Options {
                feed: Some(format!("file://{}", feed.display())),
                check: false,
                apply: true,
                local_preview: true,
                socket: None,
            },
            &tmp.path().join("state"),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("older state schema"),
            "{error:#}"
        );
        assert!(
            !layout.prefix.exists(),
            "must refuse before creating installation or staging"
        );
        assert!(!payload.exists());
    }

    #[test]
    fn prereleases_follow_the_preview_channel_and_still_read_stable() {
        assert_eq!(
            feeds_for(None, false, "0.2.0").unwrap(),
            vec![DEFAULT_FEED.to_owned()]
        );
        assert_eq!(
            feeds_for(None, false, "0.2.0-beta.1").unwrap(),
            vec![DEFAULT_FEED.to_owned(), PREVIEW_FEED.to_owned()]
        );
        assert_eq!(
            feeds_for(None, true, "0.2.0").unwrap(),
            vec![DEFAULT_FEED.to_owned(), PREVIEW_FEED.to_owned()]
        );
        assert_eq!(
            feeds_for(Some("file:///x.json"), false, "0.2.0-beta.1").unwrap(),
            vec!["file:///x.json".to_owned()],
            "an explicit feed is the only feed"
        );
        // Reading a preview feed is how a check finds one; selecting it for
        // a download without consent is still refused.
        let target = host_target();
        let preview = feed("preview", target, "https://example.invalid/a.zip");
        assert!(select(&preview, target, false, true).is_ok());
        assert!(select(&preview, target, false, false).is_err());
    }

    #[test]
    fn staying_on_the_preview_channel_skips_gatekeeper_only_for_an_ad_hoc_build() {
        let target = host_target();
        let mut signed =
            feed("preview", target, "https://example.invalid/a.zip").releases[0].clone();
        signed.signing = "developer-id".into();
        let mut ad_hoc = signed.clone();
        ad_hoc.signing = "local-preview".into();
        assert!(
            !accepts_ad_hoc(false, true, &signed),
            "a signed preview is assessed"
        );
        assert!(accepts_ad_hoc(false, true, &ad_hoc));
        assert!(
            !accepts_ad_hoc(false, false, &ad_hoc),
            "no consent, no skip"
        );
        assert!(
            accepts_ad_hoc(true, false, &signed),
            "the explicit flag is broader"
        );
    }

    #[test]
    fn a_channel_with_nothing_published_is_an_answer_not_a_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("no-feed-here.json");
        let error = fetch(
            &format!("file://{}", missing.display()),
            &tmp.path().join("out.json"),
            FEED_MAX_BYTES,
            true,
        )
        .unwrap_err();
        assert!(
            not_published(&format!("file://{}", missing.display()), &error),
            "{error:#}"
        );
        assert!(not_published(
            "https://x",
            &anyhow::anyhow!(
                "download of https://x failed: curl: (56) The requested URL returned error: 404"
            )
        ));
        assert!(!not_published(
            "https://x",
            &anyhow::anyhow!(
                "download of https://x failed: curl: (6) Could not resolve host: github.com"
            )
        ));
        // No curl on this machine is an io NotFound too; for an https feed
        // it is a failure to fetch, not an empty channel.
        let no_curl = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound))
            .context("cannot run curl to fetch the update");
        assert!(!not_published("https://x", &no_curl));
        // The whole check reports it as unpublished and exits cleanly.
        let layout = Layout::new(tmp.path().join("uninstalled")).unwrap();
        run_with_home(
            &layout,
            None,
            Options {
                feed: Some(format!("file://{}", missing.display())),
                check: true,
                apply: false,
                local_preview: true,
                socket: None,
            },
            &tmp.path().join("state"),
        )
        .unwrap();
        assert!(!layout.prefix.exists(), "a check leaves no trace");
    }

    #[test]
    fn archive_entries_may_not_escape_or_link() {
        let payload = if cfg!(target_os = "macos") {
            "AgentDocker.app"
        } else {
            "agentdocker-desktop"
        };
        assert!(audit_entry_name(&format!("{payload}/Contents/MacOS/agentd"), payload).is_ok());
        assert!(audit_entry_name(&format!("{payload}/"), payload).is_ok());
        for bad in [
            "/etc/passwd",
            "../x",
            &format!("{payload}/../../x"),
            "other/thing",
            "",
            &format!("{payload}/./x"),
            "C:\\x",
        ] {
            assert!(audit_entry_name(bad, payload).is_err(), "{bad:?} accepted");
        }
        let names = |names: &[&str]| -> Vec<String> {
            names
                .iter()
                .map(|name| format!("{payload}/{name}"))
                .collect()
        };
        assert!(
            audit_entry_modes(
                &names(&["a", "d/"]),
                &[
                    format!("-rwxr-xr-x  3.0 unx 10 bx defN 26-Sep-10 12:00 {payload}/a"),
                    format!("drwxr-xr-x 0 u g 0 Sep 10 12:00 {payload}/d/"),
                ],
                payload,
                true
            )
            .unwrap()
            .is_empty()
        );
        for line in [
            format!("lrwxr-xr-x  3.0 unx 10 bx defN 26-Sep-10 12:00 {payload}/a -> /etc"),
            format!("crw-rw-rw- 0 root wheel 0 Sep 10 12:00 {payload}/a"),
        ] {
            assert!(audit_entry_modes(&names(&["a"]), &[line], payload, true).is_err());
        }
    }

    #[test]
    fn versions_compare_like_semantic_versions() {
        assert_eq!(
            compare_versions("0.2.0", "0.1.0").unwrap(),
            Ordering::Greater
        );
        assert_eq!(
            compare_versions("0.1.10", "0.1.9").unwrap(),
            Ordering::Greater
        );
        assert_eq!(
            compare_versions("1.0.0", "1.0.0+build.7").unwrap(),
            Ordering::Equal
        );
        assert_eq!(
            compare_versions("1.0.0-rc.1", "1.0.0").unwrap(),
            Ordering::Less
        );
        assert_eq!(
            compare_versions("1.0.0-rc.2", "1.0.0-rc.1").unwrap(),
            Ordering::Greater
        );
        assert_eq!(compare_versions("0.1.0", "0.1.0").unwrap(), Ordering::Equal);
        assert_eq!(
            compare_versions("1.0.0-rc.10", "1.0.0-rc.2").unwrap(),
            Ordering::Greater
        );
        assert_eq!(
            compare_versions("1.0.0-2", "1.0.0-alpha").unwrap(),
            Ordering::Less
        );
    }

    #[test]
    fn malformed_and_ambiguous_feed_entries_are_refused_before_staging() {
        let target = host_target();
        for version in [
            ".",
            "..",
            "1",
            "01.2.3",
            "1.2.3-01",
            "18446744073709551616.0.0",
        ] {
            let mut invalid = feed("stable", target, "https://example.invalid/a.zip");
            invalid.releases[0].version = version.into();
            assert!(
                select(&invalid, target, false, false).is_err(),
                "accepted version {version}"
            );
        }
        let mut duplicate = feed("stable", target, "https://example.invalid/a.zip");
        duplicate.releases.push(duplicate.releases[0].clone());
        assert!(select(&duplicate, target, false, false).is_err());
        for (source, schema) in [("invalid".into(), 10), ("a".repeat(40), 0)] {
            let mut invalid = feed("stable", target, "https://example.invalid/a.zip");
            invalid.releases[0].source_commit = source;
            invalid.releases[0].state_schema = schema;
            assert!(select(&invalid, target, false, false).is_err());
        }
    }

    /// An entry of a tar listing: its mode, its name, the name it links to.
    type Entry<'a> = (&'a str, &'a str, Option<&'a str>);

    /// A tar listing as GNU tar prints it: each entry's mode, owner, size,
    /// time and name, and for a hard link the name it links to.
    fn tar_listing(entries: &[Entry]) -> (Vec<String>, Vec<String>) {
        let names = entries
            .iter()
            .map(|(_, name, _)| (*name).to_owned())
            .collect();
        let lines = entries
            .iter()
            .map(|(mode, name, target)| match target {
                Some(target) => {
                    format!("{mode} runner/runner 0 2026-10-22 05:00 {name} link to {target}")
                }
                None => format!("{mode} runner/runner 7 2026-10-22 05:00 {name}"),
            })
            .collect();
        (names, lines)
    }

    /// The daemon is the CLI's own file, so a tar of a payload carries
    /// `agentd` as a hard link to `agentdocker`, or the other way round:
    /// accepted, and only that. Every other link, special file or unknown
    /// mode is refused with the same error as ever.
    #[test]
    fn only_a_hard_link_to_an_earlier_regular_entry_is_accepted() {
        let payload = "agentdocker-desktop";
        let dir = "drwxr-xr-x";
        let file = "-rwxr-xr-x";
        let link = "hrwxr-xr-x";
        let (names, lines) = tar_listing(&[
            (dir, "agentdocker-desktop/", None),
            (dir, "agentdocker-desktop/bin/", None),
            (file, "agentdocker-desktop/bin/agentd", None),
            (
                link,
                "agentdocker-desktop/bin/agentdocker",
                Some("agentdocker-desktop/bin/agentd"),
            ),
        ]);
        assert_eq!(
            audit_entry_modes(&names, &lines, payload, true).unwrap(),
            [HardLink {
                name: "agentdocker-desktop/bin/agentdocker".into(),
                target: "agentdocker-desktop/bin/agentd".into(),
            }]
        );
        // Not in a ZIP's listing, which has no hard links.
        assert!(audit_entry_modes(&names, &lines, payload, false).is_err());
        let refused: &[(&str, &[Entry])] = &[
            (
                "a symbolic link",
                &[("lrwxrwxrwx", "agentdocker-desktop/bin/agentd", None)],
            ),
            (
                "a link to a name not yet listed",
                &[
                    (
                        link,
                        "agentdocker-desktop/bin/agentdocker",
                        Some("agentdocker-desktop/bin/agentd"),
                    ),
                    (file, "agentdocker-desktop/bin/agentd", None),
                ],
            ),
            (
                "a link to a name the archive never lists",
                &[
                    (file, "agentdocker-desktop/bin/agentd", None),
                    (
                        link,
                        "agentdocker-desktop/bin/agentdocker",
                        Some("agentdocker-desktop/bin/other"),
                    ),
                ],
            ),
            (
                "a link out of the archive",
                &[
                    (file, "agentdocker-desktop/bin/agentd", None),
                    (
                        link,
                        "agentdocker-desktop/bin/agentdocker",
                        Some("/etc/passwd"),
                    ),
                ],
            ),
            (
                "a link out of the payload",
                &[
                    (file, "agentdocker-desktop/bin/agentd", None),
                    (
                        link,
                        "agentdocker-desktop/bin/agentdocker",
                        Some("agentdocker-desktop/../outside"),
                    ),
                ],
            ),
            (
                "a link to a directory",
                &[
                    (dir, "agentdocker-desktop/bin/", None),
                    (
                        link,
                        "agentdocker-desktop/bin/agentdocker",
                        Some("agentdocker-desktop/bin/"),
                    ),
                ],
            ),
            (
                "a link to a link",
                &[
                    (file, "agentdocker-desktop/bin/agentd", None),
                    (
                        link,
                        "agentdocker-desktop/bin/agentdocker",
                        Some("agentdocker-desktop/bin/agentd"),
                    ),
                    (
                        link,
                        "agentdocker-desktop/bin/third",
                        Some("agentdocker-desktop/bin/agentdocker"),
                    ),
                ],
            ),
            (
                "a link to itself",
                &[(
                    link,
                    "agentdocker-desktop/bin/agentd",
                    Some("agentdocker-desktop/bin/agentd"),
                )],
            ),
            (
                "a link to a special file",
                &[
                    ("crw-rw-rw-", "agentdocker-desktop/bin/agentd", None),
                    (
                        link,
                        "agentdocker-desktop/bin/agentdocker",
                        Some("agentdocker-desktop/bin/agentd"),
                    ),
                ],
            ),
            (
                "an unknown mode",
                &[("?rw-r--r--", "agentdocker-desktop/bin/agentd", None)],
            ),
        ];
        for (case, entries) in refused {
            let (names, lines) = tar_listing(entries);
            let error = audit_entry_modes(&names, &lines, payload, true).unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with("archive contains a link, special file or unknown mode"),
                "{case}: {error}"
            );
        }
        // One name listed twice could replace a link's target after it.
        let (names, lines) = tar_listing(&[
            (file, "agentdocker-desktop/bin/agentd", None),
            (
                link,
                "agentdocker-desktop/bin/agentdocker",
                Some("agentdocker-desktop/bin/agentd"),
            ),
            (file, "agentdocker-desktop/bin/agentd", None),
        ]);
        assert!(audit_entry_modes(&names, &lines, payload, true).is_err());
    }

    /// A link is made after extraction, as a hard link to the file its
    /// target names inside the destination; never to anything else, and
    /// never over a file already there.
    #[cfg(unix)]
    #[test]
    fn a_hard_link_is_made_only_to_an_extracted_regular_file_inside() {
        use agentdocker_host::program::same_file;
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("staged");
        let bin = destination.join("agentdocker-desktop/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("agentd"), "one program").unwrap();
        let link = |name: &str, target: &str| HardLink {
            name: format!("agentdocker-desktop/bin/{name}"),
            target: format!("agentdocker-desktop/bin/{target}"),
        };
        let budget = EXPANDED_BYTES;
        materialize_links(&destination, &[link("agentdocker", "agentd")], budget).unwrap();
        assert!(same_file(&bin.join("agentdocker"), &bin.join("agentd")));
        // Over an existing file, to nothing extracted, to a directory, or
        // through a symbolic link out of the destination: refused.
        assert!(materialize_links(&destination, &[link("agentdocker", "agentd")], budget).is_err());
        assert!(materialize_links(&destination, &[link("x", "missing")], budget).is_err());
        std::fs::create_dir(bin.join("dir")).unwrap();
        assert!(materialize_links(&destination, &[link("x", "dir")], budget).is_err());
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret"), "outside").unwrap();
        std::os::unix::fs::symlink(&outside, bin.join("escape")).unwrap();
        assert!(materialize_links(&destination, &[link("x", "escape/secret")], budget).is_err());
        std::os::unix::fs::symlink(outside.join("secret"), bin.join("alias")).unwrap();
        assert!(materialize_links(&destination, &[link("x", "alias")], budget).is_err());
        assert!(!bin.join("x").exists());
    }

    /// A hard link the archive lists with no size may become a copy of its
    /// target, so it counts as one: an archive of one file and many links
    /// to it that would expand past the budget is refused at the audit,
    /// before anything is written, with the same error as any other.
    #[test]
    fn hard_links_count_as_the_copies_they_may_become() {
        let payload = "agentdocker-desktop";
        let mib = 1024 * 1024;
        let listing = |links: usize| -> (Vec<String>, Vec<String>) {
            let mut names = vec![format!("{payload}/agentd")];
            let mut lines = vec![format!(
                "-rwxr-xr-x runner/runner {mib} 2026-10-22 05:00 {payload}/agentd"
            )];
            for index in 0..links {
                let name = format!("{payload}/link-{index}");
                lines.push(format!(
                    "hrwxr-xr-x runner/runner 0 2026-10-22 05:00 {name} link to {payload}/agentd"
                ));
                names.push(name);
            }
            (names, lines)
        };
        let (names, lines) = listing(100);
        let audit = audit_listing(&names, lines, payload, false).unwrap();
        assert_eq!((audit.links.len(), audit.written), (100, mib));
        // 1 MiB written, 256 MiB more as copies: past the 210 MiB budget.
        let (names, lines) = listing(256);
        let error = audit_listing(&names, lines, payload, false).unwrap_err();
        assert_eq!(
            error.to_string(),
            "archive exceeds the expanded payload budget"
        );
    }

    /// Where the filesystem cannot link, a link is a copy of its target,
    /// and the copies together stay within the budget extraction was given:
    /// the one that would pass it is refused and not written.
    #[cfg(unix)]
    #[test]
    fn a_link_that_cannot_be_made_is_a_copy_within_the_budget() {
        use agentdocker_host::program::same_file;
        let cannot = |_: &Path, _: &Path| Err(std::io::Error::other("no hard links here"));
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("staged");
        let bin = destination.join("agentdocker-desktop/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("agentd"), vec![7_u8; 1000]).unwrap();
        let link = |name: &str| HardLink {
            name: format!("agentdocker-desktop/bin/{name}"),
            target: "agentdocker-desktop/bin/agentd".into(),
        };
        materialize_links_with(
            &destination,
            &[link("agentdocker"), link("two")],
            2000,
            cannot,
        )
        .unwrap();
        for name in ["agentdocker", "two"] {
            assert_eq!(
                std::fs::read(bin.join(name)).unwrap(),
                std::fs::read(bin.join("agentd")).unwrap()
            );
            assert!(!same_file(&bin.join(name), &bin.join("agentd")));
        }
        let error =
            materialize_links_with(&destination, &[link("three"), link("four")], 1500, cannot)
                .unwrap_err();
        assert_eq!(
            error.to_string(),
            "archive exceeds the expanded payload budget"
        );
        assert!(bin.join("three").exists());
        assert!(
            !bin.join("four").exists(),
            "the copy past the budget was written"
        );
    }

    #[cfg(unix)]
    #[test]
    fn archive_audit_rejects_a_real_link_before_extraction() {
        let root = tempfile::tempdir().unwrap();
        let payload = if cfg!(target_os = "macos") {
            "AgentDocker.app"
        } else {
            "agentdocker-desktop"
        };
        let directory = root.path().join(payload);
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("regular"), b"fixture").unwrap();
        let make_archive = |name: &str| {
            let archive = root.path().join(name);
            let argv = if cfg!(target_os = "macos") {
                vec![
                    "/usr/bin/zip".into(),
                    "-qyr".into(),
                    archive.to_string_lossy().into_owned(),
                    payload.into(),
                ]
            } else {
                vec![
                    "tar".into(),
                    "-czf".into(),
                    archive.to_string_lossy().into_owned(),
                    payload.into(),
                ]
            };
            assert!(
                command::run(root.path(), &argv, Duration::from_secs(5))
                    .unwrap()
                    .success
            );
            archive
        };
        let good = make_archive("regular.zip");
        audit_archive(&good, payload).unwrap();
        std::os::unix::fs::symlink("../outside", directory.join("link")).unwrap();
        let linked = make_archive("symlink.zip");
        assert!(audit_archive(&linked, payload).is_err());
        assert!(!root.path().join("outside").exists());
    }

    /// A payload whose `agentd` is a hard link to `agentdocker` (as `cp -a`
    /// and `tar` keep it) is extracted with the two one file, and its
    /// release identity is the payload's.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_daemon_hard_linked_in_the_archive_extracts_as_one_file() {
        use agentdocker_host::program::same_file;
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let payload = root.path().join("agentdocker-desktop");
        let bin = payload.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("agentdocker"), "one program").unwrap();
        std::fs::set_permissions(
            bin.join("agentdocker"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::hard_link(bin.join("agentdocker"), bin.join("agentd")).unwrap();
        std::fs::write(payload.join("build.json"), "{}").unwrap();
        let archive = root.path().join("payload.tar.gz");
        let argv = [
            "tar".to_owned(),
            "-czf".to_owned(),
            archive.to_string_lossy().into_owned(),
            "agentdocker-desktop".to_owned(),
        ];
        assert!(
            command::run(root.path(), &argv, Duration::from_secs(5))
                .unwrap()
                .success
        );
        assert_eq!(
            audit_archive(&archive, "agentdocker-desktop")
                .unwrap()
                .links
                .len(),
            1
        );
        let extracted = extract(&archive, &root.path().join("staged")).unwrap();
        let staged = extracted.join("bin");
        assert!(same_file(
            &staged.join("agentd"),
            &staged.join("agentdocker")
        ));
        assert_eq!(
            super::super::tree_hash(&extracted).unwrap(),
            super::super::tree_hash(&payload).unwrap()
        );
    }

    /// A real archive of one file and enough hard links to it to pass the
    /// budget as copies is refused before the destination is made.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_archive_whose_links_would_expand_past_the_budget_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("agentdocker-desktop/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("agentd"), vec![7_u8; 1024 * 1024]).unwrap();
        for index in 0..256 {
            std::fs::hard_link(bin.join("agentd"), bin.join(format!("link-{index}"))).unwrap();
        }
        let archive = root.path().join("links.tar.gz");
        let argv = [
            "tar".to_owned(),
            "-czf".to_owned(),
            archive.to_string_lossy().into_owned(),
            "agentdocker-desktop".to_owned(),
        ];
        assert!(
            command::run(root.path(), &argv, Duration::from_secs(10))
                .unwrap()
                .success
        );
        let destination = root.path().join("staged");
        let error = extract(&archive, &destination).unwrap_err();
        assert_eq!(
            error.to_string(),
            "archive exceeds the expanded payload budget"
        );
        assert!(!destination.exists(), "nothing is written");
    }

    #[test]
    fn failed_fetch_removes_the_owned_partial_file() {
        let root = tempfile::tempdir().unwrap();
        let partial = root.path().join("update.part");
        std::fs::write(&partial, b"interrupted").unwrap();
        let source = format!("file://{}", root.path().join("missing").display());
        assert!(fetch(&source, &partial, 1024, true).is_err());
        assert!(!partial.exists());
    }

    #[test]
    fn the_feed_must_name_this_machine_or_a_universal_mac_build() {
        let host = host_target();
        let chosen = select(
            &feed("stable", host, "https://example.invalid/a.zip"),
            host,
            false,
            false,
        )
        .unwrap();
        assert_eq!(chosen.target, host);
        let other = if host.starts_with("aarch64") {
            "x86_64-apple-darwin"
        } else {
            "aarch64-apple-darwin"
        };
        assert!(
            select(
                &feed("stable", other, "https://example.invalid/a.zip"),
                host,
                false,
                false
            )
            .is_err()
        );
        if host.ends_with("apple-darwin") {
            let universal = select(
                &feed(
                    "stable",
                    "universal-apple-darwin",
                    "https://example.invalid/a.zip",
                ),
                host,
                false,
                false,
            )
            .unwrap();
            assert_eq!(universal.target, "universal-apple-darwin");
        }
    }

    #[test]
    fn preview_feeds_and_file_urls_need_an_explicit_local_preview() {
        let host = host_target();
        assert!(
            select(
                &feed("preview", host, "https://example.invalid/a.zip"),
                host,
                false,
                false
            )
            .is_err()
        );
        assert!(
            select(
                &feed("preview", host, "https://example.invalid/a.zip"),
                host,
                true,
                false
            )
            .is_ok()
        );
        assert!(
            select(
                &feed("stable", host, "file:///tmp/a.zip"),
                host,
                false,
                false
            )
            .is_err()
        );
        assert!(
            select(
                &feed("stable", host, "file:///tmp/a.zip"),
                host,
                true,
                false
            )
            .is_ok()
        );
        assert!(
            select(
                &feed("stable", host, "http://example.invalid/a.zip"),
                host,
                true,
                false
            )
            .is_err()
        );
        let dir = tempfile::tempdir().unwrap();
        assert!(fetch("file:///nonexistent", &dir.path().join("x"), 10, false).is_err());
        assert!(fetch("http://example.invalid/", &dir.path().join("x"), 10, true).is_err());
    }

    #[test]
    fn curl_is_pinned_to_https_with_bounded_size_and_time() {
        let argv = curl_argv(
            "https://example.invalid/updates.json",
            Path::new("/tmp/out"),
            4096,
        );
        let joined = argv.join(" ");
        for flag in [
            "--proto =https",
            "--proto-redir =https",
            "--tlsv1.2",
            "--max-filesize 4096",
            "--max-redirs 5",
            "--fail",
        ] {
            assert!(joined.contains(flag), "{flag} missing from {joined}");
        }
        assert_eq!(argv.last().unwrap(), "https://example.invalid/updates.json");
    }

    #[test]
    fn a_bad_checksum_or_oversized_archive_is_refused_before_any_download() {
        let host = host_target();
        let mut bad = feed("stable", host, "https://example.invalid/a.zip");
        bad.releases[0].archive.sha256 = "zz".repeat(32);
        assert!(select(&bad, host, false, false).is_err());
        let mut huge = feed("stable", host, "https://example.invalid/a.zip");
        huge.releases[0].archive.bytes = ARCHIVE_MAX_BYTES + 1;
        assert!(select(&huge, host, false, false).is_err());
        let mut renamed = feed("stable", host, "https://example.invalid/a.zip");
        renamed.releases[0].archive.name = "agentdocker.tar.gz".into();
        assert!(select(&renamed, host, false, false).is_err());
    }
}
