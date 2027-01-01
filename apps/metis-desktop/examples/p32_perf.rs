//! Offline startup stress test. The SQLite fixture is created outside timed regions.
use std::{sync::Arc, time::Instant};

use metis_core::{AppPaths, ChatMessage, MessageRole, QueuedMessage, SessionInfo, Store};
use metis_desktop::{backend::Backend, credentials::MemoryCredentialStore};

fn scenario(count: usize, rows: usize) {
    let root = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_home(root.path());
    let store = Store::open(paths.database_path()).unwrap();
    let now = chrono::Utc::now();
    for n in 0..count {
        let session = SessionInfo::with_id(format!("s{n}"), format!("session {n}"), now);
        store.insert_session(&session).unwrap();
        if n % 100 == 1 {
            for position in [3, 1] {
                store
                    .insert_queued_message(
                        &QueuedMessage {
                            id: format!("q{n}-{position}"),
                            session_id: session.id.clone(),
                            position,
                            content: "queued".into(),
                            created_at: now,
                        },
                        false,
                    )
                    .unwrap();
            }
        }
        if n % 100 == 2 {
            store.set_queue_paused(&session.id, true).unwrap();
        }
    }
    for i in 0..rows {
        store
            .append_message(&ChatMessage {
                id: format!("m{i}"),
                session_id: "s0".into(),
                role: if i % 2 == 0 {
                    MessageRole::User
                } else {
                    MessageRole::Assistant
                },
                content: format!("**Message {i}**\n\n- item\n- text"),
                sources: vec![],
                format_version: 1,
                provider_metadata: None,
                created_at: now,
                attachments: Vec::new(),
            })
            .unwrap();
    }
    store.set_active_session_id(Some("s0")).unwrap();
    drop(store);
    let mut open = vec![];
    let mut snapshot = vec![];
    for trial in 0..12 {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let start = Instant::now();
        let backend = Backend::open_with_shared_skills_dir(
            paths.clone(),
            None,
            Arc::new(MemoryCredentialStore::new()),
            tx,
        )
        .unwrap();
        let elapsed = start.elapsed();
        let start = Instant::now();
        let state = backend.snapshot();
        let read = start.elapsed();
        if trial > 0 {
            open.push(elapsed);
            snapshot.push(read);
        }
        assert_eq!(state.sessions.len(), count);
        assert_eq!(state.current.unwrap().messages.len(), rows);
        if count > 2 {
            assert_eq!(
                state.sessions.iter().filter(|s| s.queue_len == 2).count(),
                count / 100
            );
            backend.switch_session("s1").unwrap();
            let queued = backend.snapshot().current.unwrap();
            assert!(queued.queue_paused);
            assert_eq!(
                queued.queue.iter().map(|m| m.position).collect::<Vec<_>>(),
                [1, 3]
            );
            backend.switch_session("s2").unwrap();
            let paused = backend.snapshot().current.unwrap();
            assert!(paused.queue_paused && paused.queue.is_empty());
            backend.switch_session("s0").unwrap();
        }
    }
    for (name, mut samples) in [("open", open), ("first_snapshot", snapshot)] {
        samples.sort_unstable();
        println!(
            "sessions={count} rows={rows} {name} n=11 median_ms={:.3} max_ms={:.3}",
            samples[5].as_secs_f64() * 1000.,
            samples[10].as_secs_f64() * 1000.
        );
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() {
    scenario(1, 10);
    scenario(1, 1000);
    scenario(5000, 1000);
}
