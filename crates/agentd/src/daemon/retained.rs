//! A pause belongs to one receiver generation and one pending message.
//! The stored change of that pair, never a poll, prompts notices.
use super::*;
use agentdocker_core::{NotificationTarget, conversation::DAEMON, input::RetainedInput};

impl State {
    /// The initial notice goes to senders already waiting. Later senders
    /// learn of the hold in SendReadiness. At resume the queue includes
    /// those later senders too. The held sender may already have left it.
    pub(super) fn retained_notices(
        &mut self,
        record: &AgentRecord,
        head: &RetainedInput,
        received: Option<bool>,
    ) {
        let session = &record.spec.name;
        if received.is_none()
            && let Some(notifier) = &self.notifier
        {
            let _ = notifier.try_send(humans::Notice {
                from: session.clone(),
                kind: "delivery".into(),
                text: format!(
                    "{session} needs you to review a message from {}. Delivery is paused.",
                    self.display_name(&head.from)
                ),
                target: NotificationTarget {
                    review_delivery: true,
                    message: head.message.clone(),
                    agent: record.id.clone(),
                    project: record.project.as_ref().map(ProjectRef::id),
                    channel: None,
                },
            });
        }

        let mut senders = BTreeMap::new();
        for (from, message) in std::iter::once((&head.from, &head.message)).chain(
            self.inboxes
                .get(&record.id)
                .into_iter()
                .flatten()
                .map(|m| (&m.from, &m.id)),
        ) {
            if from == DAEMON || from == agentdocker_core::HUMAN {
                continue;
            }
            let sender = self
                .registry
                .canonical_id(&AgentId::from(from.as_str()))
                .clone();
            if sender != record.id
                && self
                    .registry
                    .get(&sender)
                    .is_some_and(|a| a.status.is_live() && !humans::is_human(a))
            {
                senders.entry(sender).or_insert_with(|| message.clone());
            }
        }
        for (sender, message) in senders {
            let held = message == head.message;
            let text = match received {
                None if held => format!(
                    "Delivery to {session} is unconfirmed. The person must review your message in AgentDocker. Do not send it again."
                ),
                None => format!(
                    "Your message to {session} is waiting behind one whose delivery is unconfirmed. The person must review delivery in AgentDocker. Do not send it again."
                ),
                Some(false) if held => format!(
                    "The person read your message to {session}. Whether the session received it is unknown. Delivery has resumed. Do not send it again."
                ),
                Some(true) if held => {
                    format!("{session} received your message. Delivery has resumed.")
                }
                Some(_) => format!(
                    "Delivery to {session} has resumed. Your queued messages are being delivered."
                ),
            };
            let _ = self.send(DAEMON.to_owned(), Destination::Agent(sender), "notice".into(),
                json!({"text": text, "agent": record.id, "reason": if received.is_some() { "delivery_resumed" } else { "delivery_retained" }}),
                Some(message));
        }
    }
}
