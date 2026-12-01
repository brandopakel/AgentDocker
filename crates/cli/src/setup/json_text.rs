//! Taking members and elements out of a JSON document's text and leaving
//! every other byte where it was: the key order, the indentation, the
//! line ends and the spacing the tool or the person wrote it with.
//!
//! A removal knows the value it wants the file to hold. Writing that
//! value out again would hold it, in our serializer's order and
//! indentation rather than the file's own. So the text is cut instead:
//! the document is read into spans, and each object member or array
//! element the wanted value no longer has is left out, with the comma and
//! the white space that led up to it. The result is read back and must be
//! exactly the wanted value, or there is none and the caller writes the
//! value out as before. Text that is not plain JSON (a comment, a
//! trailing comma) has no result either.

use serde_json::Value;

/// `text` with whatever `wanted` lacks cut out of it, when `wanted` is
/// what `text` holds less some members and elements; `None` when it is
/// not, or when `text` is not plain JSON.
pub(super) fn reduced(text: &str, wanted: &Value) -> Option<String> {
    let mut scan = Scan {
        bytes: text.as_bytes(),
        at: 0,
    };
    scan.space();
    let root = scan.value(0)?;
    scan.space();
    if scan.at != text.len() {
        return None;
    }
    let body = render(text, &root, wanted)?;
    let result = format!("{}{}{}", &text[..root.start], body, &text[root.end..]);
    (serde_json::from_str::<Value>(&result).ok()? == *wanted).then_some(result)
}

/// One value in the text, with where it starts and ends.
struct Node {
    start: usize,
    end: usize,
    kind: Kind,
}

enum Kind {
    Scalar,
    /// Each member with its key and where the key starts: a member runs
    /// from there to its value's end.
    Object(Vec<(String, usize, Node)>),
    Array(Vec<Node>),
}

/// Nesting deeper than any configuration file is not followed.
const DEPTH: usize = 128;

struct Scan<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Scan<'_> {
    fn space(&mut self) {
        while matches!(self.bytes.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    /// A string, from its opening quote past its closing one.
    fn string(&mut self) -> Option<()> {
        if self.bytes.get(self.at) != Some(&b'"') {
            return None;
        }
        self.at += 1;
        loop {
            match self.bytes.get(self.at)? {
                b'"' => {
                    self.at += 1;
                    return Some(());
                }
                b'\\' => self.at += 2,
                _ => self.at += 1,
            }
        }
    }

    fn value(&mut self, depth: usize) -> Option<Node> {
        if depth > DEPTH {
            return None;
        }
        let start = self.at;
        let kind = match self.bytes.get(self.at)? {
            b'{' => {
                self.at += 1;
                let mut members = Vec::new();
                loop {
                    self.space();
                    if members.is_empty() && self.bytes.get(self.at) == Some(&b'}') {
                        break;
                    }
                    let key_start = self.at;
                    self.string()?;
                    let key: String =
                        serde_json::from_slice(&self.bytes[key_start..self.at]).ok()?;
                    self.space();
                    if self.bytes.get(self.at) != Some(&b':') {
                        return None;
                    }
                    self.at += 1;
                    self.space();
                    let value = self.value(depth + 1)?;
                    members.push((key, key_start, value));
                    self.space();
                    match self.bytes.get(self.at)? {
                        b',' => self.at += 1,
                        b'}' => break,
                        _ => return None,
                    }
                }
                self.at += 1;
                Kind::Object(members)
            }
            b'[' => {
                self.at += 1;
                let mut elements = Vec::new();
                loop {
                    self.space();
                    if elements.is_empty() && self.bytes.get(self.at) == Some(&b']') {
                        break;
                    }
                    elements.push(self.value(depth + 1)?);
                    self.space();
                    match self.bytes.get(self.at)? {
                        b',' => self.at += 1,
                        b']' => break,
                        _ => return None,
                    }
                }
                self.at += 1;
                Kind::Array(elements)
            }
            b'"' => {
                self.string()?;
                Kind::Scalar
            }
            _ => {
                while !matches!(
                    self.bytes.get(self.at),
                    None | Some(b',' | b']' | b'}' | b' ' | b'\t' | b'\n' | b'\r')
                ) {
                    self.at += 1;
                }
                if self.at == start {
                    return None;
                }
                Kind::Scalar
            }
        };
        Some(Node {
            start,
            end: self.at,
            kind,
        })
    }
}

/// The text of `node` holding `wanted`: its own bytes where they already
/// do, and otherwise the same container with the members or elements
/// `wanted` lacks left out. `None` when no leaving-out gets there.
fn render(text: &str, node: &Node, wanted: &Value) -> Option<String> {
    let own = &text[node.start..node.end];
    match (&node.kind, wanted) {
        (Kind::Object(members), Value::Object(wanted)) => {
            let mut kept = Vec::new();
            for (index, (key, start, value)) in members.iter().enumerate() {
                if let Some(wanted) = wanted.get(key) {
                    let held = render(text, value, wanted)?;
                    kept.push((index, format!("{}{held}", &text[*start..value.start])));
                }
            }
            // Every key that is wanted is one the text has, once.
            let spans: Vec<(usize, usize)> = members
                .iter()
                .map(|(_, start, value)| (*start, value.end))
                .collect();
            (kept.len() == wanted.len()).then(|| rebuilt(text, node, &spans, &kept))
        }
        (Kind::Array(elements), Value::Array(wanted)) => {
            let mut kept = Vec::new();
            for (index, element) in elements.iter().enumerate() {
                // An element stays when it can hold the next wanted one;
                // otherwise it is one the removal took.
                if let Some(held) = wanted
                    .get(kept.len())
                    .and_then(|wanted| render(text, element, wanted))
                {
                    kept.push((index, held));
                }
            }
            let spans: Vec<(usize, usize)> = elements
                .iter()
                .map(|element| (element.start, element.end))
                .collect();
            (kept.len() == wanted.len()).then(|| rebuilt(text, node, &spans, &kept))
        }
        (Kind::Scalar, wanted) => {
            (serde_json::from_str::<Value>(own).ok()? == *wanted).then(|| own.to_owned())
        }
        _ => None,
    }
}

/// A container's text with only the `kept` items of those at `spans`:
/// each kept item behind the comma and white space that led up to it in
/// the text, the first behind what led up to the first, and the
/// container's own closing as it was. One left with nothing closes at
/// once.
fn rebuilt(text: &str, node: &Node, spans: &[(usize, usize)], kept: &[(usize, String)]) -> String {
    let (Some(first), Some(last)) = (spans.first(), spans.last()) else {
        return text[node.start..node.end].to_owned();
    };
    if kept.is_empty() {
        return format!(
            "{}{}",
            &text[node.start..node.start + 1],
            &text[node.end - 1..node.end]
        );
    }
    let mut out = text[node.start..first.0].to_owned();
    for (place, (index, item)) in kept.iter().enumerate() {
        if place > 0 {
            out.push_str(&text[spans[index - 1].1..spans[*index].0]);
        }
        out.push_str(item);
    }
    out.push_str(&text[last.1..node.end]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cut(text: &str, take: impl Fn(&mut Value)) -> Option<String> {
        let mut wanted: Value = serde_json::from_str(text).unwrap();
        take(&mut wanted);
        reduced(text, &wanted)
    }

    /// A member goes with the comma that led up to it or followed it, and
    /// every other byte stays: the order of the keys, tabs, a value on
    /// one line, the missing last newline.
    #[test]
    fn a_member_is_cut_and_every_other_byte_stays() {
        let text = "{\n\t\"z\": 1,\n\t\"mcpServers\": {\n\t\t\"notes\": {\"command\": \"n\"},\n\t\t\"agentdocker\": {\"command\": \"a\", \"args\": [\"mcp\"]}\n\t},\n\t\"a\": [1,  2]\n}";
        assert_eq!(
            cut(text, |v| {
                v["mcpServers"]
                    .as_object_mut()
                    .unwrap()
                    .remove("agentdocker");
            })
            .unwrap(),
            "{\n\t\"z\": 1,\n\t\"mcpServers\": {\n\t\t\"notes\": {\"command\": \"n\"}\n\t},\n\t\"a\": [1,  2]\n}"
        );
        // The first of several, the only one, and one in the middle.
        let text = "{ \"agentdocker\": {}, \"b\": 2, \"c\": 3 }\n";
        assert_eq!(
            cut(text, |v| {
                v.as_object_mut().unwrap().remove("agentdocker");
            })
            .unwrap(),
            "{ \"b\": 2, \"c\": 3 }\n"
        );
        assert_eq!(
            cut(text, |v| {
                v.as_object_mut().unwrap().remove("b");
            })
            .unwrap(),
            "{ \"agentdocker\": {}, \"c\": 3 }\n"
        );
        assert_eq!(
            cut("{\n  \"only\": {\"x\": [\"}\", \"\\\"\"]}\n}\n", |v| {
                v.as_object_mut().unwrap().remove("only");
            })
            .unwrap(),
            "{}\n"
        );
    }

    /// Hooks are elements of arrays inside arrays: ours goes from a
    /// group, a group left empty goes, and what is not ours keeps its
    /// own line.
    #[test]
    fn an_element_is_cut_from_an_array_and_an_emptied_one_from_its_own() {
        let text = "{\n    \"hooks\": {\n        \"Stop\": [\n            {\"hooks\": [{\"type\": \"command\", \"command\": \"say done\"}, {\"type\": \"command\", \"command\": \"agentdocker hook x\"}]},\n            {\"hooks\": [{\"type\": \"command\", \"command\": \"agentdocker hook x\"}]}\n        ],\n        \"Start\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"agentdocker hook x\"}]}]\n    },\n    \"model\": \"m\"\n}\n";
        let wanted = json!({
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "say done"}]}]},
            "model": "m"
        });
        assert_eq!(
            reduced(text, &wanted).unwrap(),
            "{\n    \"hooks\": {\n        \"Stop\": [\n            {\"hooks\": [{\"type\": \"command\", \"command\": \"say done\"}]}\n        ]\n    },\n    \"model\": \"m\"\n}\n"
        );
    }

    /// Only a leaving-out is done: a value that differs, a key the text
    /// lacks, text that is not plain JSON, and nesting past the limit
    /// have no result, and the caller writes the value out instead.
    #[test]
    fn what_is_not_a_cut_has_no_result() {
        assert_eq!(reduced("{\"a\": 1}", &json!({"a": 2})), None);
        assert_eq!(reduced("{\"a\": 1}", &json!({"a": 1, "b": 2})), None);
        assert_eq!(reduced("[1, 2, 3]", &json!([3, 1])), None);
        assert_eq!(
            reduced("{\"a\": 1, // mine\n \"b\": 2}", &json!({"a": 1})),
            None
        );
        assert_eq!(reduced("{\"a\": 1,}", &json!({})), None);
        assert_eq!(reduced("{\"a\": 1} trailing", &json!({})), None);
        assert_eq!(reduced("{\"a\": 1, \"a\": 2}", &json!({"a": 2})), None);
        let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
        assert_eq!(reduced(&deep, &json!(1)), None);
        // Nothing to take is the text itself.
        assert_eq!(
            reduced(" {\"a\": [ ]}\n", &json!({"a": []})).unwrap(),
            " {\"a\": [ ]}\n"
        );
    }
}
