//! Files a local Codex tool is about to show. Observing replaces a read
//! mark, so an argument that merely mentions a file must never count.
use std::path::{Path, PathBuf};

mod shell;

const MAX_FILES: usize = 16;

pub(super) fn paths(
    root: &Path,
    cwd: &Path,
    tool: &str,
    input: &serde_json::Value,
) -> Vec<PathBuf> {
    if !root.is_absolute() || !cwd.is_absolute() {
        return Vec::new();
    }
    let mut found = Vec::new();
    // Bound filesystem work even for repeated operands or failed lookups.
    let mut probes = MAX_FILES * 4;
    let mut add = |names: &[String], search: bool| {
        // Stage the entire invocation before accepting any of its paths.
        let mut files = Vec::new();
        for name in names {
            if probes == 0 || found.len() == MAX_FILES {
                return;
            }
            probes -= 1;
            if name.is_empty() || name == "-" {
                return;
            }
            let Ok(path) = cwd.join(name).canonicalize() else {
                return;
            };
            if !path.starts_with(root) {
                return;
            }
            if search && path.is_dir() {
                continue;
            }
            if !path.is_file() {
                return;
            }
            if !found.contains(&path) && !files.contains(&path) {
                if found.len() + files.len() == MAX_FILES {
                    return;
                }
                files.push(path);
            }
        }
        found.extend(files);
    };
    match tool {
        "view_image" => {
            if let Some(path) = input["path"].as_str() {
                add(&[path.to_owned()], false);
            }
        }
        "Bash" => {
            if let Some(command) = input["command"].as_str() {
                for pipeline in shell::unconditional(command) {
                    // A downstream reader with its own file operands can
                    // ignore stdin. Only keep a chain of display filters.
                    let Some((first, filters)) = pipeline.split_first() else {
                        continue;
                    };
                    if filters
                        .iter()
                        .all(|stage| operands(stage, true).is_some_and(|args| args.is_empty()))
                        && let Some(names) = operands(first, false)
                    {
                        add(names, matches!(first[0].as_str(), "rg" | "grep"));
                    }
                }
            }
        }
        _ => {}
    }
    found
}

fn positive(value: &str) -> bool {
    value.bytes().all(|b| b.is_ascii_digit()) && value.parse::<usize>().is_ok_and(|n| n > 0)
}

fn prints(script: &str) -> bool {
    let address = |s: &str| s == "$" || positive(s);
    script.split(';').all(|line| {
        let Some(range) = line.trim().strip_suffix('p') else {
            return false;
        };
        match range.split_once(',') {
            Some((a, b)) => address(a) && address(b),
            None => address(range),
        }
    })
}

fn cut_range(value: &str) -> bool {
    value.split(',').all(|v| match v.split_once('-') {
        Some(("", b)) => positive(b),
        Some((a, "")) => positive(a),
        Some((a, b)) => {
            positive(a) && positive(b) && a.parse::<usize>().ok() <= b.parse::<usize>().ok()
        }
        None => positive(v),
    })
}

/// Only the literal file operands of familiar display forms. An unknown
/// option might consume the next word, suppress output or even change files.
fn operands(words: &[String], filter: bool) -> Option<&[String]> {
    let (tool, mut args) = words.split_first()?;
    let tool = tool.as_str();
    let search = matches!(tool, "rg" | "grep");
    let mut pattern = false;
    let mut range = None;
    let mut delimiter = false;
    if tool == "sed" {
        let [flag, script, rest @ ..] = args else {
            return None;
        };
        if flag != "-n" || !prints(script) {
            return None;
        }
        args = rest;
    } else if !(matches!(tool, "cat" | "nl" | "head" | "tail" | "rg" | "grep")
        || filter && tool == "cut")
    {
        return None;
    }
    while let Some((word, rest)) = args.split_first() {
        let Some(option) = word.strip_prefix('-') else {
            break;
        };
        args = rest;
        if option == "-" {
            break;
        }
        if option.is_empty() {
            return None;
        }
        let flags = |known: &str| option.chars().all(|c| known.contains(c));
        let mut value = || {
            let (v, remaining) = args.split_first()?;
            args = remaining;
            Some(v.as_str())
        };
        match tool {
            "cat" if flags("benstuvET") => {}
            "nl" if matches!(option, "ba" | "bt") => {}
            "nl" if option == "b" && matches!(value()?, "a" | "t") => {}
            "head" | "tail" if positive(option) => {}
            "head" | "tail" if option.starts_with(['n', 'c']) => {
                let n = if option.len() == 1 {
                    value()?
                } else {
                    &option[1..]
                };
                if !positive(n) {
                    return None;
                }
            }
            "rg" | "grep" if matches!(option, "e" | "-regexp") => {
                value()?;
                pattern = true;
            }
            "rg" | "grep" if option.starts_with("-regexp=") || option.starts_with('e') => {
                pattern = true
            }
            "rg" | "grep" if option.starts_with(['A', 'B', 'C']) => {
                let n = if option.len() == 1 {
                    value()?
                } else {
                    &option[1..]
                };
                n.parse::<usize>().ok()?;
            }
            "rg" | "grep"
                if matches!(option, "-line-number" | "-ignore-case" | "-fixed-strings") => {}
            "grep" if flags("niFEGHhvoawx") => {}
            "rg" if flags("niFHvowxasSI") => {}
            "cut" if option.starts_with(['c', 'b', 'f', 'd']) => {
                let v = if option.len() == 1 {
                    value()?
                } else {
                    &option[1..]
                };
                if option.starts_with('d') {
                    if delimiter || v.len() != 1 {
                        return None;
                    }
                    delimiter = true;
                } else {
                    if range.is_some() || !cut_range(v) {
                        return None;
                    }
                    range = Some(option.as_bytes()[0]);
                }
            }
            _ => return None,
        }
    }
    if tool == "cut" && (range.is_none() || (delimiter && range != Some(b'f'))) {
        return None;
    }
    if search && !pattern {
        args = args.get(1..)?;
    }
    (!args.iter().any(|path| path.starts_with('-'))).then_some(args)
}
