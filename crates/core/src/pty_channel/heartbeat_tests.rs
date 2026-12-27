use super::*;
use crate::readiness::{self, State};
use crate::{AdapterContact, AdapterKind, AgentSpec, AgentStatus, RecipientReadiness, SendIssue};

const WRAPPER: PtyChannelSurface = PtyChannelSurface::TerminalWrapper;

fn state(surface: PtyChannelSurface, screen: PtyScreenObservation) -> PtyChannelReport {
    PtyChannelReport::State {
        surface,
        screen,
        typing_until: None,
        idle_since: None,
    }
}

fn session(start: DateTime<Utc>, surface: PtyChannelSurface) -> AgentRecord {
    let mut agent = AgentRecord::new(
        AgentSpec {
            name: "atlas".into(),
            runtime: "antigravity".into(),
            ..Default::default()
        },
        false,
        start,
    );
    agent.status = AgentStatus::Running;
    agent.process_started_at = Some(start);
    agent.pty_channel = Some(PtyChannelRecord::new(start, surface, start));
    agent
}

// Even with every other gate open, outstanding mail cannot prompt a wake
// while the last picture of an empty composer is being redrawn.
fn wake(tracker: &ComposerTracker, now: DateTime<Utc>) -> WakeDecision {
    decide_wake(
        &PtyLifecycle::Idle,
        PtyTurnEnd::Allow,
        tracker,
        None,
        false,
        false,
        true,
        now,
    )
}

#[test]
fn a_five_minute_redraw_preserves_the_receivers_word_but_never_wakes() {
    for surface in [WRAPPER, PtyChannelSurface::Supervised] {
        for receiving in [false, true] {
            let start = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
            let mut agent = session(start, surface);
            let mut tracker = ComposerTracker::new(100, 28);
            tracker.feed(
                include_bytes!("../../tests/fixtures/agy_1_5_21/idle_100x28.bin"),
                start,
            );
            let first = start + COMPOSER_SETTLE;
            let mut clock = PtyReportClock::default();
            let idle = clock
                .on_tick(surface, &tracker, None, true, false, first)
                .unwrap();
            clock.sent(&idle, first);
            let pty = agent.pty_channel.as_mut().unwrap();
            pty.apply_report(idle, first, true, None);
            assert_eq!(pty.idle_since, Some(start));
            let receipt = receiving.then_some(first);
            pty.received_at = receipt;
            let mut beats = 0;
            for tick in 1..=3000 {
                let now = first + Duration::milliseconds(100 * tick);
                tracker.feed(b"\x1b[?25h", now);
                if let Some(report) = clock.on_tick(surface, &tracker, None, false, false, now) {
                    assert_eq!(report, state(surface, PtyScreenObservation::Unsettled));
                    assert_eq!(tick % 300, 0);
                    beats += 1;
                    clock.sent(&report, now);
                    let pty = agent.pty_channel.as_mut().unwrap();
                    pty.apply_report(report, now, true, None);
                    assert_eq!(pty.received_at, receipt);
                    assert_eq!(pty.idle_since, None);
                    assert_eq!(pty.unrecognised_since, None);
                    assert!(pty.paused.is_none());
                }
                let decision = readiness::decide(&agent, now, None);
                assert_eq!(decision.state, State::Ready { receiving });
                assert_eq!(
                    decision.state.words(&agent, now),
                    if receiving {
                        "Receiving messages"
                    } else {
                        "Ready for messages"
                    }
                );
                assert!(RecipientReadiness::from_decision(&agent, &decision).is_none());
                assert_eq!(wake(&tracker, now), WakeDecision::Hold);
            }
            assert_eq!(beats, 10);
            let last = first + Duration::minutes(5);
            assert_eq!(
                wake(&tracker, last + Duration::milliseconds(149)),
                WakeDecision::Hold
            );
            assert_eq!(
                wake(&tracker, last + COMPOSER_SETTLE),
                WakeDecision::InjectWake
            );
            let settled = clock.on_tick(
                surface,
                &tracker,
                None,
                false,
                false,
                last + COMPOSER_SETTLE,
            );
            assert!(matches!(
                settled,
                Some(PtyChannelReport::State {
                    screen: PtyScreenObservation::EmptyIdle,
                    idle_since: Some(at), ..
                }) if at == last
            ));

            // The receiver stops before it can send that observation.
            // A hook or MCP contact does not count as a receiver report.
            for adapter in [AdapterKind::Mcp, AdapterKind::Hooks] {
                agent.adapter_contacts.insert(
                    adapter,
                    AdapterContact {
                        process_started_at: start,
                        observed_at: last + Duration::seconds(89),
                    },
                );
            }
            assert_eq!(
                readiness::decide(&agent, last + Duration::seconds(89), None).state,
                State::Ready { receiving }
            );
            let stale = readiness::decide(&agent, last + Duration::seconds(90), None);
            assert_eq!(stale.state, State::Silent);
            assert_eq!(
                RecipientReadiness::from_decision(&agent, &stale)
                    .unwrap()
                    .issue,
                SendIssue::ReceiverSilent
            );
        }
    }
}

#[test]
fn five_minutes_of_redraws_before_the_first_match_never_imply_readiness_or_a_wake() {
    for surface in [WRAPPER, PtyChannelSurface::Supervised] {
        for had_turn in [false, true] {
            let start = DateTime::UNIX_EPOCH;
            let mut agent = session(start, surface);
            agent.managed = surface == PtyChannelSurface::Supervised;
            // Even a known conversation must not get plain-launch advice.
            agent.spec.workdir = Some("/work/project".into());
            agent.project = Some(crate::ProjectRef::directory("/work/project"));
            agent
                .spec
                .labels
                .insert("session_id".into(), "redraw".into());
            if had_turn {
                agent.adapter_contacts.insert(
                    AdapterKind::Hooks,
                    AdapterContact {
                        process_started_at: start,
                        observed_at: start,
                    },
                );
            }
            let (expected, words, fix) = if had_turn {
                (
                    State::WaitsForPrompt,
                    "Messages may wait for its next prompt",
                    readiness::Fix::None,
                )
            } else {
                (
                    State::AwaitsFirstPrompt,
                    "Waiting for its first prompt · type \"ready\"",
                    readiness::Fix::TypeFirstPrompt,
                )
            };
            let mut clock = PtyReportClock::default();
            let mut tracker = ComposerTracker::new(100, 28);
            for tick in 0..=3000 {
                let now = start + Duration::milliseconds(tick * 100);
                tracker.feed(b"\x1b[?25h", now);
                let report = clock.on_tick(surface, &tracker, None, true, false, now);
                // The initial report and exactly ten renewals.
                assert_eq!(report.is_some(), tick % 300 == 0);
                let pty = agent.pty_channel.as_mut().unwrap();
                if let Some(report) = report {
                    assert_eq!(report, state(surface, PtyScreenObservation::Unsettled));
                    clock.sent(&report, now);
                    pty.apply_report(report, now, true, None);
                }
                assert!(pty.current_for(Some(start), now));
                assert_eq!(
                    pty.reported_at,
                    now - Duration::milliseconds((tick % 300) * 100)
                );
                assert!(!pty.has_matched_idle);
                assert!(pty.unrecognised_since.is_none() && pty.idle_since.is_none());
                assert!(pty.received_at.is_none() && pty.paused.is_none());
                assert_eq!(
                    crate::InputReadiness::for_agent(&agent, now),
                    crate::InputReadiness::Unverified
                );
                let d = readiness::decide(&agent, now, None);
                assert_eq!(d.state, expected);
                assert_eq!(d.state.words(&agent, now), words);
                assert_eq!(d.fix, fix);
                let sent = RecipientReadiness::from_decision(&agent, &d).unwrap();
                assert_eq!(sent.issue, SendIssue::NoReceiver);
                assert_eq!(sent.label(), words);
                assert_eq!(wake(&tracker, now), WakeDecision::Hold);
            }
        }
    }
}

#[test]
fn a_heartbeat_neither_starts_resets_nor_completes_the_recognition_clock() {
    let start = DateTime::UNIX_EPOCH;
    let mut pty = PtyChannelRecord::new(start, WRAPPER, start);
    let moving = state(WRAPPER, PtyScreenObservation::Unsettled);
    pty.apply_report(moving.clone(), start, true, None);
    assert!(!pty.has_matched_idle);
    assert_eq!(pty.unrecognised_since, None);
    let rejected = state(WRAPPER, PtyScreenObservation::Unrecognised);
    let since = start + Duration::seconds(1);
    pty.apply_report(rejected.clone(), since, true, None);
    let later = since + Duration::seconds(30);
    pty.apply_report(moving.clone(), later, true, None);
    assert_eq!(pty.unrecognised_since, Some(since));
    assert!(pty.paused.is_none());
    pty.apply_report(rejected, later + COMPOSER_SETTLE, true, None);
    pty.apply_report(moving, later + Duration::seconds(30), true, None);
    assert!(!pty.suppresses_standby(Some(start), later + Duration::seconds(30)));
    assert_eq!(pty.paused.unwrap().kind, PtyPauseKind::ComposerUnrecognised);
}

#[test]
fn unsettled_replaces_a_draft_observation_without_authorising_input() {
    let now = DateTime::UNIX_EPOCH;
    let mut agent = session(now, WRAPPER);
    agent.pty_channel.as_mut().unwrap().apply_report(
        state(WRAPPER, PtyScreenObservation::DraftPresent),
        now,
        true,
        None,
    );
    assert_eq!(
        readiness::decide(&agent, now, None).state,
        State::HeldForDraft
    );
    let later = now + Duration::seconds(30);
    let mut tracker = ComposerTracker::new(80, 24);
    tracker.feed(b"\x1b[", now);
    let report = PtyReportClock::default()
        .on_tick(WRAPPER, &tracker, None, true, false, later)
        .unwrap();
    agent
        .pty_channel
        .as_mut()
        .unwrap()
        .apply_report(report, later, true, None);
    assert_eq!(
        readiness::decide(&agent, later, None).state,
        State::Ready { receiving: false }
    );
    assert_eq!(wake(&tracker, later), WakeDecision::Hold);
    assert!(!should_clear_timed_out_wake(&tracker, now, None, later));
    agent.process_started_at = Some(later);
    assert!(!matches!(
        readiness::decide(&agent, later, None).state,
        State::Ready { .. }
    ));
}

#[test]
fn old_and_new_owners_share_the_state_envelope() {
    #[derive(Deserialize, Debug, PartialEq)]
    #[serde(rename_all = "snake_case")]
    enum OldScreen {
        Unseen,
        EmptyIdle,
        DraftPresent,
        Unrecognised,
        #[serde(other)]
        Unknown,
    }
    #[derive(Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum OldReport {
        State {
            surface: PtyChannelSurface,
            screen: OldScreen,
        },
    }

    let wire = serde_json::to_value(state(WRAPPER, PtyScreenObservation::Unsettled)).unwrap();
    assert_eq!(wire["screen"], "unsettled");
    let OldReport::State { surface, screen } = serde_json::from_value(wire).unwrap();
    assert_eq!(surface, WRAPPER);
    assert_eq!(screen, OldScreen::Unknown);
    let legacy = r#"{"kind":"state","screen":"empty_idle","surface":"terminal_wrapper"}"#;
    assert_eq!(
        serde_json::from_str::<PtyChannelReport>(legacy).unwrap(),
        state(WRAPPER, PtyScreenObservation::EmptyIdle)
    );
}
