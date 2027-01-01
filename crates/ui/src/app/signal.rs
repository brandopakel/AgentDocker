//! One readiness signal for the Agents list and both Chat rosters.
//! Its containing row supplies the words and the accessible name.
use super::{Message, send_readiness::Readiness, style};
use agentdocker_core::readiness::State;
use iced::{
    Element,
    widget::{Space, container, row},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lamp {
    Red,
    Amber,
    Green,
    Dark,
}

/// No fallback. Each new readiness needs both words and an explicit lens.
pub(super) fn lamp(readiness: Readiness, pending: bool) -> Lamp {
    match readiness {
        Readiness::Decided(State::Ready { .. } | State::StandingBy) => Lamp::Green,
        Readiness::Sending
        | Readiness::Unavailable
        | Readiness::Decided(
            State::AwaitsCheckIn
            | State::AwaitsFirstPrompt
            | State::AwaitsChannelConsent
            | State::WaitsForPrompt
            | State::HeldForTyping
            | State::HeldForDraft
            | State::PauseUnreached
            | State::ResumeUnreached
            | State::WaitingTurnEnd,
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

pub(super) fn lamps(readiness: Readiness, pending: bool) -> Element<'static, Message> {
    let lamp = lamp(readiness, pending);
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
    container(lenses)
        .padding([6, 8])
        .style(|_| container::Style {
            background: Some(style::INK.into()),
            border: iced::Border::default().rounded(12),
            ..Default::default()
        })
        .into()
}
