//! The guide's tool and command lists, checked against the code.
//!
//! `docs/GUIDE.md` and `docs/REMOTE-CONNECTOR.md` name the MCP tools and
//! the commands by hand. These tests read those documents and compare the
//! names with what the binary offers: the tool definitions the MCP server
//! serves, the tools every agent keeps and the remote connector's set, and
//! the clap command tree. A name in the code that the guide lacks, or a
//! name in the guide the code does not have, fails the test by name.
//!
//! The parsers are tolerant on purpose: they read backticked names in the
//! sections named here and nothing else, so prose around the lists can
//! change freely. The guide's tools are its name lists, the paragraphs
//! made only of backticked names and middle dots; a paragraph of prose
//! between them may name a tool's arguments or result fields without
//! being read as a list. Commands are compared at the first level only — a row
//! `channel prune --before <seconds>` documents `channel`, and a later
//! alternative in the same row (`connector serve` / `status` / …) is
//! accepted when it is a subcommand of the row's command or a command of
//! its own. Nested subcommands' flags are not checked.

use std::collections::BTreeSet;

use clap::CommandFactory;

use crate::mcp::{REMOTE_TOOLS, tool_names};

const GUIDE_RAW: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/GUIDE.md"));
const REMOTE_CONNECTOR_RAW: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/REMOTE-CONNECTOR.md"
));

/// A document as the parsers read it: one line ending. A checkout with
/// `core.autocrlf` keeps CRLF in the file `include_str!` embeds, and the
/// section and paragraph lookups below are written for LF.
fn load(raw: &str) -> String {
    raw.replace("\r\n", "\n")
}

fn guide() -> String {
    load(GUIDE_RAW)
}

fn remote_connector() -> String {
    load(REMOTE_CONNECTOR_RAW)
}

/// The body of one `## heading` section: the lines after the heading up to
/// the next `## ` heading. Panics when the heading is missing, since a
/// renamed section would otherwise pass as an empty one.
fn section<'a>(doc: &'a str, heading: &str) -> &'a str {
    let start = doc
        .find(&format!("\n{heading}\n"))
        .unwrap_or_else(|| panic!("no `{heading}` section"))
        + 1
        + heading.len();
    let rest = &doc[start..];
    let end = rest.find("\n## ").unwrap_or(rest.len());
    &rest[..end]
}

/// Every `` `name` `` in the text whose content is one lower-case
/// identifier: a tool name, never a command line with spaces or flags.
fn identifiers(text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('`') else { break };
        let name = &after[..close];
        if !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            found.insert(name.to_owned());
        }
        rest = &after[close + 1..];
    }
    found
}

/// Whether a paragraph is a list of names: backticked identifiers
/// separated by middle dots and nothing else.
fn is_name_list(paragraph: &str) -> bool {
    let mut names = 0;
    for word in paragraph.split_whitespace() {
        if word == "·" {
            continue;
        }
        let Some(name) = word.strip_prefix('`').and_then(|w| w.strip_suffix('`')) else {
            return false;
        };
        if identifiers(&format!("`{name}`")).is_empty() {
            return false;
        }
        names += 1;
    }
    names > 0
}

/// Blank-line delimited paragraphs of a section.
fn paragraphs(text: &str) -> Vec<String> {
    text.split("\n\n")
        .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|p| !p.is_empty())
        .collect()
}

/// The one paragraph containing `marker`.
fn paragraph_with<'a>(paragraphs: &'a [String], marker: &str) -> &'a str {
    let hits: Vec<&String> = paragraphs.iter().filter(|p| p.contains(marker)).collect();
    assert_eq!(
        hits.len(),
        1,
        "expected one paragraph containing {marker:?}, found {}",
        hits.len()
    );
    hits[0]
}

/// Build the clap command tree and hand it to `f` on a thread with room
/// for it: the tree is built on the stack, and the test runner's default
/// thread overflows under it.
fn with_cli<T: Send + 'static>(f: impl FnOnce(&clap::Command) -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || f(&crate::Cli::command()))
        .expect("spawn")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|&n| n.to_owned()).collect()
}

fn assert_same(what: &str, documented: &BTreeSet<String>, in_code: &BTreeSet<String>) {
    let missing: Vec<&String> = in_code.difference(documented).collect();
    let extra: Vec<&String> = documented.difference(in_code).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "{what}: the document lacks {missing:?}; the document names {extra:?} that the code does not have"
    );
}

/// The guide's `## MCP tools` section lists every tool the MCP server
/// defines, and nothing else: its name lists are read, the prose between
/// them (which names arguments and result fields) is not.
#[test]
fn the_guide_names_every_mcp_tool_and_no_other() {
    let guide = guide();
    let documented: BTreeSet<String> = paragraphs(section(&guide, "## MCP tools"))
        .iter()
        .filter(|p| is_name_list(p))
        .flat_map(|p| identifiers(p))
        .collect();
    let in_code: BTreeSet<String> = tool_names().into_iter().collect();
    assert_same("docs/GUIDE.md `## MCP tools`", &documented, &in_code);
}

/// The guide's "which every agent keeps" paragraph names `ALWAYS_TOOLS`.
#[test]
fn the_guide_names_the_tools_every_agent_keeps() {
    let guide = guide();
    let paragraphs = paragraphs(section(&guide, "## MCP tools"));
    let keeps = paragraph_with(&paragraphs, "which every agent keeps");
    // The paragraph opens with `roles set <role> --tools …`, which has
    // spaces and is not an identifier; the identifiers are the tools.
    let documented = identifiers(keeps);
    assert_same(
        "docs/GUIDE.md, the paragraph on the tools every agent keeps",
        &documented,
        &set(agentdocker_core::role::ALWAYS_TOOLS),
    );
}

/// The guide's remote-connector paragraph names only tools the connector
/// serves. It says "the messaging tools" for the rest, so it is a subset
/// check; the connector document carries the exact list.
#[test]
fn the_guide_connector_paragraph_names_only_remote_tools() {
    let guide = guide();
    let paragraphs = paragraphs(section(&guide, "## MCP tools"));
    let paragraph = paragraph_with(&paragraphs, "remote connector");
    let documented = identifiers(paragraph);
    let remote = set(REMOTE_TOOLS);
    let extra: Vec<&String> = documented.difference(&remote).collect();
    assert!(
        extra.is_empty(),
        "docs/GUIDE.md names {extra:?} as remote-connector tools; REMOTE_TOOLS does not have them"
    );
}

/// The connector document's `## Tools` section lists `REMOTE_TOOLS`
/// exactly before "Everything else", and between that and "is refused"
/// names only real tools the connector refuses; the prose after the
/// refusal sentence is not read.
#[test]
fn the_connector_document_lists_the_remote_tools_exactly() {
    let connector = remote_connector();
    let paragraphs = paragraphs(section(&connector, "## Tools"));
    let paragraph = paragraph_with(&paragraphs, "Everything else");
    let (served, rest) = paragraph.split_once("Everything else").unwrap();
    let refused = rest
        .split_once("is refused")
        .map_or(rest, |(refused, _)| refused);
    assert_same(
        "docs/REMOTE-CONNECTOR.md `## Tools`",
        &identifiers(served),
        &set(REMOTE_TOOLS),
    );
    let all_tools: BTreeSet<String> = tool_names().into_iter().collect();
    for name in identifiers(refused) {
        assert!(
            all_tools.contains(&name),
            "docs/REMOTE-CONNECTOR.md says the connector refuses `{name}`, which is not a tool"
        );
        assert!(
            !REMOTE_TOOLS.contains(&name.as_str()),
            "docs/REMOTE-CONNECTOR.md says the connector refuses `{name}`, which REMOTE_TOOLS serves"
        );
    }
}

/// The first backticked span of a `## Command reference` table cell, as the
/// command words it documents: `` `channel prune --before <seconds>` ``
/// gives `["channel", "prune", "--before", "<seconds>"]`.
fn backticked_words(cell: &str) -> Option<Vec<&str>> {
    let open = cell.find('`')?;
    let after = &cell[open + 1..];
    let close = after.find('`')?;
    Some(after[..close].split_whitespace().collect())
}

/// The command names the guide's `## Command reference` tables document:
/// per row, the first alternative's first word, together with any later
/// alternative (`a` / `b`) whose first word is a command of its own. A
/// later alternative that is a subcommand of the row's command (`connector
/// serve` / `status`) documents that subcommand and is checked to exist;
/// one that is neither fails.
fn documented_commands(guide: &str, cli: &clap::Command) -> BTreeSet<String> {
    let reference = section(guide, "## Command reference");
    // The environment tables follow the commands in the same section.
    let commands = reference
        .split("### Environment")
        .next()
        .expect("split yields at least one piece");
    let top: BTreeSet<&str> = cli.get_subcommands().map(clap::Command::get_name).collect();
    let mut documented = BTreeSet::new();
    for line in commands.lines() {
        let Some(row) = line.strip_prefix("| `") else {
            continue;
        };
        let Some(cell) = row.split(" | ").next() else {
            continue;
        };
        let cell = format!("`{cell}");
        let mut alternatives = cell.split(" / ");
        let first = alternatives
            .next()
            .and_then(backticked_words)
            .and_then(|words| words.first().copied())
            .unwrap_or_else(|| panic!("no command in row {line:?}"));
        documented.insert(first.to_owned());
        let row_command = cli
            .get_subcommands()
            .find(|c| c.get_name() == first || c.get_all_aliases().any(|a| a == first));
        for alternative in alternatives {
            let Some(words) = backticked_words(alternative) else {
                continue;
            };
            let Some(&word) = words.first() else { continue };
            if top.contains(word) {
                documented.insert(word.to_owned());
                continue;
            }
            let is_subcommand = row_command.is_some_and(|c| {
                c.get_subcommands()
                    .any(|s| s.get_name() == word || s.get_all_aliases().any(|a| a == word))
            });
            assert!(
                is_subcommand,
                "docs/GUIDE.md row {line:?} names `{word}`, which is neither a command nor a subcommand of `{first}`"
            );
        }
    }
    documented
}

/// Every visible clap command has a row in the guide's command reference,
/// and every row names a command that exists (hidden ones included: the
/// guide documents them and a bullet says they are hidden).
#[test]
fn the_guide_documents_every_visible_command_and_no_other() {
    with_cli(|cli| {
        let documented = documented_commands(&guide(), cli);
        let existing: BTreeSet<String> = cli
            .get_subcommands()
            .flat_map(|c| {
                std::iter::once(c.get_name().to_owned())
                    .chain(c.get_all_aliases().map(str::to_owned))
            })
            .collect();
        let visible: BTreeSet<String> = cli
            .get_subcommands()
            .filter(|c| !c.is_hide_set() && c.get_name() != "help")
            .map(|c| c.get_name().to_owned())
            .collect();
        let undocumented: Vec<&String> = visible.difference(&documented).collect();
        let phantom: Vec<&String> = documented.difference(&existing).collect();
        assert!(
            undocumented.is_empty() && phantom.is_empty(),
            "docs/GUIDE.md `## Command reference`: no row for the visible commands {undocumented:?}; rows for {phantom:?}, which are not commands"
        );
    });
}

/// Hidden commands whose CLI surface is currently gated off and absent from
/// `docs/GUIDE.md` (neither in `## Command reference` nor in the working
/// hidden-command bullet). Checked below to stay hidden, undocumented, and
/// refused so no exemption can outlive its gate.
const GATED_HIDDEN: &[&str] = &["team"];

fn hidden_bullet_names(guide: &str) -> BTreeSet<String> {
    let bullet = guide
        .lines()
        .skip_while(|l| !l.contains("lists the commands a person types"))
        .take_while(|l| !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        !bullet.is_empty(),
        "docs/GUIDE.md lacks the bullet on hidden commands"
    );
    let mut named = BTreeSet::new();
    let mut rest = bullet.as_str();
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('`') else { break };
        named.insert(after[..close].to_owned());
        rest = &after[close + 1..];
    }
    named
}

/// The hidden commands the guide's bullet names are hidden in the parser,
/// and every working hidden command is named there (the `codex-*` controllers
/// as a group; gated commands in `GATED_HIDDEN` are checked separately).
#[test]
fn the_guide_bullet_names_the_hidden_commands() {
    with_cli(|cli| {
        let named = hidden_bullet_names(&guide());
        let hidden: BTreeSet<String> = cli
            .get_subcommands()
            .filter(|c| c.is_hide_set())
            .map(|c| c.get_name().to_owned())
            .collect();
        let visible_but_named: Vec<&String> = named
            .iter()
            .filter(|n| !n.starts_with("agentdocker") && !hidden.contains(*n) && *n != "codex-*")
            .collect();
        let hidden_unnamed: Vec<&String> = hidden
            .iter()
            .filter(|h| {
                !named.contains(*h)
                    && !(h.starts_with("codex-") && named.contains("codex-*"))
                    && !GATED_HIDDEN.contains(&h.as_str())
            })
            .collect();
        assert!(
            visible_but_named.is_empty() && hidden_unnamed.is_empty(),
            "docs/GUIDE.md's hidden-command bullet names {visible_but_named:?}, which are not hidden; the hidden commands {hidden_unnamed:?} are not named"
        );
    });
}

/// Every command listed in `GATED_HIDDEN` must stay hidden in clap, absent from
/// both `docs/GUIDE.md`'s command reference and its working-hidden bullet, and
/// refused at runtime so the exemption cannot outlive the gate.
#[test]
fn gated_hidden_commands_are_hidden_undocumented_and_refused() {
    with_cli(|cli| {
        let guide = guide();
        let documented = documented_commands(&guide, cli);
        let bullet_named = hidden_bullet_names(&guide);
        for &name in GATED_HIDDEN {
            let sub = cli
                .find_subcommand(name)
                .unwrap_or_else(|| panic!("GATED_HIDDEN names `{name}`, which does not exist"));
            assert!(
                sub.is_hide_set(),
                "GATED_HIDDEN command `{name}` is no longer hidden in clap; remove it from GATED_HIDDEN"
            );
            assert!(
                !documented.contains(name),
                "GATED_HIDDEN command `{name}` is documented in docs/GUIDE.md `## Command reference`"
            );
            assert!(
                !bullet_named.contains(name),
                "GATED_HIDDEN command `{name}` is listed in docs/GUIDE.md's working hidden-command bullet"
            );
            match name {
                "team" => {
                    let err = crate::crew::refuse_gated()
                        .expect_err("gated `team` command must return an error")
                        .to_string();
                    assert!(
                        err.contains("Agentfile.toml") && err.contains("agentdocker up"),
                        "gated `team` refusal must point to Agentfile.toml and `agentdocker up`: {err}"
                    );
                }
                other => panic!("GATED_HIDDEN entry `{other}` needs a refusal check here"),
            }
        }
    });
}

/// A CRLF copy of the guide, as an `autocrlf` checkout embeds it, parses
/// to the same sections, paragraphs, names and command rows as the LF
/// one, so the comparisons above do not depend on the checkout's line
/// endings.
#[test]
fn a_crlf_checkout_parses_the_same_as_an_lf_one() {
    let lf = guide();
    let crlf_raw = lf.replace('\n', "\r\n");
    assert!(crlf_raw.contains("\r\n"), "the fixture carries CRLF");
    let crlf = load(&crlf_raw);
    assert_eq!(crlf, lf);
    for heading in ["## MCP tools", "## Command reference"] {
        assert_eq!(section(&crlf, heading), section(&lf, heading), "{heading}");
        assert_eq!(
            paragraphs(section(&crlf, heading)),
            paragraphs(section(&lf, heading)),
            "{heading}"
        );
        assert_eq!(
            identifiers(section(&crlf, heading)),
            identifiers(section(&lf, heading)),
            "{heading}"
        );
    }
    with_cli(move |cli| {
        assert_eq!(
            documented_commands(&crlf, cli),
            documented_commands(&lf, cli)
        );
    });
    let connector = remote_connector();
    let connector_crlf = load(&connector.replace('\n', "\r\n"));
    assert_eq!(
        paragraphs(section(&connector_crlf, "## Tools")),
        paragraphs(section(&connector, "## Tools"))
    );
}

/// The `agentdocker …` lines of the `sh` blocks under one heading of the
/// guide, each split as a shell would split it: a line ending in a
/// backslash is joined to the next, a trailing ` # …` comment is dropped,
/// and a `<placeholder>` is one word.
fn recipe_lines(doc: &str, heading: &str) -> Vec<Vec<String>> {
    let start = doc
        .find(heading)
        .unwrap_or_else(|| panic!("the guide has no section `{heading}`"));
    let rest = &doc[start + heading.len()..];
    let end = rest.find("\n### ").unwrap_or(rest.len());
    let (mut lines, mut pending, mut in_block) = (Vec::new(), String::new(), false);
    for line in rest[..end].lines() {
        let line = line.trim();
        if line.starts_with("```") {
            in_block = !in_block && line == "```sh";
            continue;
        }
        if !in_block {
            continue;
        }
        let body = line.split(" # ").next().unwrap_or(line).trim();
        if let Some(body) = body.strip_suffix('\\') {
            pending.push_str(body);
            pending.push(' ');
            continue;
        }
        pending.push_str(body);
        let command = std::mem::take(&mut pending);
        if command.starts_with("agentdocker ") {
            let command = command.replace(['<', '>'], "");
            lines.push(shlex::split(&command).expect("a recipe line splits as a shell splits it"));
        }
    }
    lines
}

/// The two recipes that were wrong, held to the commands as they parse:
/// `run --as`, `integrate --source`, `checkpoint --next-steps` with no
/// key, `handoff --to` and `resume --accept` were each a line a person
/// would copy and have refused.
#[test]
fn the_guides_checkout_and_handoff_recipes_are_commands_that_parse() {
    let guide = guide();
    let mut recipes = Vec::new();
    for (heading, min_lines) in [
        ("### Let an agent work in its own checkout", 6),
        ("### Hand work from one agent to the next", 2),
    ] {
        let lines = recipe_lines(&guide, heading);
        assert!(lines.len() >= min_lines, "{heading}: {lines:?}");
        recipes.extend(lines);
    }
    with_cli(move |cli| {
        for words in recipes {
            if let Err(error) = cli.clone().try_get_matches_from(&words) {
                panic!("the guide's `{}` does not parse: {error}", words.join(" "));
            }
        }
    });
}

/// A hint the CLI prints is a command it has.
#[test]
fn the_merge_hint_is_a_command_that_parses() {
    let hint = crate::format::merge_hint("agent-1", "0123abc");
    assert!(hint.starts_with("agentdocker merge-branch "), "{hint}");
    let words: Vec<String> = hint.split_whitespace().map(str::to_owned).collect();
    with_cli(move |cli| {
        cli.clone()
            .try_get_matches_from(&words)
            .unwrap_or_else(|error| panic!("`{}` does not parse: {error}", words.join(" ")));
    });
}
