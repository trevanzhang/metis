use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use metis_core::{
    AppConfig, AppEvent, AppEventKind, AppPaths, ChatMessage, ConfigStore, CoordinatorError, Draft,
    InputClass, InputEnvelope, LocalCommand, MessageRole, ModelConfig, QueueState, QueuedMessage,
    RunStatus, SessionCoordinator, Store, SubmitOutcome, ToolPhase, ToolPolicyDecision,
    ToolReceipt, TranslationContext,
};
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("metis-core-it-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn ts(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .unwrap()
        .with_timezone(&Utc)
}

fn user_message(
    session_id: &str,
    id: &str,
    content: &str,
    created_at: DateTime<Utc>,
) -> ChatMessage {
    ChatMessage {
        id: id.to_string(),
        session_id: session_id.to_string(),
        role: MessageRole::User,
        content: content.to_string(),
        sources: Vec::new(),
        format_version: 1,
        provider_metadata: None,
        created_at,
        attachments: Vec::new(),
    }
}

#[test]
fn isolated_layout_config_sandbox_history_and_clear_flow() {
    let temp = TempDir::new();
    let home = temp.path.to_string_lossy().to_string();
    let env: HashMap<String, String> = HashMap::from([
        ("METIS_HOME".to_string(), home.clone()),
        ("USERPROFILE".to_string(), home.clone()),
        ("LOCALAPPDATA".to_string(), home.clone()),
    ]);
    let paths = AppPaths::resolve_with_env(|key| env.get(key).cloned());
    assert_eq!(paths.home_dir, temp.path);
    assert_eq!(paths.workspace_dir, temp.path.join("workspace"));
    assert_eq!(paths.data_dir, temp.path.join("data"));
    paths.ensure_directories().unwrap();

    // Config default creation and round trip.
    let config_store = ConfigStore::from_paths(&paths);
    let mut config = config_store.load_or_init().unwrap();
    assert!(!config.is_model_configured());
    assert!(config.active_model.is_none());
    let [provider, go] = config.model_providers.as_slice() else {
        panic!("expected Magpie and OpenCode Go")
    };
    assert_eq!(provider.endpoint, "http://127.0.0.1:3425/v1");
    assert!(provider.models.is_empty() && provider.credential_ref.is_none());
    assert_eq!(go.endpoint, "https://opencode.ai/inference/go/openai/v1");
    assert_eq!(go.models, ["deepseek-v4.1-flash"]);
    assert!(go.credential_ref.is_none());
    config.sync_legacy_model_mirror();
    assert!(config.active_model.is_none());
    config.model_providers[1].credential_ref = Some("metis/model/test".into());
    config.sync_legacy_model_mirror();
    assert_eq!(
        config.resolved_active_model().unwrap().model_name,
        "deepseek-v4.1-flash"
    );
    let [server] = config.mcp_servers.as_slice() else {
        panic!("expected one preset")
    };
    assert_eq!(
        server.endpoint.as_deref(),
        Some("http://127.0.0.1:3425/mcp/magpie/hub")
    );
    assert!(!server.enabled && server.allowed_tools.is_empty() && server.credential_ref.is_none());
    config = AppConfig::default();
    config.model = ModelConfig {
        endpoint: "https://example.invalid/v1".into(),
        model_name: "test-model".into(),
        credential_ref: Some("metis/model".into()),
        image_input: None,
    };
    config_store.save(&config).unwrap();
    assert_eq!(config_store.load().unwrap(), config);

    // Sandbox checks: workspace writes allowed; config/data/escapes rejected.
    let allowed = paths
        .ensure_agent_writable(Path::new("report/../notes.txt"))
        .unwrap();
    assert!(allowed.ends_with("notes.txt"));
    assert!(paths.is_within_workspace(Path::new("notes.txt")));
    assert!(
        paths
            .ensure_agent_writable(Path::new("../config.toml"))
            .is_err()
    );
    assert!(
        paths
            .ensure_agent_writable(Path::new("../data/metis.db"))
            .is_err()
    );
    assert!(paths.is_protected_config_or_data(Path::new("../config.toml")));
    assert!(paths.is_protected_config_or_data(&paths.config_path()));
    assert!(paths.is_protected_config_or_data(&paths.database_path()));

    // Local commands only come from active composer input.
    let resume = InputEnvelope::user_composer("/resume FOF");
    assert_eq!(
        resume.classify(),
        InputClass::LocalCommand(LocalCommand::ResumeSession {
            query: Some("FOF".into())
        })
    );
    assert_eq!(
        InputEnvelope::user_composer("/new").classify(),
        InputClass::LocalCommand(LocalCommand::NewSession)
    );
    for envelope in [
        InputEnvelope::attachment("/new"),
        InputEnvelope::pasted_material("/resume FOF"),
        InputEnvelope::translation_source("/new"),
        InputEnvelope::model_output("/new"),
        InputEnvelope::user_composer("please /new later"),
    ] {
        assert!(envelope.local_command().is_none());
        assert!(matches!(envelope.classify(), InputClass::Message(_)));
    }

    let store = Store::open(paths.database_path()).unwrap();
    let a = store.create_session("FOF 论文").unwrap();
    let b = store.create_session("日常").unwrap();
    store.set_active_session_id(Some(&a.id)).unwrap();
    store.save_draft(&a.id, "old draft").unwrap();

    // Atomic switch: save outgoing draft + switch active id.
    store
        .switch_active_session(&b.id, Some((&a.id, "saved old draft")))
        .unwrap();
    assert_eq!(
        store.get_active_session_id().unwrap().as_deref(),
        Some(b.id.as_str())
    );
    assert_eq!(
        store.get_draft(&a.id).unwrap().unwrap().content,
        "saved old draft"
    );

    // Commit user message and clear the matching draft in one transaction.
    let msg = user_message(
        &a.id,
        "m1",
        "FOF performance summary for search",
        ts("2026-12-30T10:00:00Z"),
    );
    assert_eq!(store.commit_message(&msg).unwrap(), 1);
    assert!(store.get_draft(&a.id).unwrap().is_none());
    assert_eq!(store.list_messages(&a.id).unwrap(), vec![msg]);

    let hits = store.search_sessions("FOF").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session.id, a.id);
    assert!(hits[0].matched_title);
    assert!(hits[0].snippet.as_deref().unwrap().contains("performance"));

    // Translation context stays memory-only until explicitly added.
    let mut translation = TranslationContext::new("/new 原文不应触发命令");
    assert!(translation.is_ephemeral());
    assert!(!translation.is_persisted());
    assert_eq!(
        InputEnvelope::translation_source(translation.source_text()).local_command(),
        None
    );
    assert!(translation.add_to_current_conversation(&a.id).is_none());
    translation.set_translated_text("translated text /resume");
    let before = store.list_messages(&a.id).unwrap().len();
    assert_eq!(store.list_messages(&a.id).unwrap().len(), before);
    let commit_msg = translation.add_to_current_conversation(&a.id).unwrap();
    assert_eq!(commit_msg.role, MessageRole::User);
    assert!(commit_msg.content.contains("原文不应触发命令"));
    assert!(commit_msg.content.contains("translated text /resume"));
    store.append_message(&commit_msg).unwrap();
    assert_eq!(store.list_messages(&a.id).unwrap().len(), before + 1);

    // Explicit secure clear empties all tables.
    let summary = store.clear_history().unwrap();
    assert_eq!(summary.sessions, 2);
    assert_eq!(summary.messages, 2);
    assert_eq!(summary.drafts, 0);
    assert!(store.list_sessions().unwrap().is_empty());
    assert!(store.get_active_session_id().unwrap().is_none());
}

#[test]
fn coordinator_tool_flow_recovery_persists_and_never_replays() {
    let temp = TempDir::new();
    let db_path = temp.path.join("data").join("metis.db");

    let (session_id, run_id, tool_call_id, queued_ids);
    {
        let store = Store::open(&db_path).unwrap();
        let coordinator = SessionCoordinator::new();
        let session = coordinator.create_session("crash scenario");
        session_id = session.id.clone();
        store.insert_session(&session).unwrap();
        store.set_active_session_id(Some(&session.id)).unwrap();

        let run = match coordinator.submit_message(&session.id, "run task").unwrap() {
            SubmitOutcome::RunStarted(run) => run,
            other => panic!("expected run start, got {other:?}"),
        };
        run_id = run.id.clone();
        assert!(matches!(
            coordinator
                .submit_message(&session.id, "next message")
                .unwrap(),
            SubmitOutcome::Queued(_)
        ));
        let queued = coordinator.queued_messages(&session.id).unwrap();
        queued_ids = queued
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        let queued_items: Vec<QueuedMessage> = queued;
        for item in &queued_items {
            store.insert_queued_message(item, false).unwrap();
        }

        coordinator
            .handle_event(AppEvent {
                session_id: session.id.clone(),
                run_id: run.id.clone(),
                seq: 1,
                timestamp: ts("2026-12-30T10:00:00Z"),
                kind: AppEventKind::ToolRequested {
                    tool_call_id: "call-1".into(),
                    server_name: "magpie".into(),
                    tool_name: "web_search".into(),
                    redacted_args: "{\"q\":\"fof papers\"}".into(),
                },
            })
            .unwrap();
        tool_call_id = "call-1".to_string();
        coordinator
            .record_tool_policy(&tool_call_id, ToolPolicyDecision::Allow)
            .unwrap();
        coordinator.mark_tool_dispatched(&tool_call_id).unwrap();
        let call = coordinator.tool_call(&tool_call_id).unwrap();
        assert_eq!(call.phase, ToolPhase::Dispatched);
        store
            .upsert_run(&coordinator.run(&run.id).unwrap())
            .unwrap();
        store.upsert_tool_call(&call).unwrap();
        // Simulated crash: coordinator and store dropped with no terminal event.
    }

    let store = Store::open(&db_path).unwrap();
    let report = store
        .recover_after_crash_at(ts("2026-12-30T12:00:00Z"))
        .unwrap();
    assert_eq!(report.unverified_run_ids, vec![run_id.clone()]);
    assert_eq!(report.unknown_tool_call_ids, vec![tool_call_id.clone()]);
    assert_eq!(report.paused_sessions, vec![session_id.clone()]);
    assert!(report.has_changes());

    let recovered_run = store.get_run(&run_id).unwrap().unwrap();
    assert_eq!(recovered_run.status, RunStatus::Unverified);
    let recovered_call = store.get_tool_call(&tool_call_id).unwrap().unwrap();
    assert_eq!(recovered_call.phase, ToolPhase::Unknown);
    assert_eq!(
        recovered_call.policy_decision,
        Some(ToolPolicyDecision::Allow)
    );
    assert_eq!(store.list_runs(&session_id).unwrap().len(), 1);
    assert_eq!(store.list_tool_calls_for_run(&run_id).unwrap().len(), 1);
    let remaining = store.list_queued_messages(&session_id).unwrap();
    assert_eq!(
        remaining
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>(),
        queued_ids
    );
    assert!(store.queue_is_paused(&session_id).unwrap());

    // No automatic replay: a second recovery is a no-op, no tool/run was added.
    let second = store
        .recover_after_crash_at(ts("2026-12-30T12:05:00Z"))
        .unwrap();
    assert!(!second.has_changes());
    assert_eq!(store.list_tool_calls_for_run(&run_id).unwrap().len(), 1);
    assert_eq!(store.list_runs(&session_id).unwrap().len(), 1);
    assert_eq!(
        store.list_queued_messages(&session_id).unwrap().len(),
        queued_ids.len()
    );
}

#[test]
fn coordinator_serial_per_session_and_concurrent_across_sessions_with_tool_and_queue() {
    let coordinator = SessionCoordinator::new();
    let a = coordinator.create_session("A");
    let b = coordinator.create_session("B");

    let run_a = match coordinator.submit_message(&a.id, "first").unwrap() {
        SubmitOutcome::RunStarted(run) => run,
        other => panic!("expected run, got {other:?}"),
    };
    let run_b = match coordinator.submit_message(&b.id, "parallel").unwrap() {
        SubmitOutcome::RunStarted(run) => run,
        other => panic!("expected run, got {other:?}"),
    };
    assert_ne!(run_a.id, run_b.id);
    assert_eq!(coordinator.active_run(&a.id).unwrap().unwrap().id, run_a.id);
    assert_eq!(coordinator.active_run(&b.id).unwrap().unwrap().id, run_b.id);

    // Busy session A queues and supports edit/delete/query.
    let queued = match coordinator.submit_message(&a.id, "queued one").unwrap() {
        SubmitOutcome::Queued(item) => item,
        other => panic!("expected queued, got {other:?}"),
    };
    let removed = match coordinator.submit_message(&a.id, "remove me").unwrap() {
        SubmitOutcome::Queued(item) => item,
        other => panic!("expected queued, got {other:?}"),
    };
    coordinator
        .edit_queued_message(&a.id, &queued.id, "queued one edited")
        .unwrap();
    coordinator
        .delete_queued_message(&a.id, &removed.id)
        .unwrap();
    let listed = coordinator.queued_messages(&a.id).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].content, "queued one edited");

    // Tool event then terminal failure pauses A's queue; late events rejected.
    coordinator
        .handle_event(AppEvent {
            session_id: a.id.clone(),
            run_id: run_a.id.clone(),
            seq: 1,
            timestamp: Utc::now(),
            kind: AppEventKind::ToolRequested {
                tool_call_id: "t1".into(),
                server_name: "magpie".into(),
                tool_name: "web_search".into(),
                redacted_args: "{}".into(),
            },
        })
        .unwrap();
    let fail = coordinator
        .handle_event(AppEvent {
            session_id: a.id.clone(),
            run_id: run_a.id.clone(),
            seq: 2,
            timestamp: Utc::now(),
            kind: AppEventKind::RunFinished {
                status: RunStatus::Failed,
                message: Some("network error".into()),
            },
        })
        .unwrap();
    assert!(fail.run_finished);
    assert_eq!(fail.queue_state, QueueState::Paused);
    assert_eq!(
        coordinator.tool_call("t1").unwrap().phase,
        ToolPhase::NotDispatched
    );
    assert!(coordinator.dispatch_next(&a.id).unwrap().is_none());
    assert!(matches!(
        coordinator.handle_event(AppEvent {
            session_id: a.id.clone(),
            run_id: run_a.id.clone(),
            seq: 3,
            timestamp: Utc::now(),
            kind: AppEventKind::TextDelta {
                delta: "late".into()
            },
        }),
        Err(CoordinatorError::Event(_))
    ));

    // B is unaffected and still running; cancelling it pauses its own queue.
    assert_eq!(coordinator.active_run(&b.id).unwrap().unwrap().id, run_b.id);
    assert_eq!(coordinator.queue_state(&b.id).unwrap(), QueueState::Active);
    coordinator.cancel_run(&b.id).unwrap();
    assert_eq!(
        coordinator.queue_state(&b.id).unwrap(),
        metis_core::QueueState::Paused
    );

    // A requires explicit resume before dispatching the edited queued message.
    coordinator.resume_queue(&a.id).unwrap();
    let dispatched = coordinator.dispatch_next(&a.id).unwrap().unwrap();
    assert_eq!(dispatched.queued_message.id, queued.id);
    assert_eq!(dispatched.queued_message.content, "queued one edited");
    assert_eq!(dispatched.run.status, RunStatus::Running);

    // Tool policy/receipt transition on the new run.
    coordinator
        .handle_event(AppEvent {
            session_id: a.id.clone(),
            run_id: dispatched.run.id.clone(),
            seq: 1,
            timestamp: Utc::now(),
            kind: AppEventKind::ToolRequested {
                tool_call_id: "t2".into(),
                server_name: "magpie".into(),
                tool_name: "web_fetch".into(),
                redacted_args: "{}".into(),
            },
        })
        .unwrap();
    coordinator
        .record_tool_policy("t2", ToolPolicyDecision::Allow)
        .unwrap();
    coordinator.mark_tool_dispatched("t2").unwrap();
    coordinator
        .handle_event(AppEvent {
            session_id: a.id.clone(),
            run_id: dispatched.run.id.clone(),
            seq: 2,
            timestamp: Utc::now(),
            kind: AppEventKind::ToolFinished {
                receipt: ToolReceipt {
                    tool_call_id: "t2".into(),
                    server_name: "magpie".into(),
                    tool_name: "web_fetch".into(),
                    phase: ToolPhase::Completed,
                    verifiable: true,
                    summary: Some("fetched".into()),
                    error: None,
                },
            },
        })
        .unwrap();
    let call = coordinator.tool_call("t2").unwrap();
    assert_eq!(call.phase, ToolPhase::Completed);
    assert_eq!(call.summary.as_deref(), Some("fetched"));

    // Draft persistence remains independent of coordinator state.
    let store = Store::open_in_memory().unwrap();
    let stored = store.create_session("draft").unwrap();
    store.save_draft(&stored.id, "draft body").unwrap();
    let draft: Draft = store.get_draft(&stored.id).unwrap().unwrap();
    assert_eq!(draft.content, "draft body");
}
