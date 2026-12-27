//! Recognise a bounded subset of the local shell, without running it.
//! shlex decodes POSIX words. Split control operators separately because
//! the same punctuation inside a regexp or sed script is just data.

type Pipeline = Vec<Vec<String>>;

pub(super) fn unconditional(command: &str) -> Vec<Pipeline> {
    if command.len() > 64 * 1024 || command.contains('\0') {
        return Vec::new();
    }
    // Some Codex versions include their launch wrapper. Only unwrap a
    // single, literal script. A nested shell stays opaque.
    if let Some(script) = command
        .trim()
        .strip_prefix("bash -lc ")
        .or_else(|| command.trim().strip_prefix("/bin/bash -lc "))
        && script.starts_with('\'')
        && script.len() >= 2
        && script.ends_with('\'')
        && let Some(words) = shlex::split(script)
        && let [inner] = words.as_slice()
        && !script[1..script.len() - 1].contains('\'')
    {
        return pipelines(inner).unwrap_or_default();
    }
    pipelines(command).unwrap_or_default()
}

fn changes_shell(words: &[String]) -> bool {
    let Some((word, args)) = words.split_first() else {
        return false;
    };
    // A lookup cannot run a builtin. In contrast, command cd changes
    // where the following relative paths point.
    if word == "command"
        && args
            .first()
            .is_some_and(|flag| matches!(flag.as_str(), "-v" | "-V"))
    {
        return false;
    }
    let word = word.as_str();
    // A leading redirection can hide a builtin such as cd.
    word.starts_with(['<', '>'])
        || word.contains('=')
        || (word.starts_with(|c: char| c.is_ascii_digit()) && word.contains(['<', '>']))
        || matches!(
            word,
            "." | "source"
                | "cd"
                | "pushd"
                | "popd"
                | "export"
                | "declare"
                | "unset"
                | "readonly"
                | "typeset"
                | "local"
                | "alias"
                | "unalias"
                | "set"
                | "shopt"
                | "setopt"
                | "exec"
                | "trap"
                | "function"
                | "if"
                | "for"
                | "while"
                | "case"
                | "until"
                | "select"
                | "return"
                | "exit"
                | "break"
                | "continue"
                | "eval"
                | "{"
                | "}"
                | "!"
                | "[["
                | "coproc"
                | "command"
                | "builtin"
                | "time"
        )
}

fn pipelines(command: &str) -> Option<Vec<Pipeline>> {
    let bytes = command.as_bytes();
    let mut result = Vec::new();
    let mut pipeline = Vec::new();
    let mut conditional = false;
    let mut opaque = false;
    let mut start = 0;
    let mut i = 0;
    let mut heredoc = None;
    let mut stderr = None;
    while i <= bytes.len() {
        let b = bytes.get(i).copied().unwrap_or(b'\n');
        let boundary = i == start || bytes[i - 1].is_ascii_whitespace();
        match b {
            b'\'' | b'"' | b'`' | b'(' => {
                if b == b'(' && bytes.get(i + 1) == Some(&b'(') {
                    return None;
                }
                let end = quoted(bytes, i, 0)?;
                if b == b'(' && !boundary && !matches!(bytes[i - 1], b'$' | b'<' | b'>') {
                    return None; // function definitions and extended syntax
                }
                opaque |= b == b'('
                    || b == b'`'
                    || (b == b'"'
                        && bytes[i + 1..end - 1]
                            .iter()
                            .any(|c| matches!(c, b'$' | b'`')));
                i = end;
                continue;
            }
            b'\\' => {
                if bytes.get(i + 1) == Some(&b'\n') {
                    return None;
                }
                i += 2;
                continue;
            }
            b'#' if boundary => {
                i += bytes[i..]
                    .iter()
                    .position(|&c| c == b'\n')
                    .unwrap_or(bytes.len() - i);
                continue;
            }
            b'2' if boundary
                && (command[i..].starts_with("2>/dev/null")
                    || command[i..].starts_with("2>&1")) =>
            {
                let end = i + if command[i..].starts_with("2>&1") {
                    4
                } else {
                    11
                };
                if bytes
                    .get(end)
                    .is_some_and(|c| !c.is_ascii_whitespace() && !b";|&".contains(c))
                {
                    return None;
                }
                if command[start..i].trim().is_empty() || stderr.replace(i).is_some() {
                    return None;
                }
                i = end;
                continue;
            }
            b'<' if bytes.get(i + 1) == Some(&b'<') => {
                // Never interpret a here-document body as shell commands.
                // Accept only one simple delimiter, on its own at line end.
                let rest = command[i + 2..].split_once('\n')?.0.trim();
                let delimiter = shlex::split(rest)?;
                if delimiter.len() != 1
                    || delimiter[0].is_empty()
                    || !delimiter[0]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    return None;
                }
                heredoc = delimiter.into_iter().next();
                opaque = true;
            }
            b'{' | b'}'
                if boundary
                    && bytes
                        .get(i + 1)
                        .is_none_or(|c| c.is_ascii_whitespace() || *c == b';') =>
            {
                return None;
            }
            b'$' | b'*' | b'?' | b'[' | b'~' | b'{' | b'}' | b'<' | b'>' => opaque = true,
            b')' => return None,
            b';' | b'\n' | b'&' | b'|' => {
                let end = stderr.take().unwrap_or(i);
                if end < i && !matches!(command[end..i].trim_end(), "2>&1" | "2>/dev/null") {
                    opaque = true;
                }
                let words = shlex::split(&command[start..end])?;
                if changes_shell(&words) {
                    return None;
                }
                if !words.is_empty() {
                    pipeline.push(words);
                } else if b != b'\n' || !pipeline.is_empty() || conditional {
                    return None;
                }
                let chain = matches!(b, b'&' | b'|') && bytes.get(i + 1) == Some(&b);
                if b == b'&' && !chain {
                    return None;
                }
                if b != b'|' || chain {
                    if !conditional && !opaque && !pipeline.is_empty() {
                        result.push(std::mem::take(&mut pipeline));
                    }
                    pipeline.clear();
                    conditional = chain;
                    opaque = false;
                }
                if chain {
                    i += 1;
                }
                if let Some(label) = heredoc.take() {
                    if b != b'\n' {
                        return None;
                    }
                    i += 1 + command
                        .get(i + 1..)?
                        .split_inclusive('\n')
                        .take_while(|s| s.trim_end_matches('\n') != label)
                        .map(str::len)
                        .sum::<usize>();
                    i += label.len();
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    Some(result)
}

// Skip a quoted region or a subshell as a unit. Never descend into it
// looking for reads. Stop on malformed or deeply nested input.
fn quoted(bytes: &[u8], start: usize, depth: u8) -> Option<usize> {
    if depth >= 12 {
        return None;
    }
    let open = bytes[start];
    let close = if open == b'(' { b')' } else { open };
    let mut i = start + 1;
    while let Some(&b) = bytes.get(i) {
        if b == close {
            return Some(i + 1);
        }
        if open != b'\'' && b == b'\\' {
            i += 2;
            continue;
        }
        if (open == b'(' && matches!(b, b'\'' | b'"' | b'(' | b'`'))
            || (open == b'"' && (b == b'`' || (b == b'(' && bytes[i - 1] == b'$')))
        {
            i = quoted(bytes, i, depth + 1)?;
        } else {
            i += 1;
        }
    }
    None
}
