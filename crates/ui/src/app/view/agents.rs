//! The Agents list. One selectable row, including when its columns reflow.
use super::*;
use crate::app::send_readiness::Readiness;
use agentdocker_core::readiness::{Decision, Fix, State};
use iced::{Length::FillPortion, widget::column};

impl App {
    pub(in crate::app) fn session_rows<'a>(
        &'a self,
        records: &[&'a AgentRecord],
        c: Colors,
    ) -> Element<'a, Message> {
        let inspector =
            self.shell.selected.is_some() && self.shell.width / self.scale_factor() >= 1120.;
        let width = self.panes.workspace_width() - if inspector { 356. } else { 0. };
        let layout = Layout::for_width(width);
        let mut items: Vec<Element<'a, Message>> = Vec::new();
        let now = Utc::now();
        if layout == Layout::Table {
            items.push(header(c));
        }
        let mut previous_project = None;
        for (index, agent) in records.iter().enumerate() {
            let project_root = agent.project.as_ref().map(|p| &p.root);
            if self.all_projects() && (index == 0 || previous_project != project_root) {
                items.push(
                    container(eyebrow(
                        agent
                            .project
                            .as_ref()
                            .map(|p| {
                                self.shell
                                    .catalog
                                    .projects
                                    .iter()
                                    .find(|entry| entry.project.root == p.root)
                                    .map(|entry| entry.name())
                                    .unwrap_or_else(|| p.name())
                            })
                            .unwrap_or_else(|| "Other sessions".into()),
                        c,
                    ))
                    .padding([10, 14])
                    .width(Fill)
                    .style(move |_| container::Style {
                        background: Some(alpha(c.text, 0.025).into()),
                        ..Default::default()
                    })
                    .into(),
                );
                previous_project = project_root;
            }
            items.push(self.session_row(agent, layout, now, c));
        }
        rows_list(items, c)
    }

    fn session_row(
        &self,
        agent: &AgentRecord,
        layout: Layout,
        now: chrono::DateTime<Utc>,
        c: Colors,
    ) -> Element<'static, Message> {
        let id = agent.id.to_string();
        let standing = self.standing(agent);
        let activity = self.activity_label(agent);
        let name = self.display_name(agent);
        // The branch is in the name already when the record has one.
        let branch = agent
            .vcs
            .as_ref()
            .and_then(|v| v.branch.as_deref())
            .filter(|b| !name.contains(b));
        // What its provider reported over the last day, when collection
        // is on and it has any.
        let tokens = self
            .agent_tokens
            .get(&id)
            .map(|t| format!("{} tokens in 24h", t.label()));
        // Keep the name's hover and the spoken description together.
        let tool = agent_tool_label(agent);
        let mut facts = vec![activity.clone(), tool.clone()];
        if let Some(branch) = branch {
            facts.push(branch.to_owned());
        }
        if let Some(tokens) = tokens {
            facts.push(tokens);
        }
        // How full its context is, where its provider's record says.
        if let Some(label) = self.agent_context.get(&id).and_then(|c| c.label()) {
            facts.push(label);
        }
        // Its roles, in the palette's words, said with the rest.
        let roles = self.role_names(agent);
        if !roles.is_empty() {
            facts.push(roles.join(", "));
        }
        // The launch choice can differ from the model of the latest
        // root turn. An earlier conversation's report belongs to it.
        let report = agentdocker_core::evidence::ReportedModel::of_session(agent);
        let model = report
            .as_ref()
            .map(|r| r.model.as_str())
            .filter(|m| agentdocker_core::model_choice::plain_choice(m));
        if let Some(model) = model {
            facts.push(model.to_owned());
        }
        let cards: Vec<_> = self
            .held_cards
            .get(&id)
            .into_iter()
            .flatten()
            .filter(|card| self.link.is_up() && card.until > now)
            .collect();
        let keys = cards
            .iter()
            .map(|card| card.key.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if !keys.is_empty() {
            facts.push(keys.clone());
        }
        let decision = self.readiness_decision(agent);
        let readiness = self.readiness_for(agent, decision.state);
        let pending = self.ended_with_undelivered(agent);
        let mut words = readiness
            .chip_for(format!("row-readiness-{id}"), agent)
            .words;
        if pending {
            words.push_str(&match self.undelivered(agent) {
                Some(count) => format!(" · {count} not delivered"),
                None => " · Not delivered".to_owned(),
            });
        }
        facts.push(words.clone());
        let spoken = format!(
            "{name} · {}\n{}{}",
            standing.label(),
            facts.join(" · "),
            if matches!(
                standing,
                agentdocker_core::standing::Standing::FinishedUnseen
            ) {
                " · finished since you last looked"
            } else {
                ""
            }
        );
        // Heavier ink when something there is new or waits on the
        // person; muted otherwise, so those rows are what the eye finds.
        let attention = standing.calls_for_attention();
        let name_text = text(name.clone())
            .size(13.5)
            .font(if attention { style::HEADING } else { style::UI })
            .color(if attention || agent.status.is_live() {
                c.text
            } else {
                c.muted
            })
            .wrapping(iced::widget::text::Wrapping::None);
        let named = self.metered_name(agent, standing, tip(name_text, spoken.clone(), c), Fill, c);
        let role = column![]
            .extend((!roles.is_empty()).then(|| cell_text(roles.join(", "), c)))
            .extend(team_chip(agent, c))
            .spacing(4);
        let card = cards.first().map(|first| {
            let pill = board::held_pill(&first.id, first.key.clone(), c);
            let more = (cards.len() > 1).then(|| small(format!("+{}", cards.len() - 1), c));
            tip(
                row![pill]
                    .extend(more.map(Into::into))
                    .spacing(4)
                    .align_y(Center)
                    .wrap(),
                keys,
                c,
            )
        });
        let model = model.map(|m| tip(cell_text(m.to_owned(), c), m.to_owned(), c));
        let word = match standing {
            agentdocker_core::standing::Standing::Parked => "WAITING".to_owned(),
            _ => standing.label().to_ascii_uppercase(),
        };
        let player = self.shell.motion.player(
            format!("session-{id}"),
            motion::Target {
                word,
                label: spoken,
                standing: Some(standing),
                station: None,
            },
            self.moves(),
            false,
        );
        let settled = player.settled();
        let spoken = settled.label;
        let chip = chip::standing(
            format!("session-standing-{id}"),
            settled.standing.unwrap_or(standing),
        );
        let hover = chip.detail.clone().unwrap_or_else(|| chip.words.clone());
        let flap = tip(
            crate::controls::Control {
                content: Element::new(board::Flap { player, colors: c }),
                semantic: crate::accessibility::Semantic {
                    role: accesskit::Role::Label,
                    value: chip.detail,
                    ..crate::accessibility::Semantic::button(chip.id, chip.words, None)
                },
                button: false,
            },
            hover,
            c,
        );
        let mut state = column![flap].spacing(4);
        // A launch the daemon refused to go on with, and the way out.
        if let Some(chip) = chip::dead_end(format!("session-dead-end-{id}"), agent) {
            state = state.push(chip.view(c));
        }
        // Whether an ended run comes back.
        if let Some(view) = self.restart_of(agent) {
            state = state
                .push(chip::restart(format!("session-restart-{id}"), &view, Utc::now()).view(c));
        }
        // One more chip, the first that applies: the time left to
        // answer, else the pull request.
        if standing.needs_you() || standing == agentdocker_core::standing::Standing::Failed {
            if let Some(question) = self.soonest_answer_window(&id) {
                state = state.push(
                    approvals::time_left_chip(
                        format!("session-time-left-{id}"),
                        question,
                        Utc::now(),
                    )
                    .view(c),
                );
            }
        } else if let Some(chip) = self.pull_request_chip(agent, c) {
            state = state.push(chip);
        }
        let fix = self.row_fix(agent, &name, &decision, c);
        let signal = signal(lamp(readiness, pending), words, fix, c);
        let content = layout.arrange([
            named,
            role.into(),
            cell_text(tool, c),
            column![].extend(model).into(),
            column![].extend(card).into(),
            state.into(),
            signal,
        ]);
        custom(
            format!("session-{id}"),
            spoken,
            content,
            Some(if self.all_projects() {
                Message::OpenSession(id.clone())
            } else {
                Message::SelectSession(id.clone())
            }),
            self.shell.selected.as_deref() == Some(id.as_str()),
            Kind::Quiet,
            [if self.settings.roomy { 6 } else { 1 }, 10],
        )
    }
}

impl App {
    /// Only the action sits with the signal. The inspector keeps the
    /// full explanation and, for commands, the command well.
    fn row_fix(
        &self,
        agent: &AgentRecord,
        name: &str,
        decision: &Decision,
        c: Colors,
    ) -> Option<Element<'static, Message>> {
        if agent.spec.runtime == agentdocker_core::HUMAN_RUNTIME {
            return None;
        }
        let id = agent.id.to_string();
        if self.reconnects_here(agent) {
            let reconnecting = self.shell.reconnecting(&id);
            return Some(custom(
                format!("row-reconnect-{id}"),
                format!("Reconnect {name} here"),
                text(if reconnecting {
                    "Reconnecting…"
                } else {
                    "Reconnect here"
                })
                .size(12.5)
                .font(style::UI),
                (!self.shell.starting() && self.link.is_up()).then_some(Message::Reconnect(id)),
                false,
                Kind::Secondary,
                [4, 10],
            ));
        }
        if !self.link.is_up() && agent.status.is_live() {
            return None;
        }
        if let Some(command) = decision.command(&agent.spec.runtime) {
            return Some(tip(
                action(
                    format!("reconnect-copy-row-{id}"),
                    "Copy command",
                    Some(Message::CopyGuidance(command.clone())),
                    false,
                ),
                format!("{}\n{command}", decision.hint()),
                c,
            ));
        }
        match &decision.fix {
            Fix::LaunchLive => agent.project.as_ref().map(|project| {
                action(
                    format!("reconnect-launch-row-{id}"),
                    "Start a live Codex",
                    Some(Message::LaunchIn(project.root.clone(), "codex".into())),
                    false,
                )
            }),
            Fix::ReviewDelivery | Fix::ReviewRetained => Some(action(
                format!("row-review-delivery-{id}"),
                "Review delivery",
                self.link.is_up().then_some(Message::ReviewSession(id)),
                false,
            )),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lamp {
    Red,
    Amber,
    Green,
    Dark,
}

/// No fallback. Each new readiness needs both words and an explicit lens.
fn lamp(readiness: Readiness, pending: bool) -> Lamp {
    match readiness {
        Readiness::Decided(State::Ready { .. } | State::StandingBy) => Lamp::Green,
        Readiness::Sending
        | Readiness::Unavailable
        | Readiness::Decided(
            State::AwaitsCheckIn
            | State::AwaitsFirstPrompt
            | State::WaitsForPrompt
            | State::HeldForTyping
            | State::HeldForDraft,
        ) => Lamp::Amber,
        Readiness::Decided(State::Ended) if !pending => Lamp::Dark,
        Readiness::Decided(
            State::Ended
            | State::StandbyEnded
            | State::Paused
            | State::Silent
            | State::Unreachable
            | State::ProviderBlocked(_),
        ) => Lamp::Red,
    }
}

type Cell = Element<'static, Message>;

fn signal(lamp: Lamp, words: String, fix: Option<Cell>, c: Colors) -> Cell {
    let mut lenses = row![].spacing(5);
    for (index, lens) in [Lamp::Red, Lamp::Amber, Lamp::Green]
        .into_iter()
        .enumerate()
    {
        let color = style::LAMPS[if lamp == lens { index } else { 3 }];
        lenses = lenses.push(
            container(Space::new())
                .width(12)
                .height(12)
                .style(move |_| container::Style {
                    background: Some(color.into()),
                    border: iced::Border::default().rounded(6),
                    ..Default::default()
                }),
        );
    }
    let housing = container(lenses)
        .padding([6, 8])
        .style(|_| container::Style {
            background: Some(style::INK.into()),
            border: iced::Border::default().rounded(12),
            ..Default::default()
        });
    let message = row![cell_text(words, c)]
        .extend(fix)
        .align_y(Center)
        .spacing(8)
        .wrap()
        .vertical_spacing(4);
    row![housing, container(message).width(Fill)]
        .spacing(10)
        .align_y(Center)
        .into()
}

fn cell_text(words: String, c: Colors) -> Cell {
    text(words)
        .size(14)
        .font(style::UI)
        .color(c.text)
        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
        .into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Table,
    Compact,
    Narrow,
}

impl Layout {
    fn for_width(width: f32) -> Self {
        if width >= 980. {
            Self::Table
        } else if width >= 580. {
            Self::Compact
        } else {
            Self::Narrow
        }
    }

    /// The header uses the same grid. Give the nine tiles their full
    /// width before dividing the rest. The signal always has room to wrap.
    fn arrange(self, [name, role, tool, model, card, state, messages]: [Cell; 7]) -> Cell {
        let cell = |content: Cell, weight| container(content).width(FillPortion(weight));
        let facts = |name, role, tool, model| {
            row![
                cell(name, 18),
                cell(role, 10),
                cell(tool, 11),
                cell(model, 10)
            ]
            .spacing(10)
            .align_y(Center)
            .width(FillPortion(49))
        };
        match self {
            Self::Table => row![
                facts(name, role, tool, model),
                cell(card, 10),
                container(state).width(164),
                cell(messages, 30)
            ]
            .spacing(10)
            .align_y(Center)
            .width(Fill)
            .into(),
            Self::Compact => column![
                facts(name, role, tool, model),
                row![
                    container(card).width(96),
                    container(state).width(164),
                    container(messages).width(Fill)
                ]
                .spacing(10)
                .align_y(Center)
            ]
            .spacing(6)
            .padding([6, 0])
            .width(Fill)
            .into(),
            Self::Narrow => column![
                name,
                row![role, tool, model].spacing(10).align_y(Center).wrap(),
                row![card, state].spacing(10).align_y(Center).wrap(),
                messages,
            ]
            .spacing(6)
            .padding([6, 0])
            .width(Fill)
            .into(),
        }
    }
}

fn header(c: Colors) -> Cell {
    let headings = [
        "AGENT", "ROLE", "TOOL", "MODEL", "CARD", "STATE", "MESSAGES",
    ]
    .map(|name| heading(name, 12).color(c.text).into());
    column![
        container(Layout::Table.arrange(headings)).padding([8, 10]),
        container(Space::new())
            .width(Fill)
            .height(3)
            .style(move |_| container::Style {
                background: Some(c.text.into()),
                ..Default::default()
            })
    ]
    .into()
}
#[cfg(test)]
mod tests;
