//! Bridges live `App` state to AgentDocker's dock (`crate::agent_dock`).
//!
//! Translates the app's agents, questions, activity, pauses, readiness and
//! roles into [`crate::agent_dock::model::DockViewModel`], and routes every
//! action emitted by the native dock back through the same `App` handlers the
//! main window uses.

use std::collections::BTreeMap;

use agentdocker_core::standing::{Need, Standing};
use agentdocker_core::{Activity, AgentRecord, HUMAN_RUNTIME, MessageId, QuestionPresentation};
use chrono::{DateTime, Utc};
use iced::Task;

use crate::agent_dock::model::{
    AgentInput, DeliveryCard, DockAction, DockPresence, DockTestMode, DockViewModel, PAUSE_REASON,
    PauseProjectItem, PromptCard, QuestionCard, WaitCard, dock_presence, format_ended_at,
};
use crate::theme::DockScreen;

use super::{App, Cmd, Message, PauseAction, PauseRequest, agent_tool_label, view::waiting_errand};

impl App {
    /// Whether AgentDocker's dock feature is enabled on this platform for this
    /// run (independent of whether the main window is currently in front).
    /// Controls menu-bar handover and keeping the app alive when the main window
    /// closes.
    pub(super) fn dock_enabled(&self) -> bool {
        crate::agent_dock::offered() && self.settings.dock.enabled && self.smoke.is_none()
    }

    /// Whether AgentDocker's own main window is currently the key window of the
    /// frontmost app (not closed/hidden and not unfocused/minimised).
    pub(super) fn main_window_frontmost(&self) -> bool {
        !self.shell.hidden && !self.shell.unfocused
    }

    /// Whether AgentDocker's dock surface should be visible on screen right now:
    /// hidden while the app's own main window is the key window of the frontmost
    /// app, shown when that window is closed, hidden, minimised, or behind
    /// another app (and always shown during explicit fixture `--test-dock*` runs).
    pub(super) fn dock_wanted(&self) -> bool {
        self.dock_enabled()
            && (!self.main_window_frontmost() || self.shell.dock_ui.test_mode != DockTestMode::Off)
    }

    /// Whether closing the main window keeps the app running instead of
    /// quitting: either AgentDocker's dock or the macOS menu-bar item stays.
    pub(super) fn keeps_running_when_closed(&self) -> bool {
        self.dock_enabled() || self.menu_bar_item_wanted()
    }

    /// Derive the pure, diffable [`DockViewModel`] at `Utc::now()`.
    #[cfg(test)]
    pub(super) fn build_dock_model(&mut self) -> DockViewModel {
        self.build_dock_model_at(Utc::now()).0
    }

    /// Derive the pure, diffable [`DockViewModel`] at `now`, returning both the
    /// model and the soonest expiry timestamp among any ended records currently
    /// shown within the 24-hour dock window (for a single non-polling timer).
    pub(super) fn build_dock_model_at(
        &mut self,
        now: DateTime<Utc>,
    ) -> (DockViewModel, Option<DateTime<Utc>>) {
        let naming = self.naming();
        let mut inputs = Vec::new();
        let mut live_projects: BTreeMap<String, (String, agentdocker_core::ProjectId)> =
            BTreeMap::new();
        let mut soonest_expiry: Option<DateTime<Utc>> = None;

        for agent in &self.agents {
            if agent.spec.runtime == HUMAN_RUNTIME || naming.folded(agent) {
                continue;
            }
            let live = agent.is_present(now);
            if agent.status.is_live()
                && let Some(project) = agent.project.as_ref()
            {
                let root = project.root.display().to_string();
                let name = self
                    .shell
                    .catalog
                    .projects
                    .iter()
                    .find(|entry| entry.project.root == project.root)
                    .map(|entry| entry.name())
                    .unwrap_or_else(|| project.name());
                live_projects
                    .entry(root)
                    .or_insert_with(|| (name, project.id()));
            }

            let raw_standing = self.standing(agent);
            let DockPresence::Shown {
                standing,
                expires_at,
            } = dock_presence(raw_standing, live, agent.finished_at, now)
            else {
                continue;
            };
            if let Some(exp) = expires_at {
                soonest_expiry = Some(soonest_expiry.map_or(exp, |cur| cur.min(exp)));
            }

            let id = agent.id.to_string();
            let decision = self.readiness_decision(agent);
            let project_root = agent.project.as_ref().map(|p| p.root.display().to_string());
            let project_name = agent.project.as_ref().map(|p| {
                self.shell
                    .catalog
                    .projects
                    .iter()
                    .find(|entry| entry.project.root == p.root)
                    .map(|entry| entry.name())
                    .unwrap_or_else(|| p.name())
            });
            let project_paused = agent
                .project
                .as_ref()
                .is_some_and(|p| self.pauses.iter().any(|pause| pause.project == p.id()));

            let held = self.held_roles(agent);
            let role_names: Vec<String> = held
                .iter()
                .map(|(role, def)| def.map_or_else(|| (*role).to_owned(), |d| d.name.clone()))
                .collect();
            let role_color = held.iter().find_map(|(_, def)| def.map(|d| d.color));

            let limit_reading =
                if let agentdocker_core::readiness::State::ProviderBlocked(kind) = decision.state {
                    Some(kind.label().to_owned())
                } else {
                    self.agent_context.get(&id).and_then(|ctx| ctx.label())
                };

            let (wait, wait_key, wait_since_order) =
                self.dock_wait_for(agent, standing, &decision, now);
            let ended_at_label = (!live)
                .then(|| agent.finished_at.map(format_ended_at))
                .flatten();

            inputs.push(AgentInput {
                id,
                name: self.display_name(agent),
                project_root,
                project_name,
                project_paused,
                runtime: agent.spec.runtime.clone(),
                tool_label: agent_tool_label(agent),
                effective_model: agent.effective_model().map(str::to_owned),
                role_names,
                role_color,
                standing,
                reading: self.activity_label(agent),
                limit_reading,
                wait,
                wait_key,
                wait_since_order,
                created_order: agent.created_at.timestamp_millis(),
                is_live: live,
                ended_at_label,
            });
        }

        let mut pause_projects: Vec<PauseProjectItem> = live_projects
            .into_iter()
            .map(|(root, (name, project_id))| {
                let already_paused = self.pauses.iter().any(|p| p.project == project_id);
                let control = self.pause_states.get(&root);
                PauseProjectItem {
                    root,
                    name,
                    already_paused,
                    pending: control.is_some_and(|c| c.pending.is_some()),
                    error: control.and_then(|c| c.error.clone()),
                }
            })
            .collect();
        pause_projects.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.root.cmp(&b.root)));

        let model = self.shell.dock_ui.build(
            inputs,
            pause_projects,
            &self.settings.dock,
            self.shell.catalog.dark,
        );
        (model, soonest_expiry)
    }

    /// Active `(agent_id, wait_key)` pairs for records currently eligible in
    /// the dock at `now`, used to quiet auto-open for needs that arrive while
    /// AgentDocker's own main window is already in front.
    fn active_dock_waits(&self, now: DateTime<Utc>) -> Vec<(String, String)> {
        let naming = self.naming();
        let mut waits = Vec::new();
        for agent in &self.agents {
            if agent.spec.runtime == HUMAN_RUNTIME || naming.folded(agent) {
                continue;
            }
            let live = agent.is_present(now);
            let raw_standing = self.standing(agent);
            let DockPresence::Shown { standing, .. } =
                dock_presence(raw_standing, live, agent.finished_at, now)
            else {
                continue;
            };
            let decision = self.readiness_decision(agent);
            let (_, wait_key, _) = self.dock_wait_for(agent, standing, &decision, now);
            if let Some(key) = wait_key {
                waits.push((agent.id.to_string(), key));
            }
        }
        waits
    }

    fn dock_wait_for(
        &self,
        agent: &AgentRecord,
        standing: Standing,
        decision: &agentdocker_core::readiness::Decision,
        now: chrono::DateTime<Utc>,
    ) -> (Option<WaitCard>, Option<String>, i64) {
        let id = agent.id.as_str();
        match standing {
            Standing::NeedsYou(Need::Question) => {
                let oldest = self
                    .questions
                    .iter()
                    .filter(|q| q.from == id && !q.expired(now))
                    .min_by_key(|q| q.asked_at);
                let Some(q) = oldest else {
                    return (None, None, agent.created_at.timestamp_millis());
                };
                let special = matches!(
                    q.presentation,
                    Some(
                        QuestionPresentation::McpUrl { .. }
                            | QuestionPresentation::McpForm { .. }
                            | QuestionPresentation::CodexFiles { .. }
                    )
                );
                let options: Vec<String> = if special {
                    Vec::new()
                } else {
                    q.form.options.iter().map(|o| o.label.clone()).collect()
                };
                let allow_free_text = !special && (options.is_empty() || q.form.allow_other);
                let card = WaitCard::Question(QuestionCard {
                    question_id: q.id.clone(),
                    prompt: q.text.clone(),
                    options,
                    allow_free_text,
                    multi_select: q.form.multi_select,
                    sending: self.sending.contains(&q.id),
                    error: self.shell.answer_errors.get(&q.id).cloned(),
                });
                (
                    Some(card),
                    Some(format!("q:{}", q.id)),
                    q.asked_at.timestamp_millis(),
                )
            }
            Standing::NeedsYou(Need::Prompt) => {
                let (since, summary, detail) = match self.activity.get(id) {
                    Some(Activity::Waiting {
                        since,
                        reason,
                        judged,
                        detail,
                    }) => (
                        since.timestamp_millis(),
                        capitalize(waiting_errand(*reason, judged.is_some())),
                        detail.clone(),
                    ),
                    _ => (
                        agent.created_at.timestamp_millis(),
                        "Waiting for you".to_owned(),
                        None,
                    ),
                };
                let key = format!("p:{since}:{}", detail.as_deref().unwrap_or(""));
                (
                    Some(WaitCard::Prompt(PromptCard { summary, detail })),
                    Some(key),
                    since,
                )
            }
            Standing::NeedsYou(Need::Delivery) => {
                let reason = if let agentdocker_core::readiness::State::ProviderBlocked(kind) =
                    decision.state
                {
                    kind.label().to_owned()
                } else {
                    Need::Delivery.word().to_owned()
                };
                let hint = decision
                    .person_action(&agent.spec.runtime, &agent.spec.name)
                    .unwrap_or_else(|| decision.hint().to_owned());
                let copy_command = decision.command(&agent.spec.runtime);
                let key = format!("d:{reason}:{}", copy_command.as_deref().unwrap_or(""));
                let can_dismiss = !agent.status.is_live();
                (
                    Some(WaitCard::Delivery(DeliveryCard {
                        reason,
                        hint,
                        copy_command,
                        can_dismiss,
                    })),
                    Some(key),
                    agent.created_at.timestamp_millis(),
                )
            }
            _ => (None, None, agent.created_at.timestamp_millis()),
        }
    }

    /// Cycle through available displays for the `Which screen` setting.
    pub(super) fn next_dock_screen(&self) -> DockScreen {
        let displays = crate::agent_dock::displays();
        if displays.len() <= 1 {
            return DockScreen::Primary;
        }
        match &self.settings.dock.screen {
            DockScreen::Primary => {
                displays
                    .into_iter()
                    .find(|d| !d.is_primary)
                    .map_or(DockScreen::Primary, |d| DockScreen::Display {
                        id: d.id,
                        name: d.name,
                    })
            }
            DockScreen::Display { id, .. } => {
                let pos = displays.iter().position(|d| d.id == *id);
                match pos.and_then(|i| displays.get(i + 1)) {
                    Some(next) if !next.is_primary => DockScreen::Display {
                        id: next.id,
                        name: next.name.clone(),
                    },
                    _ => DockScreen::Primary,
                }
            }
        }
    }

    /// Human-readable label for the chosen dock screen in Settings.
    pub(super) fn dock_screen_label(&self) -> String {
        match &self.settings.dock.screen {
            DockScreen::Primary => "Primary screen".to_owned(),
            DockScreen::Display { name, .. } => name.clone(),
        }
    }

    /// Handle one interaction emitted by AgentDocker's dock.
    pub(super) fn handle_dock_action(&mut self, action: DockAction) -> Task<Message> {
        let current_agents = || {
            self.shell
                .dock_shown
                .as_ref()
                .and_then(|o| o.as_ref())
                .map(|m| m.agents.clone())
                .unwrap_or_default()
        };
        match action {
            DockAction::HoverChanged(hovered) => {
                self.shell.dock_ui.hovered = hovered;
                Task::none()
            }
            DockAction::KeyboardFocusChanged(focused) => {
                self.shell.dock_ui.keyboard_focused = focused;
                Task::none()
            }
            DockAction::MainWindowFrontmostChanged(frontmost) => {
                if !self.shell.hidden {
                    self.shell.unfocused = !frontmost;
                }
                Task::none()
            }
            DockAction::ToggleList => {
                let agents = current_agents();
                self.shell.dock_ui.toggle_list(&agents);
                Task::none()
            }
            DockAction::OpenAgentCard(id) => {
                let agents = current_agents();
                self.shell.dock_ui.open_agent_card(id, &agents);
                Task::none()
            }
            DockAction::CloseOverlay => {
                let agents = current_agents();
                self.shell.dock_ui.close_overlay(&agents);
                Task::none()
            }
            DockAction::AnswerChoice { question_id, value } => {
                self.update(Message::AnswerChoice(question_id, value))
            }
            DockAction::AnswerText { question_id, text } => {
                self.shell.answers.insert(question_id.clone(), text);
                self.update(Message::Answer(question_id))
            }
            DockAction::CopyCommand(command) => {
                self.say("Copied command.");
                iced::clipboard::write(command)
            }
            DockAction::DismissDelivery(id) => {
                let agents = current_agents();
                self.shell.dock_ui.close_overlay(&agents);
                self.update(Message::DismissDelivery(id))
            }
            DockAction::OpenSession(id) => {
                let agents = current_agents();
                self.shell.dock_ui.close_overlay(&agents);
                let open = self.update(Message::OpenSession(id));
                let raise = self.raise_window();
                Task::batch([open, raise])
            }
            DockAction::OpenPauseAll => {
                let agents = current_agents();
                self.shell.dock_ui.open_pause_all(&agents);
                Task::none()
            }
            DockAction::ConfirmPauseAll => {
                self.pause_all_from_dock();
                Task::none()
            }
            DockAction::FocusMainWindow => {
                let agents = current_agents();
                self.shell.dock_ui.close_overlay(&agents);
                self.raise_window()
            }
        }
    }

    /// Pause every project that currently has live agents, sending one
    /// `Request::Pause` per project with [`PAUSE_REASON`]. Any refusal is kept
    /// inline on that project in the Pause everything card.
    pub(super) fn pause_all_from_dock(&mut self) {
        if !self.link.is_up() {
            return;
        }
        let mut targets: BTreeMap<String, agentdocker_core::ProjectId> = BTreeMap::new();
        for agent in &self.agents {
            if agent.spec.runtime == HUMAN_RUNTIME || !agent.status.is_live() {
                continue;
            }
            if let Some(project) = agent.project.as_ref() {
                let root = project.root.display().to_string();
                targets.entry(root).or_insert_with(|| project.id());
            }
        }
        for (root, project_id) in targets {
            if self.pauses.iter().any(|p| p.project == project_id) {
                continue;
            }
            let control = self.pause_states.entry(root.clone()).or_default();
            if control.pending.is_some() {
                continue;
            }
            let request = PauseRequest {
                id: MessageId::generate(),
                project: root.clone(),
                action: PauseAction::Pause,
            };
            control.pending = Some(request.clone());
            control.error = None;
            self.shell.dock_ui.pause_errors.remove(&root);
            self.shell.dock_ui.pause_pending.insert(root);
            self.send(Cmd::Pause {
                request,
                reason: PAUSE_REASON.to_owned(),
            });
        }
    }

    /// Synchronise AgentDocker's native dock when its derived model changes,
    /// and arm a single non-polling expiry timer when an ended session within
    /// the 24-hour dock window will age out.
    pub(super) fn sync_agent_dock(&mut self) -> Task<Message> {
        let now = Utc::now();
        let (wanted, soonest_expiry) = if self.dock_wanted() {
            let (model, expiry) = self.build_dock_model_at(now);
            (Some(model), expiry)
        } else {
            if self.dock_enabled() && self.main_window_frontmost() {
                // Any need arriving while AgentDocker's own window is in front
                // shows in the window as today and must not auto-open a dock
                // card when the person later switches away.
                let waits = self.active_dock_waits(now);
                self.shell.dock_ui.suppress_waits(&waits);
            }
            (None, None)
        };

        if self.shell.dock_shown.as_ref() != Some(&wanted) {
            crate::agent_dock::sync(wanted.as_ref());
            self.shell.dock_shown = Some(wanted);
        }

        match soonest_expiry {
            None => {
                self.shell.dock_expiry_armed = None;
                Task::none()
            }
            Some(exp) if self.shell.dock_expiry_armed == Some(exp) => Task::none(),
            Some(exp) => {
                self.shell.dock_expiry_armed = Some(exp);
                let wait = (exp - now).to_std().unwrap_or(std::time::Duration::ZERO)
                    + std::time::Duration::from_secs(1);
                Task::perform(
                    async move {
                        tokio::time::sleep(wait).await;
                    },
                    move |()| Message::DockExpiry(exp),
                )
            }
        }
    }
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}
