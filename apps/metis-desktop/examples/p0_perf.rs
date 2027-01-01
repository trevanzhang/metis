//! Offline Release benchmark. Run with cargo run --release --locked -p metis-desktop --example p0_perf
#[path = "../tests/common/mod.rs"]
mod common;
use common::{MockModelResponse, MockModelServer};
use metis_core::*;
use metis_desktop::{backend::*, credentials::MemoryCredentialStore};
use std::{
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};

fn report(name: &str, mut samples: Vec<Duration>) {
    samples.sort_unstable();
    println!(
        "{name} n={} median_ms={:.3} max_ms={:.3}",
        samples.len(),
        samples[samples.len() / 2].as_secs_f64() * 1000.,
        samples.last().unwrap().as_secs_f64() * 1000.
    );
}

fn measure<T>(name: &str, mut f: impl FnMut() -> T) {
    drop(black_box(f()));
    report(
        name,
        (0..31)
            .map(|_| {
                let start = Instant::now();
                drop(black_box(f()));
                start.elapsed()
            })
            .collect(),
    );
}

async fn stream(chunks: usize, delay_ms: u64) {
    let text = "测试ab".repeat(chunks);
    let response =
        MockModelResponse::text(&text).with_delays(Duration::ZERO, Duration::from_millis(delay_ms));
    let server = MockModelServer::start(vec![response; 10]).await;
    let mut first = vec![];
    let mut total = vec![];
    for trial in 0..10 {
        let dir = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_home(dir.path());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let backend = Backend::open_with_shared_skills_dir(
            paths.clone(),
            None,
            Arc::new(MemoryCredentialStore::new()),
            tx,
        )
        .unwrap();
        backend
            .save_model_settings(ModelSettingsInput {
                endpoint: server.base_url(),
                model_name: "mock-model".into(),
                api_key: "mock".into(),
                clear_api_key: false,
            })
            .unwrap();
        let start = Instant::now();
        let SubmitOutcomeView::Started { run_id, session_id } =
            backend.submit_message("benchmark".into()).unwrap()
        else {
            panic!("unexpected queue")
        };
        let mut first_delta = None;
        let mut received = String::new();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match rx.recv().await.unwrap() {
                    BackendEvent::App(AppEvent {
                        kind: AppEventKind::TextDelta { delta },
                        ..
                    }) => {
                        first_delta.get_or_insert_with(|| start.elapsed());
                        received.push_str(&delta);
                    }
                    BackendEvent::Snapshot(s)
                        if s.current.as_ref().is_some_and(|c| {
                            c.active_run.is_none()
                                && c.latest_run.as_ref().is_some_and(|r| {
                                    r.id == run_id && r.status == RunStatus::Succeeded
                                })
                                && c.messages
                                    .iter()
                                    .any(|m| m.role == MessageRole::Assistant && m.content == text)
                        }) =>
                    {
                        break;
                    }
                    _ => (),
                }
            }
        })
        .await
        .unwrap();
        let elapsed = start.elapsed();
        assert_eq!(received, text);
        let store = Store::open(paths.database_path()).unwrap();
        assert_eq!(
            store.get_run(&run_id).unwrap().unwrap().status,
            RunStatus::Succeeded
        );
        assert_eq!(
            store
                .list_messages(&session_id)
                .unwrap()
                .last()
                .unwrap()
                .content,
            text
        );
        if trial > 0 {
            first.push(first_delta.unwrap());
            total.push(elapsed);
        }
    }
    assert_eq!(server.request_count(), 10);
    report(&format!("stream {chunks} delay={delay_ms}ms first"), first);
    report(&format!("stream {chunks} delay={delay_ms}ms total"), total);
}

fn history() {
    let dir = tempfile::tempdir().unwrap();
    let p = AppPaths::from_home(dir.path());
    p.ensure_directories().unwrap();
    let s = Store::open(p.database_path()).unwrap();
    let md = "## Sample\n\nHello **世界** and `abc`\n\n- item A\n- item B\n\n".repeat(16);
    let shared = dir.path().join("shared");
    for i in 0..40 {
        let dir = shared.join(format!("skill-{i}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: skill-{i}\ndescription: desc\n---\n{md}"),
        )
        .unwrap();
    }
    for i in 0..500 {
        let session = s
            .create_session(if i == 0 { "single" } else { "history" })
            .unwrap();
        for j in 0..10 {
            let mut run = RunState::with_id(format!("{i}-{j}"), &session.id, session.created_at);
            run.status = if j == 9 {
                RunStatus::Succeeded
            } else {
                RunStatus::Failed
            };
            s.upsert_run(&run).unwrap();
        }
        if i % 2 == 0 {
            s.save_draft(&session.id, "draft").unwrap();
        }
        s.append_message(&ChatMessage {
            id: format!("msg{i}"),
            session_id: session.id,
            role: MessageRole::Assistant,
            content: md.clone(),
            sources: vec![],
            format_version: 1,
            provider_metadata: None,
            created_at: session.created_at,
            attachments: Vec::new(),
        })
        .unwrap();
    }
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let b = Backend::open_with_shared_skills_dir(
        p,
        Some(shared),
        Arc::new(MemoryCredentialStore::new()),
        tx,
    )
    .unwrap();
    let all = b.search_sessions("").unwrap();
    assert_eq!(all.len(), 500);
    assert_eq!(all.iter().filter(|h| h.has_draft).count(), 250);
    assert!(all.iter().all(|h| h.status == Some(RunStatus::Succeeded)));
    for (q, count) in [("", 500), ("history", 499), ("single", 1), ("missing", 0)] {
        assert_eq!(b.search_sessions(q).unwrap().len(), count);
        measure(&format!("search hits={count}"), || {
            b.search_sessions(q).unwrap()
        });
    }
    measure("snapshot", || b.snapshot());
    drop(b);
    // Time the full request/reply, including scheduling and any debounce.
    let paths = AppPaths::from_home(dir.path());
    let handle = tokio::runtime::Handle::current();
    std::thread::spawn(move || search_roundtrip(paths, handle))
        .join()
        .unwrap();
}

fn search_roundtrip(paths: AppPaths, handle: tokio::runtime::Handle) {
    use metis_desktop::{
        platform::PlatformEvent,
        runtime::{RuntimeBridge, UiEvent},
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let bridge = RuntimeBridge::start_at(tx, paths, Arc::new(MemoryCredentialStore::new()));
    let mut id = 0;
    for (query, count) in [("history", 499), ("single", 1)] {
        measure(&format!("bridge search hits={count}"), || {
            id += 1;
            assert!(bridge.request_session_search(id, query.to_owned()));
            loop {
                if let PlatformEvent::Ui(UiEvent::SessionSearch {
                    request_id, result, ..
                }) = handle.block_on(async {
                    tokio::time::timeout(Duration::from_secs(5), rx.recv())
                        .await
                        .unwrap()
                        .unwrap()
                }) {
                    assert_eq!(request_id, id);
                    assert_eq!(result.unwrap().len(), count);
                    break;
                }
            }
        });
    }
}

// Replay the pre-change synchronous path and the new bridge on the same
// database. Include the final flush separately from caller-side work.
fn drafts() {
    use metis_desktop::runtime::RuntimeBridge;
    let dir = tempfile::tempdir().unwrap();
    let paths = AppPaths::from_home(dir.path());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let bridge = RuntimeBridge::start_at(tx, paths.clone(), Arc::new(MemoryCredentialStore::new()));
    let backend = bridge.backend().unwrap();
    let id = backend.new_session().unwrap().id;
    let reader = Store::open(paths.database_path()).unwrap();
    let mut direct = Vec::new();
    let mut queued = Vec::new();
    let mut flushed = Vec::new();
    for i in 0..10 {
        for asynchronous in [false, true] {
            let mut content = format!("{i}-{asynchronous}");
            let start = Instant::now();
            for _ in 0..64 {
                content.push('测');
                if asynchronous {
                    assert!(bridge.queue_draft(&id, &content));
                } else {
                    backend.save_draft(&id, &content).unwrap();
                }
            }
            let caller = start.elapsed();
            if asynchronous {
                assert!(bridge.flush());
            }
            let end = start.elapsed();
            assert_eq!(reader.get_draft(&id).unwrap().unwrap().content, content);
            if i > 0 {
                if asynchronous {
                    queued.push(caller);
                    flushed.push(end);
                } else {
                    direct.push(caller);
                }
            }
        }
    }
    report("64 edits direct", direct);
    report("64 edits queued caller only", queued);
    report("64 edits queued including flush", flushed);
}

#[tokio::main(worker_threads = 2)]
async fn main() {
    stream(512, 0).await;
    stream(64, 10).await;
    history();
    std::thread::spawn(drafts).join().unwrap();
}
