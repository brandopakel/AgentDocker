//! Readback is a private exchange with the bound receiver, through the CLI
//! installed beside this app. Nothing on a notification or status wire can
//! supply a confirmation. Closing a review invalidates its actions and replies.
use super::*;
use agentdocker_core::ProviderGeneration;
use iced::{
    Element, Fill, Task,
    widget::{column, container, scrollable, text},
};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

#[derive(Clone, PartialEq, Eq)]
struct Target {
    agent: String,
    provider: ProviderGeneration,
    message: MessageId,
    from: String,
}

impl Target {
    fn of(record: &AgentRecord) -> Option<Self> {
        let head = record
            .input_delivery
            .as_ref()?
            .retained_for(record.process_started_at)?;
        let provider = &record.input_binding.as_ref()?.provider;
        (record.status.is_live()
            && record.process_started_at == Some(provider.process.started_at)
            && record.pid == Some(provider.process.pid))
        .then(|| Self {
            agent: record.id.to_string(),
            provider: provider.clone(),
            message: head.message.clone(),
            from: head.from.clone(),
        })
    }

    fn preview(&self, bytes: &[u8]) -> Option<Preview> {
        let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let pending = &value["pending"];
        let envelope = &pending["envelope"];
        if value["agent"] != self.agent
            || value["provider"] != serde_json::to_value(&self.provider).ok()?
            || pending["message"] != self.message.as_str()
            || envelope["id"] != self.message.as_str()
            || envelope["from"] != self.from
            || envelope.get("payload").is_none()
        {
            return None;
        }
        let confirmation = pending["confirmation"]
            .as_str()
            .filter(|digest| {
                pending["next"]["can_read_back"] == true
                    && pending["hook_offer"] == true
                    && pending["native_receipt"].is_null()
                    && pending["manual_read"].is_null()
                    && digest.len() == 64
                    && digest.bytes().all(|b| b.is_ascii_hexdigit())
            })
            .map(str::to_owned);
        Some(Preview {
            envelope: serde_json::to_string_pretty(envelope).ok()?,
            confirmation,
        })
    }
}

#[derive(Clone)]
pub struct Preview {
    envelope: String,
    confirmation: Option<String>,
}

impl std::fmt::Debug for Preview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Private delivery preview")
    }
}

#[derive(Clone, Debug)]
pub enum Update {
    Loaded(u64, Option<Preview>),
    Copy(u64),
    Confirm(u64),
    Finished(u64, bool),
}

#[derive(Default)]
pub(super) struct State {
    serial: u64,
    review: Option<(Target, Step)>,
}

enum Step {
    Loading,
    Showing(Preview),
    Saving,
    Recorded,
    Failed,
}

impl State {
    pub(super) fn clear(&mut self) {
        self.review = None;
    }

    fn begin(&mut self, target: Target) -> u64 {
        self.serial += 1;
        self.review = Some((target, Step::Loading));
        self.serial
    }

    fn apply(&mut self, update: Update, automated: bool) -> Option<Action> {
        let (target, step) = self.review.as_mut()?;
        match update {
            Update::Loaded(version, preview)
                if version == self.serial && matches!(step, Step::Loading) =>
            {
                *step = preview.map_or(Step::Failed, Step::Showing);
            }
            Update::Copy(version) if version == self.serial => {
                if let Step::Showing(preview) = step {
                    return Some(Action::Copy(preview.envelope.clone()));
                }
            }
            Update::Confirm(version) if !automated && version == self.serial => {
                if let Step::Showing(preview) = step {
                    let digest = preview.confirmation.take()?;
                    *step = Step::Saving;
                    return Some(Action::Confirm(target.clone(), digest));
                }
            }
            Update::Finished(version, ok)
                if version == self.serial && matches!(step, Step::Saving) =>
            {
                *step = if ok { Step::Recorded } else { Step::Failed };
            }
            _ => {}
        }
        None
    }
}

enum Action {
    Copy(String),
    Confirm(Target, String),
}

/// Pass the digest on stdin once. Never put it on a button, in argv, in
/// the window's status or in an error. Never retry a lost response.
async fn request(
    home: std::path::PathBuf,
    socket: std::path::PathBuf,
    target: &Target,
    digest: Option<String>,
) -> Option<Vec<u8>> {
    let mut command = tokio::process::Command::new(shell::sibling_cli().ok()?);
    command
        .env("AGENTDOCKER_HOME", home)
        .env("AGENTDOCKER_SOCKET", socket)
        .args(["codex-queue-resolve", "--agent", &target.agent])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if digest.is_some() {
        command.stdin(Stdio::piped()).args([
            "--message",
            target.message.as_str(),
            "--confirm-read",
            "-",
            "--note",
            "I read the retained message in AgentDocker.",
        ]);
    }
    tokio::time::timeout(Duration::from_secs(100), async {
        let mut child = command.spawn().ok()?;
        if let Some(digest) = digest {
            let mut pipe = child.stdin.take()?;
            pipe.write_all(digest.as_bytes()).await.ok()?;
        }
        let output = child.wait_with_output().await.ok()?;
        (output.status.success() && !output.stdout.is_empty()).then_some(output.stdout)
    })
    .await
    .ok()?
}

impl App {
    fn retained_target(&self) -> Option<Target> {
        let id = self.shell.selected.as_deref()?;
        Target::of(self.agents.iter().find(|agent| agent.id.as_str() == id)?)
    }

    pub(super) fn check_recovery(&mut self) {
        if let Some((target, _)) = &self.shell.recovery.review
            && (self.screen != Screen::Agents
                || !self.link.is_up()
                || !self.shell.review_delivery
                || self.retained_target().as_ref() != Some(target))
        {
            self.shell.recovery.clear();
            self.shell.review_delivery = false;
        }
    }

    pub(super) fn open_recovery(&mut self) -> Task<Message> {
        let Some(target) = self.retained_target() else {
            return Task::none();
        };
        let serial = self.shell.recovery.begin(target.clone());
        let Some(client) = &self.client else {
            return Task::none();
        };
        let home = self.home.clone();
        let socket = client.socket().to_owned();
        Task::perform(
            async move {
                let bytes = request(home, socket, &target, None).await?;
                target.preview(&bytes)
            },
            move |value| Message::Recovery(Update::Loaded(serial, value)),
        )
    }

    pub(super) fn recover(&mut self, update: Update) -> Task<Message> {
        self.check_recovery();
        match self.shell.recovery.apply(update, self.smoke.is_some()) {
            Some(Action::Copy(envelope)) => {
                let clear = self.mark_copied("copy-retained");
                Task::batch([iced::clipboard::write(envelope), clear])
            }
            Some(Action::Confirm(target, digest)) => {
                let serial = self.shell.recovery.serial;
                let Some(client) = &self.client else {
                    return Task::none();
                };
                let socket = client.socket().to_owned();
                let home = self.home.clone();
                Task::perform(
                    async move { request(home, socket, &target, Some(digest)).await.is_some() },
                    move |ok| Message::Recovery(Update::Finished(serial, ok)),
                )
            }
            None => Task::none(),
        }
    }

    pub(super) fn recovery_panel(&self) -> Element<'_, Message> {
        use crate::controls::button;
        let state = &self.shell.recovery;
        let version = state.serial;
        match state.review.as_ref().map(|(_, step)| step) {
            Some(Step::Showing(preview)) => {
                let body = view::said(
                    "retained-message",
                    preview.envelope.clone(),
                    text(&preview.envelope)
                        .size(14)
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph),
                );
                let copied = self.is_copied("copy-retained");
                let mut panel = column![
                    container(scrollable(body).width(Fill)).max_height(260),
                    button(
                        "copy-retained",
                        if copied { "Copied" } else { "Copy message" },
                        Some(Message::Recovery(Update::Copy(version))),
                        false
                    ),
                ]
                .spacing(10)
                .width(Fill);
                if preview.confirmation.is_some() {
                    let words = "This marks this message as read by you. Delivery of the rest continues. Nothing is sent again. Whether the session received it is unknown.";
                    panel = panel
                        .push(view::said("readback-effect", words, text(words).size(14)))
                        .push(button(
                            "confirm-readback",
                            "I read this message. Resume delivery",
                            (self.smoke.is_none() && self.link.is_up())
                                .then_some(Message::Recovery(Update::Confirm(version))),
                            false,
                        ));
                } else {
                    panel = panel.push(text("This message cannot be marked as read right now."));
                }
                panel.into()
            }
            Some(Step::Loading) => text("Reading the retained message…").into(),
            Some(Step::Saving) => text("Recording that you read this message…").into(),
            Some(Step::Recorded) => text("Marked as read by you.").into(),
            Some(Step::Failed) | None => {
                text("Delivery could not be verified. Close and reopen the review to check again.")
                    .into()
            }
        }
    }
}

#[cfg(test)]
pub(super) fn paused_receiver() -> AgentRecord {
    use agentdocker_core::{
        AgentSpec, AgentStatus, InputBinding, InputDelivery, ProcessIdentity, input::RetainedInput,
    };
    let now = Utc::now();
    let mut record = AgentRecord::new(
        AgentSpec {
            name: "reader".into(),
            runtime: "codex".into(),
            ..Default::default()
        },
        false,
        now,
    );
    let process = ProcessIdentity {
        pid: 31,
        started_at: now,
    };
    record.status = AgentStatus::Running;
    record.pid = Some(process.pid);
    record.process_started_at = Some(now);
    record.input_binding = Some(InputBinding {
        provider: ProviderGeneration {
            process: process.clone(),
            session: "turns".into(),
            profile: "profile".into(),
        },
        controller: process,
        controller_since: now,
        token_sha256: "test".into(),
        bound_at: now,
        controller_generations: 1,
        uncertain: Vec::new(),
        launch: None,
        restart: Default::default(),
    });
    record.input_delivery = Some(InputDelivery {
        retained: Some(RetainedInput {
            message: MessageId::from("held".to_owned()),
            from: "writer".into(),
        }),
        process_started_at: now,
        paused: true,
        pause_reason: Some("unconfirmed".into()),
        reported_at: now,
        received: None,
        received_at: None,
        typing_until: None,
    });
    record
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::view::testing::seen;
    use serde_json::{Value, json};

    fn fake_service(target: &Target) -> Value {
        json!({"agent":target.agent,"provider":target.provider,"pending":{
            "message":"held","envelope":{"id":"held","from":"writer","payload":{"text":"complete\nprivate message"},"links":[{"kind":"path","target":"some/file"}]},
            "confirmation":"a".repeat(64),"hook_offer":true,"native_receipt":null,"manual_read":null,
            "next":{"can_read_back":true}
        }})
    }

    #[test]
    fn a_preview_belongs_to_one_generation_and_only_an_explicit_person_action_uses_it_once() {
        let target = Target::of(&paused_receiver()).unwrap();
        let reply = fake_service(&target);
        let load = |data: &Value| target.preview(&serde_json::to_vec(data).unwrap());
        for field in [
            "/agent",
            "/provider/session",
            "/pending/message",
            "/pending/envelope/id",
            "/pending/envelope/from",
        ] {
            let mut other = reply.clone();
            *other.pointer_mut(field).unwrap() = "changed".into();
            assert!(load(&other).is_none());
        }
        for field in [
            "/pending/next/can_read_back",
            "/pending/hook_offer",
            "/pending/confirmation",
            "/pending/native_receipt",
            "/pending/manual_read",
        ] {
            let mut blocked = reply.clone();
            *blocked.pointer_mut(field).unwrap() = false.into();
            assert!(load(&blocked).unwrap().confirmation.is_none());
        }
        let mut state = State::default();
        let old = state.begin(target.clone());
        state.clear();
        let now = state.begin(target.clone());
        assert!(
            state
                .apply(Update::Loaded(old, load(&reply)), false)
                .is_none()
        );
        assert!(state.apply(Update::Confirm(now), false).is_none());
        let update = Update::Loaded(now, load(&reply));
        let debug = format!("{update:?}");
        assert!(!debug.contains("private") && !debug.contains(&"a".repeat(64)));
        assert!(state.apply(update, false).is_none());
        let Some(Action::Copy(text)) = state.apply(Update::Copy(now), false) else {
            panic!()
        };
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            reply["pending"]["envelope"]
        );
        assert!(state.apply(Update::Confirm(now), true).is_none());
        assert!(state.apply(Update::Confirm(old), false).is_none());
        let Some(Action::Confirm(chosen, digest)) = state.apply(Update::Confirm(now), false) else {
            panic!()
        };
        assert!(chosen == target);
        assert_eq!(digest, "a".repeat(64));
        assert!(state.apply(Update::Confirm(now), false).is_none());
        assert!(state.apply(Update::Finished(now, false), false).is_none());
        assert!(state.apply(Update::Confirm(now), false).is_none());
    }

    /// Do not run any desktop task. The only reply comes from fake_service.
    #[test]
    fn a_notification_can_only_open_the_matching_review_and_never_confirm_it() {
        let (tx, commands) = queue::channel();
        let (_, rx) = sync_channel(MESSAGE_CAPACITY);
        let mut app = App::bare(tx, rx);
        app.link.open();
        let dir = tempfile::tempdir().unwrap();
        app.home = dir.path().to_owned();
        let socket = app.home.join("agentd.sock");
        app.client = Some(Arc::new(Client::isolated(socket.clone())));
        let receiver = paused_receiver();
        let target = Target::of(&receiver).unwrap();
        let mut action = agentdocker_host::notify::Action {
            home: app.home.clone(),
            socket,
            target: agentdocker_core::NotificationTarget {
                review_delivery: true,
                message: MessageId::from("old".to_owned()),
                agent: receiver.id.clone(),
                project: None,
                channel: None,
            },
        };
        app.agents.push(receiver);
        let open =
            |action| Message::Notification(crate::notification_route::Activation::Open(action));
        let _ = app.update(open(action.clone()));
        assert!(app.shell.recovery.review.is_none());
        action.target.message = target.message.clone();
        let _ = app.update(open(action));
        assert_eq!(app.shell.selected.as_deref(), Some(target.agent.as_str()));
        assert!(app.shell.review_delivery);
        assert!(matches!(
            app.shell.recovery.review,
            Some((_, Step::Loading))
        ));
        assert!(
            !commands
                .try_iter()
                .any(|c| matches!(c, Cmd::SessionLog(..)))
        );
        let serial = app.shell.recovery.serial;
        let reply = target.preview(&serde_json::to_vec(&fake_service(&target)).unwrap());
        let _ = app.update(Message::Recovery(Update::Loaded(serial, reply)));
        let panel = seen(app.recovery_panel());
        assert!(panel.reads("private message") && panel.reads("some/file"));
        assert!(!panel.reads(&"a".repeat(64)));
        assert!(panel.control("copy-retained").unwrap().3);
        assert!(panel.control("confirm-readback").unwrap().3);
        assert!(matches!(
            app.shell.recovery.review,
            Some((_, Step::Showing(_)))
        ));
        app.agents[0]
            .input_binding
            .as_mut()
            .unwrap()
            .provider
            .session = "different".into();
        app.check_recovery();
        assert!(app.shell.recovery.review.is_none());
        assert!(!app.shell.review_delivery);
    }
}
