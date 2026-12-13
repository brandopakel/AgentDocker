//! Project Chat alone uses log rows. The archive, thread controls,
//! delivery facts and composer still belong to Messages.
use super::*;
use agentdocker_core::{TaskId, delivery::State};
use iced::widget::column;
use std::ops::Range;

pub(in crate::app) fn top_rule(c: Colors) -> Element<'static, Message> {
    container(Space::new().width(Fill).height(3))
        .style(move |_| container::Style {
            background: Some(c.text.into()),
            ..Default::default()
        })
        .into()
}

pub(super) struct Log<'a> {
    keys: BTreeMap<&'a str, &'a TaskId>,
    fold: bool,
}

impl<'a> Log<'a> {
    pub(super) fn for_pane(app: &'a App, conversation: &str) -> Option<Self> {
        if app.screen != Screen::Chat {
            return None;
        }
        let project = app.selected_project_id()?;
        if conversation.strip_prefix("everyone:")? != project {
            return None;
        }
        // Index once per pane, never issue requests based on message text.
        let root = app.selected_project_root()?;
        let keys = app
            .tasks
            .value()
            .filter(|b| b.project == root)
            .into_iter()
            .flat_map(|b| &b.cards)
            .filter(|t| !t.key.is_empty() && t.project.as_str() == project)
            .map(|t| (t.key.as_str(), &t.id))
            .collect();
        let width = if app.messages_compact() {
            app.panes.workspace_width()
        } else {
            app.chat_log_width()
        };
        Some(Self {
            keys,
            fold: width < 580.,
        })
    }

    /// Match the original text before Show more can cut a longer key to
    /// another valid one. Keep URL, branch and path tokens intact.
    fn keys_in(&self, body: &str) -> Vec<(Range<usize>, &'a TaskId)> {
        if self.keys.is_empty() || !body.contains('-') {
            return Vec::new();
        }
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
            for part in token.split_inclusive(|ch: char| {
                ch.is_whitespace() || ",;!?()[]{}<>\"'‘’“”".contains(ch)
            }) {
                let end = at + part.len();
                let key = part.trim_end_matches(|ch: char| {
                    ch.is_whitespace() || ".,:;!?()[]{}<>\"'‘’“”".contains(ch)
                });
                if let Some((prefix, number)) = key.split_once('-')
                    && prefix.bytes().all(|b| b.is_ascii_uppercase())
                    && number.bytes().all(|b| b.is_ascii_digit())
                    && let Some(id) = self.keys.get(key)
                {
                    hits.push((at..at + key.len(), *id));
                }
                at = end;
            }
        }
        hits
    }

    pub(super) fn body(
        &self,
        id: &MessageId,
        full: Option<&str>,
        shown: String,
        c: Colors,
    ) -> Element<'static, Message> {
        let plain = |s: String| {
            text(s)
                .size(15)
                .line_height(iced::Pixels(22.))
                .color(c.text)
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
        };
        let full = full.unwrap_or(&shown);
        let mut hits = self.keys_in(full);
        hits.retain(|(range, _)| shown.get(range.clone()) == full.get(range.clone()));
        let mut hits = hits.into_iter().peekable();
        if hits.peek().is_none() {
            return plain(shown).into();
        }

        // Wrap a pill as one item. Lines without one stay a single
        // paragraph, including their original whitespace and line breaks.
        let mut lines = column![].width(Fill);
        let mut offset = 0;
        for line in shown.split('\n') {
            let end = offset + line.len();
            if hits.peek().is_none_or(|(range, _)| range.start >= end) {
                lines = lines.push(plain(line.to_owned()));
            } else {
                let mut run = row![].align_y(Center).width(Fill);
                while let Some((range, task)) = hits.next_if(|(range, _)| range.start < end) {
                    for word in shown[offset..range.start].split_inclusive(char::is_whitespace) {
                        run = run.push(plain(word.to_owned()));
                    }
                    offset = range.end;
                    run = run.push(board::held_pill(task, shown[range].to_owned(), c));
                }
                for word in shown[offset..end].split_inclusive(char::is_whitespace) {
                    run = run.push(plain(word.to_owned()));
                }
                lines = lines.push(run.wrap().vertical_spacing(2));
            }
            offset = end + 1;
        }
        // The body is still one exact utterance. Neither the pieces nor
        // the line colour introduce actions or separate spoken labels.
        view::said(format!("chat-body-{id}"), shown, lines)
    }

    pub(super) fn row<'b>(
        &self,
        clock: String,
        mark: Element<'b, Message>,
        name: String,
        moment: String,
        words: Element<'b, Message>,
        c: Colors,
    ) -> Element<'b, Message> {
        let time = view::tip(
            text(clock)
                .font(style::MONO)
                .size(13)
                .color(c.muted)
                .width(70),
            moment.clone(),
            c,
        );
        let name = view::tip(
            text(name)
                .font(style::HEADING)
                .size(15)
                .color(c.text)
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph),
            moment,
            c,
        );
        let sender = row![
            time,
            mark,
            container(name).width(if self.fold {
                Fill
            } else {
                iced::Length::Fixed(100.)
            })
        ]
        .align_y(Center)
        .spacing(12);
        let content: Element<'_, Message> = if self.fold {
            column![sender, words].spacing(6).into()
        } else {
            row![sender, words].spacing(14).align_y(Center).into()
        };
        container(content).padding([9, 8]).into()
    }
}

/// The leading word distinguishes Shown and Received from Delivered
/// but ranks all three alike. Only a take by *each* recipient moves the
/// train to the middle. A closed line has no train.
fn station(states: &[State]) -> Option<usize> {
    if states
        .iter()
        .all(|s| matches!(s, State::Ended | State::Gone))
    {
        return None;
    }
    states
        .iter()
        .map(|s| match s {
            State::Answered => 2,
            State::Delivered => 1,
            State::Shown
            | State::Received
            | State::Unknown
            | State::Paused
            | State::Blocked
            | State::Silent
            | State::Ended
            | State::Gone
            | State::Unreachable
            | State::WaitingForPrompt
            | State::WaitsForCheckIn
            | State::WaitingToTake
            | State::HeldForTyping
            | State::HeldForDraft => 0,
        })
        .min()
}

pub(super) fn delivery(
    app: &App,
    mut chip: chip::Chip,
    lead: State,
    states: &[State],
    c: Colors,
) -> Element<'static, Message> {
    let station = station(states);
    let muted = matches!(lead, State::Paused | State::Ended | State::Gone);
    if muted {
        chip.tone = chip::Tone::Alert;
    }
    let track = board::DeliveryTrack {
        player: app
            .shell
            .motion
            .delivery(chip.id.clone(), station, app.moves()),
        colors: c,
        closed: station.is_none(),
        muted,
    };
    row![Element::new(track), chip.view(c)]
        .spacing(12)
        .align_y(Center)
        .wrap()
        .vertical_spacing(4)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_least_advanced_recipient_sets_the_station() {
        use State::*;
        assert_eq!(station(&[Answered, Answered]), Some(2));
        assert_eq!(station(&[Delivered, Answered]), Some(1));
        assert_eq!(station(&[Gone, Ended]), None);
        for state in [
            Unknown,
            Received,
            Shown,
            Ended,
            Gone,
            Paused,
            WaitingForPrompt,
        ] {
            assert_eq!(station(&[Delivered, state]), Some(0));
            assert_eq!(station(&[state, Delivered]), Some(0));
        }
    }

    #[test]
    fn exact_loaded_keys_only_outside_words_urls_and_paths() {
        let id = TaskId::from("card".to_owned());
        let log = Log {
            keys: BTreeMap::from([("AD-168", &id), ("B-1", &id)]),
            fold: false,
        };
        let body = "α AD-168, (B-1).\nAD-168! AD-1680 AD-77 ad-168 xAD-168 AD-168x AD-168_1 \
                    /AD-168 claude/AD-168-x https://a.b/AD-168?q=B-1 foo.AD-168 AD-168.rs";
        let matches = log.keys_in(body);
        assert_eq!(
            matches
                .iter()
                .map(|(range, _)| &body[range.clone()])
                .collect::<Vec<_>>(),
            ["AD-168", "B-1", "AD-168"]
        );
    }
}
