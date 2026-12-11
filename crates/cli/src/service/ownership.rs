//! Verify that a launchd plist or systemd user unit at one of AgentDocker's
//! service paths is an exact definition AgentDocker itself wrote (current or
//! earlier release) before replacing, stopping or deleting it.
//!
//! Recognition checks structure and re-renders the template using the *file's
//! own* parsed program path, home, socket and arguments — never against this
//! build's paths — and requires byte-for-byte equality with one of the emitted
//! templates. Any foreign, symlinked or hand-edited file is refused untouched.
#![cfg_attr(windows, allow(dead_code))]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

const MAX_DEFINITION_BYTES: u64 = 64 * 1024;

/// A verified AgentDocker service definition parsed from disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnedService {
    pub(crate) argv: Vec<String>,
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) home: PathBuf,
    pub(crate) tailscale_arg: Option<PathBuf>,
    pub(crate) connector: bool,
    pub(crate) legacy: bool,
}

/// Check an existing service definition file on disk before installing over it
/// or uninstalling it.
///
/// Returns `Ok(None)` when the path does not exist, `Ok(Some(owned))` when it
/// is a regular file matching an exact AgentDocker template for `connector`,
/// and an error (leaving the file untouched) when it is a symlink, directory,
/// unreadable, foreign or hand-edited.
pub(crate) fn verify_existing_file(
    path: &Path,
    macos: bool,
    connector: bool,
) -> Result<Option<OwnedService>> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot inspect {}", path.display()));
        }
        Ok(meta) => {
            ensure!(
                meta.file_type().is_file(),
                "{} is not a regular file; refused without changing it",
                path.display()
            );
        }
    }
    let file = agentdocker_host::files::open_regular(path)
        .with_context(|| format!("cannot open {} as a regular file", path.display()))?;
    ensure!(
        file.metadata()?.len() <= MAX_DEFINITION_BYTES,
        "{} is too large to be an AgentDocker service definition; refused without changing it",
        path.display()
    );
    let mut text = String::new();
    file.take(MAX_DEFINITION_BYTES + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("cannot read {}", path.display()))?;
    ensure!(
        text.len() as u64 <= MAX_DEFINITION_BYTES && !text.contains('\0'),
        "{} is not a valid AgentDocker service definition; refused without changing it",
        path.display()
    );
    verify_definition_text(&text, macos, connector).with_context(|| {
        format!(
            "{} is unrecognized or edited (not an unmodified AgentDocker {} service definition); nothing was changed",
            path.display(),
            if connector { "connector" } else { "daemon" }
        )
    }).map(Some)
}

/// Verify that `text` is byte-for-byte an exact AgentDocker service definition
/// emitted by this or an earlier release for the given platform and role.
///
/// Earlier forms covered (audited across git history):
/// - Daemon launchd plist (`dev.agentdocker.agentd.plist`): v1 XML template.
/// - Daemon systemd unit (`agentd.service`):
///   - current: `ExecStart=:<systemd::command>`, `Environment=RUST_LOG=info`;
///   - legacy (pre-literal): `ExecStart=<old_quote>` without `:`, charset `alnum | "/-._=:"`.
/// - Connector launchd plist (`dev.agentdocker.connector.plist`): v1 XML template.
/// - Connector systemd unit (`agentdocker-connector.service`):
///   - current: `ExecStart=:<systemd::command>`, `Environment=<systemd::quote(...)>`;
///   - legacy (pre-literal): `ExecStart=<old_quote>` without `:`, `Environment=KEY=<old_quote>`,
///     charset `alnum | "/-._=:@"` (preserving unquoted `@` in `--allow-from @<path>`).
pub(crate) fn verify_definition_text(
    text: &str,
    macos: bool,
    connector: bool,
) -> Result<OwnedService> {
    if macos {
        let (argv, environment) = parse_plist(text)?;
        let (expected, home, tailscale_arg) = render_expected(connector, &argv, &environment)?;
        ensure!(
            expected.plist == text,
            "launchd plist does not match template"
        );
        Ok(OwnedService {
            argv,
            environment,
            home,
            tailscale_arg,
            connector,
            legacy: false,
        })
    } else {
        let (argv, environment, literal_command) = parse_systemd(text)?;
        let (expected, home, tailscale_arg) = render_expected(connector, &argv, &environment)?;
        if literal_command {
            ensure!(
                expected.unit == text,
                "systemd unit does not match template"
            );
            Ok(OwnedService {
                argv,
                environment,
                home,
                tailscale_arg,
                connector,
                legacy: false,
            })
        } else {
            ensure!(
                expected.legacy_unit == text,
                "legacy systemd unit does not match earlier template"
            );
            Ok(OwnedService {
                argv,
                environment,
                home,
                tailscale_arg,
                connector,
                legacy: true,
            })
        }
    }
}

/// Atomically write a regular file in `path`'s parent directory, refusing to
/// overwrite a symlink or non-regular file.
pub(crate) fn write_atomic(path: &Path, contents: &str) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("cannot inspect {}", path.display()));
        }
        Ok(meta) => ensure!(
            meta.file_type().is_file(),
            "{} is not a regular file; refused",
            path.display()
        ),
    }
    let parent = path.parent().context("service definition has no parent")?;
    std::fs::create_dir_all(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(contents.as_bytes())?;
    staged.as_file().sync_all()?;
    staged
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

struct Rendered {
    plist: String,
    unit: String,
    legacy_unit: String,
}

fn program_basename(path: &str) -> Option<&str> {
    Path::new(path).file_name().and_then(|n| n.to_str())
}

fn render_expected(
    connector: bool,
    argv: &[String],
    environment: &BTreeMap<String, String>,
) -> Result<(Rendered, PathBuf, Option<PathBuf>)> {
    ensure!(!argv.is_empty(), "missing service command");
    if connector {
        ensure!(
            program_basename(&argv[0]) == Some("agentdocker"),
            "unexpected connector executable"
        );
        ensure!(
            argv.get(1).map(String::as_str) == Some("connector")
                && argv.get(2).map(String::as_str) == Some("serve"),
            "unexpected connector subcommand"
        );
        crate::connector::service::argument_resources(&argv[3..])?;
        ensure!(environment.len() == 2, "unexpected connector environment");
        let home = PathBuf::from(
            environment
                .get("AGENTDOCKER_HOME")
                .context("missing AGENTDOCKER_HOME")?,
        );
        ensure!(!home.as_os_str().is_empty(), "empty AGENTDOCKER_HOME");
        let path_val = environment.get("PATH").context("missing PATH")?;
        let path_dirs: Vec<PathBuf> = if path_val.is_empty() {
            Vec::new()
        } else {
            path_val.split(':').map(PathBuf::from).collect()
        };
        let tailscale_arg = argv[3..]
            .chunks_exact(2)
            .find_map(|pair| (pair[0] == "--tailscale").then(|| PathBuf::from(&pair[1])));
        let layout = crate::connector::service::Layout {
            agentdocker: argv[0].clone().into(),
            home: home.clone(),
            socket: None,
            user_home: PathBuf::from("/"),
            uid: 0,
            serve_args: argv[3..].to_vec(),
            path_dirs,
        };
        let plist = crate::connector::service::launchd_plist(&layout);
        let unit = crate::connector::service::systemd_unit(&layout);
        let legacy_unit = legacy_connector_unit(argv, &home, path_val);
        Ok((
            Rendered {
                plist,
                unit,
                legacy_unit,
            },
            home,
            tailscale_arg,
        ))
    } else {
        ensure!(
            program_basename(&argv[0]) == Some("agentd"),
            "unexpected daemon executable"
        );
        ensure!(
            (argv.len() == 3 || argv.len() == 5)
                && argv[1] == "--home"
                && !argv[2].is_empty()
                && (argv.len() == 3 || (argv[3] == "--socket" && !argv[4].is_empty())),
            "unexpected daemon command"
        );
        ensure!(
            environment == &BTreeMap::from([("RUST_LOG".to_owned(), "info".to_owned())]),
            "unexpected daemon environment"
        );
        let home = PathBuf::from(&argv[2]);
        let layout = crate::service::Layout {
            agentd: argv[0].clone().into(),
            home: home.clone(),
            socket: argv.get(4).map(PathBuf::from),
            user_home: PathBuf::from("/"),
            uid: 0,
        };
        let plist = crate::service::launchd_plist(&layout);
        let unit = crate::service::systemd_unit(&layout);
        let legacy_unit = legacy_daemon_unit(argv);
        Ok((
            Rendered {
                plist,
                unit,
                legacy_unit,
            },
            home,
            None,
        ))
    }
}

/// Earlier releases' pre-literal systemd quoting used by daemon units.
fn legacy_daemon_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "/-._=:".contains(c))
    {
        s.to_owned()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// Earlier releases' pre-literal systemd quoting used by connector units,
/// which left `@` unquoted (e.g. `--allow-from @/path`).
pub(crate) fn legacy_connector_quote(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "/-._=:@".contains(c))
    {
        s.to_owned()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

fn legacy_daemon_unit(argv: &[String]) -> String {
    let exec = argv
        .iter()
        .map(|s| legacy_daemon_quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "[Unit]\n\
         Description=AgentDocker daemon\n\
         Documentation=https://github.com/brandopakel/AgentDocker\n\
         \n\
         [Service]\n\
         ExecStart={exec}\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         Environment=RUST_LOG=info\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

fn legacy_connector_unit(argv: &[String], home: &Path, path_val: &str) -> String {
    let exec = argv
        .iter()
        .map(|s| legacy_connector_quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "[Unit]\n\
         Description=AgentDocker remote connector\n\
         Documentation=https://github.com/brandopakel/AgentDocker\n\
         \n\
         [Service]\n\
         ExecStart={exec}\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         Environment=AGENTDOCKER_HOME={}\n\
         Environment=PATH={}\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        legacy_connector_quote(&home.to_string_lossy()),
        legacy_connector_quote(path_val),
    )
}

fn unescape_xml(raw: &str) -> Result<String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        if let Some(after) = rest.strip_prefix("&amp;") {
            out.push('&');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&lt;") {
            out.push('<');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&gt;") {
            out.push('>');
            rest = after;
        } else {
            bail!("unsupported XML entity in plist");
        }
    }
    out.push_str(rest);
    Ok(out)
}

fn extract_tag<'a>(line: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    line.trim().strip_prefix(&open)?.strip_suffix(&close)
}

/// Extract `ProgramArguments` and `EnvironmentVariables` from our emitted XML
/// plist layout. The caller immediately verifies byte-for-byte template match,
/// so any extra, missing or reordered XML elements fail verification.
fn parse_plist(text: &str) -> Result<(Vec<String>, BTreeMap<String, String>)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut argv = Vec::new();
    let mut env = BTreeMap::new();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed == "<key>ProgramArguments</key>" {
            i += 1;
            ensure!(
                lines.get(i).map(|l| l.trim()) == Some("<array>"),
                "expected <array> after ProgramArguments"
            );
            i += 1;
            while i < lines.len() && lines[i].trim() != "</array>" {
                let raw = extract_tag(lines[i], "string")
                    .context("expected <string> in ProgramArguments")?;
                argv.push(unescape_xml(raw)?);
                i += 1;
            }
            ensure!(
                lines.get(i).map(|l| l.trim()) == Some("</array>"),
                "unclosed ProgramArguments array"
            );
        } else if trimmed == "<key>EnvironmentVariables</key>" {
            i += 1;
            ensure!(
                lines.get(i).map(|l| l.trim()) == Some("<dict>"),
                "expected <dict> after EnvironmentVariables"
            );
            i += 1;
            while i < lines.len() && lines[i].trim() != "</dict>" {
                let key = unescape_xml(
                    extract_tag(lines[i], "key")
                        .context("expected <key> in EnvironmentVariables")?,
                )?;
                i += 1;
                let value = unescape_xml(
                    lines
                        .get(i)
                        .and_then(|l| extract_tag(l, "string"))
                        .context("expected <string> in EnvironmentVariables")?,
                )?;
                ensure!(
                    env.insert(key, value).is_none(),
                    "duplicate key in EnvironmentVariables"
                );
                i += 1;
            }
            ensure!(
                lines.get(i).map(|l| l.trim()) == Some("</dict>"),
                "unclosed EnvironmentVariables dict"
            );
        }
        i += 1;
    }
    ensure!(!argv.is_empty(), "missing ProgramArguments in plist");
    Ok((argv, env))
}

fn parse_systemd(text: &str) -> Result<(Vec<String>, BTreeMap<String, String>, bool)> {
    let mut argv = None;
    let mut environment = BTreeMap::new();
    let mut literal_command = false;
    for line in text.lines() {
        if let Some(raw) = line.strip_prefix("ExecStart=") {
            ensure!(argv.is_none(), "multiple ExecStart lines");
            let mut words = parse_systemd_words(raw)?;
            if let Some(command) = words.first_mut()
                && command.starts_with(':')
            {
                command.remove(0);
                literal_command = true;
            }
            argv = Some(words);
        } else if let Some(raw) = line.strip_prefix("Environment=") {
            let words = parse_systemd_words(raw)?;
            ensure!(words.len() == 1, "multiple Environment assignments");
            let (key, value) = words[0]
                .split_once('=')
                .context("missing '=' in Environment")?;
            ensure!(
                environment
                    .insert(key.to_owned(), value.to_owned())
                    .is_none(),
                "duplicate Environment assignment"
            );
        }
    }
    Ok((
        argv.context("missing ExecStart")?,
        environment,
        literal_command,
    ))
}

fn parse_systemd_words(text: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut started = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            ' ' if !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            '\\' => {
                let escaped = match chars.next().context("truncated escape")? {
                    '\\' => '\\',
                    '"' => '"',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'x' => {
                        let a = chars
                            .next()
                            .and_then(|v| v.to_digit(16))
                            .context("bad hex escape")?;
                        let b = chars
                            .next()
                            .and_then(|v| v.to_digit(16))
                            .context("bad hex escape")?;
                        char::from_u32(a * 16 + b).context("invalid char escape")?
                    }
                    _ => bail!("unsupported escape"),
                };
                word.push(escaped);
                started = true;
            }
            '%' => {
                if chars.peek() == Some(&'%') {
                    chars.next();
                }
                word.push('%');
                started = true;
            }
            c => {
                ensure!(!c.is_control(), "unescaped control character");
                word.push(c);
                started = true;
            }
        }
    }
    ensure!(!quoted, "unclosed quote");
    if started {
        words.push(word);
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_all_six_emitted_templates_with_other_versions_and_homes() {
        // E2: every template names another release's path, home, socket and args.
        let daemon_other = crate::service::Layout {
            agentd: "/other/versions/deadbeef/Contents/MacOS/agentd".into(),
            home: "/alt/state home".into(),
            socket: Some("/tmp/ad-alt/agentd.sock".into()),
            user_home: "/unused".into(),
            uid: 0,
        };
        let d_plist = crate::service::launchd_plist(&daemon_other);
        let parsed = verify_definition_text(&d_plist, true, false).unwrap();
        assert_eq!(parsed.home, PathBuf::from("/alt/state home"));
        assert!(!parsed.legacy);

        let d_unit = crate::service::systemd_unit(&daemon_other);
        let parsed = verify_definition_text(&d_unit, false, false).unwrap();
        assert_eq!(
            parsed.argv[0],
            "/other/versions/deadbeef/Contents/MacOS/agentd"
        );
        assert!(!parsed.legacy);

        let d_legacy = legacy_daemon_unit(&[
            "/old/v0.1/bin/agentd".into(),
            "--home".into(),
            "/old/home with space".into(),
            "--socket".into(),
            "/tmp/old.sock".into(),
        ]);
        let parsed = verify_definition_text(&d_legacy, false, false).unwrap();
        assert!(parsed.legacy);
        assert_eq!(parsed.home, PathBuf::from("/old/home with space"));

        let conn_other = crate::connector::service::Layout {
            agentdocker: "/other/versions/cafebabe/bin/agentdocker".into(),
            home: "/alt/conn-home".into(),
            socket: None,
            user_home: "/unused".into(),
            uid: 0,
            serve_args: vec![
                "--tunnel".into(),
                "tailscale".into(),
                "--tailscale".into(),
                "/custom/bin/tailscale".into(),
                "--allow-from".into(),
                "@/etc/feeds/allow.json".into(),
            ],
            path_dirs: vec!["/custom/bin".into()],
        };
        let c_plist = crate::connector::service::launchd_plist(&conn_other);
        let parsed = verify_definition_text(&c_plist, true, true).unwrap();
        assert_eq!(parsed.home, PathBuf::from("/alt/conn-home"));
        assert_eq!(
            parsed.tailscale_arg,
            Some(PathBuf::from("/custom/bin/tailscale"))
        );
        assert!(!parsed.legacy);

        let c_unit = crate::connector::service::systemd_unit(&conn_other);
        let parsed = verify_definition_text(&c_unit, false, true).unwrap();
        assert_eq!(parsed.home, PathBuf::from("/alt/conn-home"));
        assert_eq!(
            parsed.tailscale_arg,
            Some(PathBuf::from("/custom/bin/tailscale"))
        );
        assert!(!parsed.legacy);

        // Legacy connector unit with `--allow-from @/path` unquoted as 8da5b9b2 wrote it.
        let c_legacy = legacy_connector_unit(
            &conn_other.argv(),
            &conn_other.home,
            "/custom/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
        );
        assert!(c_legacy.contains("--allow-from @/etc/feeds/allow.json"));
        let parsed = verify_definition_text(&c_legacy, false, true).unwrap();
        assert!(parsed.legacy);
        assert_eq!(
            parsed.tailscale_arg,
            Some(PathBuf::from("/custom/bin/tailscale"))
        );
    }

    #[test]
    fn refuses_hand_edited_foreign_cross_role_and_symlinked_service_files() {
        let daemon = crate::service::Layout {
            agentd: "/opt/agentd".into(),
            home: "/state".into(),
            socket: None,
            user_home: "/home".into(),
            uid: 0,
        };
        let d_plist = crate::service::launchd_plist(&daemon);
        let d_unit = crate::service::systemd_unit(&daemon);

        // Cross-role refusal (daemon file checked as connector).
        assert!(verify_definition_text(&d_plist, true, true).is_err());
        assert!(verify_definition_text(&d_unit, false, true).is_err());

        // Hand-edited plists and units are refused.
        assert!(verify_definition_text(&d_plist.replace("info", "debug"), true, false).is_err());
        assert!(
            verify_definition_text(&(d_plist.clone() + "<!-- user comment -->\n"), true, false)
                .is_err()
        );
        assert!(
            verify_definition_text(
                &d_unit.replace("RestartSec=2", "RestartSec=5"),
                false,
                false
            )
            .is_err()
        );
        assert!(verify_definition_text(&(d_unit.clone() + "User=custom\n"), false, false).is_err());
        assert!(verify_definition_text("not a unit at all", false, false).is_err());

        // Foreign file and symlink on disk are refused by verify_existing_file.
        let tmp = tempfile::tempdir().unwrap();
        let foreign = tmp.path().join("dev.agentdocker.agentd.plist");
        std::fs::write(&foreign, "<plist>someone else</plist>").unwrap();
        assert!(verify_existing_file(&foreign, true, false).is_err());

        #[cfg(unix)]
        {
            let valid = tmp.path().join("valid.plist");
            std::fs::write(&valid, &d_plist).unwrap();
            let link = tmp.path().join("link.plist");
            std::os::unix::fs::symlink(&valid, &link).unwrap();
            assert!(verify_existing_file(&link, true, false).is_err());
            assert!(verify_existing_file(&valid, true, false).unwrap().is_some());
            assert!(
                verify_existing_file(&tmp.path().join("absent.plist"), true, false)
                    .unwrap()
                    .is_none()
            );
        }
    }
}
