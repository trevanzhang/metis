//! Offline snapshot stress test. Run with cargo run --release --locked -p metis-desktop --example p3_perf
use std::{hint::black_box, sync::Arc, time::Instant};

use chrono::{TimeDelta, Utc};
use metis_core::{AppPaths, ChatMessage, MessageRole, RunState, RunStatus, SessionInfo, Store};
use metis_desktop::{backend::Backend, credentials::MemoryCredentialStore};

fn measure<T>(
    name: &str,
    mut prepare: impl FnMut(usize),
    mut action: impl FnMut(usize) -> T,
    mut check: impl FnMut(usize, &T),
) {
    let mut samples = Vec::new();
    for i in 0..=31 {
        prepare(i);
        let start = Instant::now();
        let output = black_box(action(i));
        let elapsed = start.elapsed().as_secs_f64() * 1000.;
        check(i, &output);
        if i > 0 {
            samples.push(elapsed);
        }
    }
    samples.sort_by(f64::total_cmp);
    println!(
        "{name} n=31 median_ms={:.4} p95_ms={:.4}",
        samples[15], samples[29]
    );
}

fn scenario(sessions: usize, messages: usize) {
    println!("sessions={sessions} messages={messages}");
    let dir = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_home(dir.path());
    paths.ensure_directories().unwrap();
    let store = Store::open(paths.database_path()).unwrap();
    let t = chrono::DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
    let sample = "## Hello\n\n**sample** and text\n\n".repeat(32);
    for i in 0..sessions {
        let id = format!("s{i}");
        let session = SessionInfo::with_id(
            &id,
            format!("session {i}"),
            t + TimeDelta::seconds(i as i64),
        );
        store.insert_session(&session).unwrap();
        if i % 10 == 1 {
            store.save_draft(&id, "draft").unwrap();
        }
        let count = if i == 0 { messages } else { 1 };
        for j in 0..count {
            let time = session.created_at + TimeDelta::seconds(j as i64);
            let content = if i != 0 {
                format!("summary {i}")
            } else if j + 1 == count && count >= 1000 {
                "长".repeat(50_000)
            } else {
                sample.clone()
            };
            store
                .append_message(&ChatMessage {
                    id: format!("m{i}-{j}"),
                    session_id: id.clone(),
                    role: if j % 2 == 0 {
                        MessageRole::User
                    } else {
                        MessageRole::Assistant
                    },
                    content,
                    sources: Vec::new(),
                    format_version: 1,
                    provider_metadata: None,
                    created_at: time,
                    attachments: Vec::new(),
                })
                .unwrap();
            if j % 2 == 1 {
                let mut run = RunState::with_id(format!("r{j}"), &id, time);
                run.status = RunStatus::Succeeded;
                store.upsert_run(&run).unwrap();
            }
        }
    }
    store.set_active_session_id(Some("s0")).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let start = Instant::now();
    let backend = Backend::open_with_shared_skills_dir(
        paths,
        None,
        Arc::new(MemoryCredentialStore::new()),
        tx,
    )
    .unwrap();
    let open_ms = start.elapsed().as_secs_f64() * 1000.;
    let start = Instant::now();
    let expected = backend.snapshot();
    println!(
        "open_ms={open_ms:.3} first_snapshot_ms={:.3}",
        start.elapsed().as_secs_f64() * 1000.
    );
    let current = expected.current.as_ref().unwrap();
    assert_eq!(expected.sessions.len(), sessions);
    assert_eq!(current.messages, store.list_messages("s0").unwrap());
    assert_eq!(current.runs, store.list_runs("s0").unwrap());
    assert_eq!(current.runs.len(), messages / 2);
    assert_eq!(current.latest_run.as_ref(), current.runs.last());
    assert_eq!(expected.sessions, backend.search_sessions("").unwrap());
    assert_eq!(
        current.meter.estimated_chars,
        current
            .messages
            .iter()
            .map(|m| m.content.chars().count())
            .sum::<usize>()
    );
    measure(
        "warm",
        |_| {},
        |_| backend.snapshot(),
        |_, s| assert_eq!(s, &expected),
    );
    measure(
        "after_draft",
        |i| backend.save_draft("s0", &format!("draft {i}")).unwrap(),
        |_| backend.snapshot(),
        |i, s| {
            let view = s.current.as_ref().unwrap();
            assert_eq!(view.draft, format!("draft {i}"));
            assert_eq!(view.messages, current.messages);
            assert_eq!(view.runs, current.runs);
            assert_eq!(s.sessions.len(), sessions);
            assert!(s.sessions.iter().find(|x| x.id == "s0").unwrap().has_draft);
        },
    );
    assert_eq!(
        backend.snapshot().sessions,
        backend.search_sessions("").unwrap()
    );
    if sessions > 1 {
        let ids = ["s1", "s0"];
        measure(
            "switch_and_snapshot",
            |_| {},
            |i| {
                backend.switch_session(ids[i % 2]).unwrap();
                loop {
                    if let metis_desktop::backend::BackendEvent::Snapshot(s) =
                        rx.try_recv().unwrap()
                    {
                        break s;
                    }
                }
            },
            |i, s| {
                let view = s.current.as_ref().unwrap();
                assert_eq!(view.id, ids[i % 2]);
                assert_eq!(view.messages.len(), if i % 2 == 0 { 1 } else { messages });
                assert_eq!(s.sessions.len(), sessions);
            },
        );
    }
    store.update_message("m0-0", "external edit", &[]).unwrap();
    let changed = backend.snapshot();
    assert_eq!(
        changed.current.unwrap().messages[0].content,
        "external edit"
    );
    assert_eq!(changed.sessions, backend.search_sessions("").unwrap());
}

#[tokio::main(worker_threads = 2)]
async fn main() {
    scenario(1, 10);
    scenario(1, 1000);
    scenario(5000, 1000);
}
