//! Whole display keys in prose. Finding candidates before looking them
//! up lets History reject an ambiguous mention even when only one card
//! has been loaded. Chat can paint each resolved key independently.
use std::ops::Range;

pub(super) fn candidates(body: &str) -> Vec<Range<usize>> {
    let mut hits = Vec::new();
    let mut offset = 0;
    for token in body.split_inclusive(char::is_whitespace) {
        let start = offset;
        offset += token.len();
        if !token.contains('-')
            || token.contains(['/', '\\', '@', '=', '%'])
            || token.starts_with("www.")
        {
            continue;
        }
        let mut at = start;
        for part in token
            .split_inclusive(|ch: char| ch.is_whitespace() || ",;!?()[]{}<>\"'‘’“”".contains(ch))
        {
            let end = at + part.len();
            let key = part.trim_end_matches(|ch: char| {
                ch.is_whitespace() || ".,:;!?()[]{}<>\"'‘’“”".contains(ch)
            });
            if let Some((prefix, number)) = key.split_once('-')
                && prefix.bytes().all(|b| b.is_ascii_uppercase())
                && number.bytes().all(|b| b.is_ascii_digit())
                && !prefix.is_empty()
                && !number.is_empty()
            {
                hits.push(at..at + key.len());
            }
            at = end;
        }
    }
    hits
}
