use super::*;
use crate::codex_input::external::{ledger::Phase, testing};
use std::cell::Cell;

fn request() -> Request {
    let pid = std::process::id();
    Request {
        protocol: PROTOCOL,
        scope: Scope::Root,
        expires_ms: monotonic_millis().unwrap() + 3000,
        process: ProcessIdentity {
            pid,
            started_at: procinfo::start_time(pid).unwrap(),
        },
        event: "PreToolUse".into(),
        session: "thread".into(),
        nonce: "a".repeat(32),
    }
}

#[tokio::test]
async fn mixed_protocols_give_no_context_and_no_offer_in_either_direction() {
    let mut req = request();
    req.protocol = 2;
    let (mut hook, mut receiver) = ipc::pair().await.unwrap();
    send(&mut hook, &req).await.unwrap();
    assert!(
        authenticated_request(&mut receiver)
            .await
            .unwrap()
            .is_none()
    );
    let old: serde_json::Value =
        serde_json::from_slice(&frame(&mut hook, 256).await.unwrap()).unwrap();
    assert_eq!(old["nonce"], req.nonce);
    assert!(old["context"].is_null());

    // The previous receiver reads the request and closes on protocol != 2.
    let (mut hook, mut receiver) = ipc::pair().await.unwrap();
    let old = async move {
        let req: Request =
            serde_json::from_slice(&frame(&mut receiver, 2048).await.unwrap()).unwrap();
        assert_ne!(req.protocol, 2);
        drop(receiver);
    };
    let req = request();
    let (reply, ()) = tokio::join!(exchange(&mut hook, &req), old);
    assert_eq!(reply.unwrap(), None);
}

#[tokio::test]
async fn a_new_hook_answers_the_probe_and_reads_the_final_context() {
    let req = request();
    let (mut hook, mut receiver) = ipc::pair().await.unwrap();
    let server = async {
        let incoming = authenticated_request(&mut receiver).await.unwrap().unwrap();
        send(&mut receiver, &incoming.reply(Kind::Probe))
            .await
            .unwrap();
        assert!(matches!(
            receive(&mut receiver, &incoming, 256).await.unwrap(),
            Kind::Ready
        ));
        send(
            &mut receiver,
            &incoming.reply(Kind::Context("test input".into())),
        )
        .await
        .unwrap();
    };
    let (reply, ()) = tokio::join!(exchange(&mut hook, &req), server);
    assert_eq!(reply.unwrap().as_deref(), Some("test input"));
}

#[test]
fn a_rejected_fresh_offer_never_publishes_a_prepared_attempt() {
    let w = testing::world(false, false, true);
    let mut ledger = w.ledger();
    let before = w.stored();
    let message = w.message("one");
    let invalid = ledger::HookOffer {
        request: "request".into(),
        context: "another".into(),
        transcript: None,
    };
    assert!(ledger.prepare_hook(&message, None, invalid).is_err());
    assert_eq!(ledger.phase(), Phase::Empty);
    assert_eq!(w.stored(), before);
}

#[tokio::test]
async fn hook_requires_a_matching_probe_before_accepting_content() {
    let req = request();
    for wrong_nonce in [true, false] {
        let (mut hook, mut receiver) = ipc::pair().await.unwrap();
        let server = async {
            let _ = frame(&mut receiver, 2048).await.unwrap();
            let reply = if wrong_nonce {
                Reply {
                    nonce: "b".repeat(32),
                    kind: Kind::Probe,
                }
            } else {
                req.reply(Kind::Context("premature".into()))
            };
            send(&mut receiver, &reply).await.unwrap();
        };
        let (reply, ()) = tokio::join!(exchange(&mut hook, &req), server);
        assert!(reply.is_err());
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    GoneBefore,
    GoneAtProbe,
    WrongNonce,
    TooLate,
    LateReady,
    GoneAfter,
    DeleteFalse,
    DeleteTimeout,
    Complete,
}

async fn attempt(native: bool, case: Case) {
    let w = testing::world(false, false, true);
    let mut ledger = w.ledger();
    let envelope = w.message("private test input");
    let phase = if native { Phase::Queued } else { Phase::Empty };
    testing::take_to(&mut ledger, &envelope, phase);
    let before = w.stored();
    let message = envelope.id.clone();
    let text = ledger::input(&envelope).unwrap();
    let sessions = w.home.join("sessions");
    std::fs::create_dir(&sessions).unwrap();
    let path = sessions.join("transcript.jsonl");
    let meta = json!({"type":"session_meta","payload":{"id":"thread","cwd":w.home}});
    std::fs::write(&path, format!("{meta}\n")).unwrap();
    let candidate = Candidate {
        envelope,
        context: text.clone(),
        transcript: Snapshot::capture(&path, &w.binding).unwrap(),
        route: if native {
            Route::Native("native-entry".into())
        } else {
            Route::Fresh(Some("anchor".into()))
        },
    };
    let req = request();
    let mut trace = Trace::new();
    trace.begin(&message);
    // A paused Tokio clock can jump to the cutoff while the OS still
    // owes a socket readiness notification. Keep this pair on that clock.
    let (mut hook, mut server) = tokio::io::duplex(32 * 1024);
    let start = Instant::now();
    let deadline = start + BUDGET;
    if case == Case::TooLate {
        tokio::time::advance(Duration::from_millis(2000)).await;
    }
    let deletes = Cell::new(0);
    let delete = async |id: String| -> Result<bool> {
        assert_eq!(id, "native-entry");
        deletes.set(deletes.get() + 1);
        if case == Case::DeleteTimeout {
            std::future::pending::<()>().await;
        }
        Ok(case != Case::DeleteFalse)
    };
    let peer = async {
        if case == Case::GoneBefore {
            drop(hook);
            return;
        }
        if case == Case::TooLate {
            assert!(matches!(
                receive(&mut hook, &req, 256).await.unwrap(),
                Kind::Empty
            ));
            return;
        }
        let probe: serde_json::Value =
            serde_json::from_slice(&frame(&mut hook, 256).await.unwrap()).unwrap();
        assert_eq!(probe, json!({"nonce":req.nonce,"kind":"probe"}));
        assert_eq!(w.stored(), before);
        assert_eq!(deletes.get(), 0);
        if case == Case::GoneAtProbe {
            drop(hook);
            return;
        }
        if case == Case::LateReady {
            tokio::time::advance(Duration::from_millis(2001)).await;
        }
        let mut answer = req.reply(Kind::Ready);
        if case == Case::WrongNonce {
            answer.nonce = "b".repeat(32);
        }
        send(&mut hook, &answer).await.unwrap();
        if case == Case::GoneAfter {
            drop(hook);
            return;
        }
        if case == Case::Complete {
            let Kind::Context(output) = receive(&mut hook, &req, 32 * 1024).await.unwrap() else {
                panic!("context missing")
            };
            assert_eq!(output, text);
        }
    };
    let ((), result) = tokio::join!(biased; peer, offer(&mut server, &req, deadline, &mut ledger, candidate, &mut trace, delete));
    let reserved = matches!(
        case,
        Case::GoneAfter | Case::Complete | Case::DeleteFalse | Case::DeleteTimeout
    );
    assert_eq!(
        deletes.get(),
        usize::from(native && reserved),
        "{case:?} {result:?} {}",
        trace.lines
    );
    if !reserved {
        assert_eq!(ledger.phase(), phase, "{case:?}");
        assert_eq!(w.stored(), before);
        return;
    }
    assert_eq!(result.is_ok(), case == Case::Complete, "{case:?}");
    assert_eq!(
        ledger.phase(),
        Phase::HookOffered,
        "{case:?} {result:?} {}",
        trace.lines
    );
    assert!(!ledger.phase().open_to_a_hook());
    let attempt = ledger.record().attempt.as_ref().unwrap();
    assert_eq!(attempt.message, message.as_str());
    assert_eq!(attempt.hook.as_ref().unwrap().context, text);
    assert!(attempt.receipt.is_none());
    assert_eq!(attempt.queued.as_deref(), native.then_some("native-entry"));
    if case == Case::DeleteTimeout {
        assert!(start.elapsed() >= DELETE && start.elapsed() < BUDGET);
    }
    drop(ledger);
    assert_eq!(w.ledger().phase(), Phase::HookOffered);
}

#[tokio::test(start_paused = true)]
async fn only_an_on_time_ready_reserves_either_route() {
    for native in [false, true] {
        for case in [
            Case::GoneBefore,
            Case::GoneAtProbe,
            Case::WrongNonce,
            Case::TooLate,
            Case::LateReady,
            Case::GoneAfter,
            Case::Complete,
        ] {
            attempt(native, case).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn refused_and_lost_deletes_stay_reserved() {
    for case in [Case::DeleteFalse, Case::DeleteTimeout] {
        attempt(true, case).await;
    }
}

#[test]
fn stage_log_is_bounded_and_contains_only_timing_stage_and_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hook.log");
    dirs::private_file(&path, true, true)
        .unwrap()
        .set_len(LOG_LIMIT)
        .unwrap();
    let mut trace = Trace::new();
    let id = MessageId::generate();
    trace.begin(&id);
    trace.mark("probe");
    trace.append(dir.path()).unwrap();
    let contents = std::fs::read_to_string(path).unwrap();
    assert!(contents.len() < 256);
    assert_eq!(contents.lines().count(), 2);
    for (line, stage) in contents.lines().zip(["lookup", "probe"]) {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        assert_eq!(fields.len(), 4);
        assert!(chrono::DateTime::parse_from_rfc3339(fields[0]).is_ok());
        assert_eq!(fields[1], format!("message={id}"));
        fields[2]
            .strip_prefix("elapsed_ms=")
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert_eq!(fields[3], format!("stage={stage}"));
    }
}
