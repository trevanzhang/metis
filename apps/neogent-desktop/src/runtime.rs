//! Explicit bridge between the GPUI UI thread and a background Tokio runtime.
//!
//! Phase 1A has no network and no `neogent-agent`; the runtime produces local
//! echo runs that emit the same `neogent_core::AppEvent` contract Phase 2 will
//! use. The UI only ever sees `PlatformEvent::Runtime(AppEvent)` through a
//! `tokio::sync::mpsc::UnboundedReceiver`, so Phase 2 can swap the task bodies
//! without touching GPUI state management.

use std::time::Duration;

use chrono::Utc;
use neogent_core::{
    AppEvent, AppEventKind, RunId, RunStatus, SessionId, SourceLink, ToolCallId, ToolPhase,
    ToolReceipt,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::platform::PlatformEvent;

/// Commands the UI sends to the background runtime.
#[derive(Debug, Clone)]
pub enum UiCommand {
    /// Start a local echo run for a submitted message.
    Submit {
        session_id: SessionId,
        run_id: RunId,
        content: String,
        /// Monotonic local commit counter shown in the echo for verification.
        commit_index: u64,
    },
    /// Steering request while a run is active (`Ctrl+Enter`). Phase 1A shows
    /// the echo purely on the UI side; the command is kept for Phase 2.
    Steer {
        session_id: SessionId,
        run_id: RunId,
        content: String,
    },
    /// Ask the runtime to stop dispatching new work.
    Shutdown,
}

/// Handle held by the UI layer to talk to the background runtime.
pub struct RuntimeBridge {
    command_tx: UnboundedSender<UiCommand>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl RuntimeBridge {
    /// Start the Tokio multi-thread runtime and its command dispatcher.
    pub fn start(event_tx: UnboundedSender<PlatformEvent>) -> Self {
        let (command_tx, command_rx) = unbounded_channel();
        match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("neogent-runtime")
            .enable_time()
            .build()
        {
            Ok(runtime) => {
                runtime.spawn(runtime_main(command_rx, event_tx));
                Self {
                    command_tx,
                    runtime: Some(runtime),
                }
            }
            Err(error) => {
                tracing::error!(%error, "failed to start Tokio runtime; local echo disabled");
                Self {
                    command_tx,
                    runtime: None,
                }
            }
        }
    }

    pub fn is_running(&self) -> bool {
        self.runtime.is_some()
    }

    pub fn submit(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        content: impl Into<String>,
        commit_index: u64,
    ) -> bool {
        self.command_tx
            .send(UiCommand::Submit {
                session_id: session_id.into(),
                run_id: run_id.into(),
                content: content.into(),
                commit_index,
            })
            .is_ok()
    }

    pub fn steer(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        content: impl Into<String>,
    ) -> bool {
        self.command_tx
            .send(UiCommand::Steer {
                session_id: session_id.into(),
                run_id: run_id.into(),
                content: content.into(),
            })
            .is_ok()
    }

    /// Stop the runtime; called on real quit (tray `退出` / more menu).
    pub fn shutdown(&mut self) {
        let _ = self.command_tx.send(UiCommand::Shutdown);
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_millis(150));
        }
    }
}

impl Drop for RuntimeBridge {
    fn drop(&mut self) {
        let _ = self.command_tx.send(UiCommand::Shutdown);
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_millis(150));
        }
    }
}

async fn runtime_main(
    mut command_rx: UnboundedReceiver<UiCommand>,
    event_tx: UnboundedSender<PlatformEvent>,
) {
    while let Some(command) = command_rx.recv().await {
        match command {
            UiCommand::Submit {
                session_id,
                run_id,
                content,
                commit_index,
            } => {
                let tx = event_tx.clone();
                tokio::spawn(async move {
                    run_local_echo(session_id, run_id, content, commit_index, tx).await;
                });
            }
            UiCommand::Steer { .. } => {
                // UI renders the "调整当前任务" echo immediately in Phase 1A.
            }
            UiCommand::Shutdown => break,
        }
    }
}

fn emit(
    event_tx: &UnboundedSender<PlatformEvent>,
    session_id: &str,
    run_id: &str,
    seq: &mut u64,
    kind: AppEventKind,
) {
    let _ = event_tx.send(PlatformEvent::Runtime(AppEvent {
        session_id: session_id.to_string(),
        run_id: run_id.to_string(),
        seq: *seq,
        timestamp: Utc::now(),
        kind,
    }));
    *seq += 1;
}

async fn run_local_echo(
    session_id: String,
    run_id: String,
    content: String,
    commit_index: u64,
    event_tx: UnboundedSender<PlatformEvent>,
) {
    let mut seq = 0u64;
    emit(
        &event_tx,
        &session_id,
        &run_id,
        &mut seq,
        AppEventKind::RunStarted,
    );

    tokio::time::sleep(Duration::from_millis(160)).await;
    let tool_call_id: ToolCallId = format!("local-tool-{run_id}");
    emit(
        &event_tx,
        &session_id,
        &run_id,
        &mut seq,
        AppEventKind::ToolRequested {
            tool_call_id: tool_call_id.clone(),
            server_name: "local-echo".into(),
            tool_name: "local_preview".into(),
            redacted_args: format!("chars={}", content.chars().count()),
        },
    );

    tokio::time::sleep(Duration::from_millis(220)).await;
    emit(
        &event_tx,
        &session_id,
        &run_id,
        &mut seq,
        AppEventKind::SourcesAttached {
            sources: vec![SourceLink {
                title: "Phase 1A 本地回显说明（示例链接）".into(),
                url: "https://example.com/neogent/phase-1a".into(),
                snippet: Some("本地生成，不发起网络请求".into()),
                provider: Some("local-echo".into()),
            }],
        },
    );

    let response = build_local_echo_content(&content, commit_index, &run_id);
    let chunks = split_stream_chunks(&response, 4);
    for chunk in chunks {
        tokio::time::sleep(Duration::from_millis(18)).await;
        emit(
            &event_tx,
            &session_id,
            &run_id,
            &mut seq,
            AppEventKind::TextDelta { delta: chunk },
        );
    }

    tokio::time::sleep(Duration::from_millis(120)).await;
    emit(
        &event_tx,
        &session_id,
        &run_id,
        &mut seq,
        AppEventKind::ToolFinished {
            receipt: ToolReceipt {
                tool_call_id,
                server_name: "local-echo".into(),
                tool_name: "local_preview".into(),
                phase: ToolPhase::Completed,
                verifiable: false,
                summary: Some("本地回显完成（无网络、无工具副作用）".into()),
                error: None,
            },
        },
    );
    emit(
        &event_tx,
        &session_id,
        &run_id,
        &mut seq,
        AppEventKind::RunFinished {
            status: RunStatus::Succeeded,
            message: None,
        },
    );
}

/// Build the local echo markdown. Pure function so it can be asserted and
/// rendered in tests.
pub fn build_local_echo_content(content: &str, commit_index: u64, run_id: &str) -> String {
    let mut quote: String = content.trim().chars().take(200).collect();
    if content.trim().chars().count() > 200 {
        quote.push('…');
    }
    let quoted = quote.replace('\n', "\n> ");
    format!(
        "这是 **Phase 1A 本地回显**，没有发起任何网络请求。\n\n已收到你的消息：\n\n> {quoted}\n\n- 本地提交计数：#{commit_index}\n- 运行编号：`{run_id}`\n\nPhase 2 会在这里替换为真实模型与工具事件。\n\n```text\nlocal echo · commit #{commit_index}\n```"
    )
}

/// Split text into small chunks on char boundaries so streaming deltas never
/// cut a UTF-8 sequence (important for Chinese text).
pub fn split_stream_chunks(text: &str, chunk_size: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let chunk_size = chunk_size.max(1);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut count = 0;
    for ch in text.chars() {
        current.push(ch);
        count += 1;
        if count >= chunk_size {
            chunks.push(std::mem::take(&mut current));
            count = 0;
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Convenience helper used by benchmarks: how long the simulated local echo
/// is expected to stream for a typical response (not enforced, informational).
pub fn estimated_local_echo_duration(text_len_chars: usize, chunk_size: usize) -> Duration {
    let chunks = text_len_chars.div_ceil(chunk_size.max(1));
    Duration::from_millis(160 + 220 + 120) + Duration::from_millis(18 * chunks as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_chunks_are_utf8_safe_and_lossless() {
        let text = "这是 **Phase 1A 本地回显**，没有发起任何网络请求。\n\n```text\nlocal echo\n```";
        let chunks = split_stream_chunks(text, 4);
        assert!(chunks.len() > 5);
        assert!(
            chunks
                .iter()
                .all(|c| !c.is_empty() && c.is_char_boundary(0) && c.is_char_boundary(c.len()))
        );
        assert_eq!(chunks.concat(), text);
        assert!(split_stream_chunks("", 4).is_empty());
        // Chunk size larger than the input yields one chunk.
        assert_eq!(split_stream_chunks("你好", 10), vec!["你好".to_string()]);
        // Size 0 is treated as 1.
        assert_eq!(split_stream_chunks("ab", 0), vec!["a", "b"]);
    }

    #[test]
    fn local_echo_content_quotes_input_and_reports_commit_counter() {
        let content = build_local_echo_content("第一行\n第二行", 7, "run-42");
        assert!(content.contains("Phase 1A 本地回显"));
        assert!(content.contains("> 第一行\n> 第二行"));
        assert!(content.contains("本地提交计数：#7"));
        assert!(content.contains("`run-42`"));
        assert!(content.contains("```text\nlocal echo · commit #7\n```"));
        assert!(!content.contains("网络请求成功"));
    }

    #[test]
    fn long_input_is_truncated_in_quote_only() {
        let long = "字".repeat(250);
        let content = build_local_echo_content(&long, 1, "run-long");
        assert!(content.contains(&format!("> {}", "字".repeat(200))));
        assert!(content.contains("…"));
        let quoted_line = content.lines().find(|l| l.starts_with('>')).unwrap();
        assert_eq!(quoted_line.chars().filter(|c| *c == '字').count(), 200);
    }

    #[test]
    fn estimated_duration_grows_with_chunk_count() {
        assert!(estimated_local_echo_duration(400, 4) > estimated_local_echo_duration(100, 4));
        assert!(estimated_local_echo_duration(0, 4) >= Duration::from_millis(500));
    }
}
