//! History keeps the journal's own order and words. Only evidence in an
//! entry can connect its station to a route already on this project's map.
use super::*;
use agentdocker_core::{JournalKind, SummarySource, Task, journal::escape_line};
use iced::widget::{column, text::Wrapping};
use std::collections::HashMap;

mod line;

fn kind_word(kind: JournalKind) -> &'static str {
    match kind {
        JournalKind::Commit => "Commit",
        JournalKind::Release => "Finished work",
        JournalKind::Note => "Note",
        JournalKind::Join => "Joined",
        JournalKind::Leave => "Left",
        JournalKind::Handoff => "Hand-off",
        JournalKind::Review => "Channel",
    }
}

#[derive(Default)]
struct Cards<'a> {
    ids: HashMap<&'a str, &'a Task>,
    keys: HashMap<&'a str, &'a Task>,
}

impl<'a> Cards<'a> {
    fn loaded(app: &'a App) -> Self {
        let mut index = Self::default();
        let root = app.selected_project_root();
        let project = app.selected_project_id();
        if let Some(board) = app
            .tasks
            .value()
            .filter(|b| Some(&b.project) == root.as_ref())
        {
            for task in &board.cards {
                if Some(task.project.as_str()) == project.as_deref() && !task.id.as_str().is_empty()
                {
                    index.ids.insert(task.id.as_str(), task);
                    if !task.key.is_empty() {
                        index.keys.insert(&task.key, task);
                    }
                }
            }
        }
        index
    }

    fn named(&self, entry: &JournalEntry) -> Option<&Task> {
        let mut ids = entry
            .resources
            .iter()
            .filter(|r| r.kind() == "task")
            .map(|r| r.value());
        let task = if let Some(id) = ids.next() {
            // Even a missing task rules out guessing from prose.
            if ids.any(|other| other != id) {
                return None;
            }
            self.ids.get(id)?
        } else {
            if self.keys.is_empty()
                || (entry.kind == JournalKind::Release
                    && entry.summary_source == SummarySource::Synthesised)
            {
                return None;
            }
            let mut keys = card_keys::candidates(&entry.summary)
                .into_iter()
                .map(|range| &entry.summary[range]);
            let key = keys.next()?;
            if keys.any(|other| other != key) || entry.branch.as_deref() == Some(key) {
                return None;
            }
            self.keys.get(key)?
        };
        (entry.project == task.project).then_some(*task)
    }
}

fn facts(entry: &JournalEntry) -> String {
    let mut body = entry.history_body();
    // A join can already name the branch. Keep it out of the suffix then.
    if let Some(branch) = &entry.branch {
        let branch = escape_line(branch);
        if !body.contains(&branch) {
            body.push_str(&format!(" · {branch}"));
        }
    }
    if entry.kind == JournalKind::Commit
        && let Some(head) = &entry.head_after
    {
        let short = escape_line(&head.chars().take(7).collect::<String>());
        if !body.contains(&short) {
            body.push_str(&format!(" · {short}"));
        }
    }
    if let Some(tree) = &entry.worktree {
        let name = tree
            .file_name()
            .map_or_else(|| shorten_home(tree), |n| n.to_string_lossy().into_owned());
        body.push_str(&format!(" · worktree {}", escape_line(&name)));
    }
    body
}

impl App {
    pub(super) fn journal_view(&self, c: Colors) -> Element<'static, Message> {
        self.journal_in(c, &chrono::Local)
    }

    pub(in crate::app) fn journal_in<Tz: chrono::TimeZone>(
        &self,
        c: Colors,
        zone: &Tz,
    ) -> Element<'static, Message>
    where
        Tz::Offset: std::fmt::Display,
    {
        let player = self
            .shell
            .motion
            .history(self.moves() && !self.journal.is_empty());
        if self.journal.is_empty() {
            return empty(None, c);
        }
        let width = self.panes.workspace_width();
        let hour12 = crate::clock::hour12();
        let time_width = if hour12 { 70. } else { 46. };
        let gap = 14.;
        let slot = 22.;
        // At maximum zoom keep the track on the left and let even the
        // clock flow with the other fields. No second detail row.
        let folded = width < 300.;
        let inset = if folded { 0. } else { time_width + gap };
        let cards = Cards::loaded(self);
        let now = Utc::now();
        let mut rows = column![].width(Fill);
        let mut stations = Vec::new();
        let mut previous = None;
        for entry in self.journal.iter().rev() {
            let local = entry.at.with_timezone(zone);
            let day = local.format("%a %-d %b %Y").to_string();
            if previous != Some(local.date_naive()) {
                rows = rows.push(messages::look::day_divider(
                    day.clone(),
                    c,
                    Some(inset + slot),
                ));
                stations.push(None);
                previous = Some(local.date_naive());
            }
            let clock = crate::clock::clock_of(&local, hour12);
            let moment = format!("{day}, {clock} · {}", ago(now, entry.at));
            let time = tip(
                text(clock)
                    .font(style::MONO)
                    .size(13)
                    .color(c.muted)
                    .width(time_width),
                moment.clone(),
                c,
            );
            let card = cards.named(entry);
            stations.push(Some(
                card.map_or(c.text, |t| Colors::route(c.dark, board::route(&t.id)).0),
            ));
            let key = card.map(|t| &t.key).filter(|k| !k.is_empty());
            let who = self.journal_author(entry);
            let kind = kind_word(entry.kind);
            let body = facts(entry);
            let mut words = format!("{moment}, {who}, {kind}");
            if let Some(key) = key {
                words.push_str(&format!(", {key}"));
            }
            words.push_str(&format!(", {body}"));

            let ring = self.sender_ring(entry.agent.as_ref().map_or("", |a| a.as_str()), c);
            let name = text(who)
                .size(15)
                .font(style::HEADING)
                .wrapping(Wrapping::WordOrGlyph);
            let word = text(kind.to_uppercase()).size(13).font(style::HEADING);
            let pill = card
                .filter(|_| key.is_some())
                .map(|t| board::held_pill(&t.id, t.key.clone(), c));
            let summary = text(body)
                .size(15)
                .font(style::UI)
                .wrapping(Wrapping::WordOrGlyph);
            let mut row = row![].spacing(gap).align_y(Center).width(Fill);
            if width >= 720. {
                row = row
                    .push(time)
                    .push(Space::new().width(slot))
                    .push(ring)
                    .push(name.width(104))
                    .push(word.width(110))
                    .push(container(pill).width(78))
                    .push(summary.width(Fill));
            } else {
                let mut fields = row![].spacing(8).align_y(Center);
                if folded {
                    fields = fields.push(time);
                } else {
                    row = row.push(time);
                }
                fields = fields.push(ring).push(name).push(word);
                if let Some(pill) = pill {
                    fields = fields.push(pill);
                }
                fields = fields.push(summary);
                row = row
                    .push(Space::new().width(slot))
                    .push(fields.width(Fill).wrap());
            }
            rows = rows.push(said(
                format!("history-{}", entry.seq),
                words,
                container(row).padding([9, 0]).width(Fill),
            ));
        }
        Element::new(line::Rail {
            content: rows.into(),
            stations,
            x: inset + slot * 0.5,
            player,
            ink: c.text,
            paper: c.overlay,
        })
    }
}
