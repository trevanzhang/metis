//! Explicit bridge between the GPUI UI thread and the background Tokio
//! runtime.
//!
//! The runtime owns the [`Backend`] (SQLite store, config, credential store,
//! on-demand `AgentAdapter`s, MCP service, translation). Events produced by
//! backend tasks are forwarded as [`PlatformEvent::Backend`] through a single
//! unbounded channel consumed by the foreground GPUI task.

use std::sync::Arc;
use std::time::Duration;

use metis_core::{AppPaths, SessionId};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::backend::{Backend, BackendEvent, Notice, NoticeLevel, StateSnapshot};
use crate::credentials::{CredentialStore, default_credential_store};
use crate::platform::PlatformEvent;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(300);

/// UI-originated commands forwarded asynchronously to the background backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    /// Regenerate the assistant answer `message_id` in place inside
    /// `session_id`: truncate it and any later turns, then start a fresh run.
    Regenerate {
        session_id: SessionId,
        message_id: String,
    },
}

impl UiCommand {
    pub fn regenerate(session_id: impl Into<String>, message_id: impl Into<String>) -> Self {
        Self::Regenerate {
            session_id: session_id.into(),
            message_id: message_id.into(),
        }
    }
}

/// Handle held by the UI layer to talk to the background runtime.
pub struct RuntimeBridge {
    backend: Option<Backend>,
    runtime: Option<tokio::runtime::Runtime>,
    snapshot: StateSnapshot,
    startup_error: Option<String>,
    event_tx: Option<UnboundedSender<PlatformEvent>>,
}

impl RuntimeBridge {
    /// Start from environment-resolved paths with the OS credential store.
    pub fn start(event_tx: UnboundedSender<PlatformEvent>) -> Self {
        Self::start_at(
            event_tx,
            crate::settings::resolve_app_paths_from_env(),
            default_credential_store(),
        )
    }

    /// Start against explicit paths and credential store (used by tests).
    pub fn start_at(
        event_tx: UnboundedSender<PlatformEvent>,
        paths: AppPaths,
        credentials: Arc<dyn CredentialStore>,
    ) -> Self {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("metis-runtime")
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                return Self {
                    backend: None,
                    runtime: None,
                    snapshot: StateSnapshot::empty(),
                    startup_error: Some(format!("启动后台运行时失败：{error}")),
                    event_tx: Some(event_tx),
                };
            }
        };

        let (backend_event_tx, mut backend_event_rx) = unbounded_channel::<BackendEvent>();
        let opened =
            runtime.block_on(async { Backend::open(paths, credentials, backend_event_tx) });
        match opened {
            Ok(backend) => {
                let snapshot = backend.snapshot();
                let forward_tx = event_tx.clone();
                runtime.spawn(async move {
                    while let Some(event) = backend_event_rx.recv().await {
                        if forward_tx.send(PlatformEvent::Backend(event)).is_err() {
                            break;
                        }
                    }
                });
                Self {
                    backend: Some(backend),
                    runtime: Some(runtime),
                    snapshot,
                    startup_error: None,
                    event_tx: Some(event_tx),
                }
            }
            Err(error) => {
                runtime.shutdown_timeout(SHUTDOWN_TIMEOUT);
                Self {
                    backend: None,
                    runtime: None,
                    snapshot: StateSnapshot::empty(),
                    startup_error: Some(error),
                    event_tx: Some(event_tx),
                }
            }
        }
    }

    pub fn is_running(&self) -> bool {
        self.backend.is_some()
    }

    pub fn backend(&self) -> Option<&Backend> {
        self.backend.as_ref()
    }

    /// Snapshot captured at startup; live updates arrive as
    /// [`BackendEvent::Snapshot`] through the platform event channel.
    pub fn snapshot(&self) -> &StateSnapshot {
        &self.snapshot
    }

    pub fn startup_error(&self) -> Option<&str> {
        self.startup_error.as_deref()
    }

    /// Ask the backend to regenerate one assistant answer in place.
    ///
    /// Returns `true` when the command was accepted for asynchronous
    /// execution. Backend failures (unconfigured model, busy session, invalid
    /// target message, ...) are forwarded to the UI as
    /// [`BackendEvent::Notice`] with [`NoticeLevel::Error`].
    pub fn regenerate(&self, session_id: impl Into<String>, message_id: impl Into<String>) -> bool {
        self.dispatch(UiCommand::regenerate(session_id, message_id))
    }

    /// Forward a UI command to the background runtime.
    pub fn dispatch(&self, command: UiCommand) -> bool {
        let Some(backend) = self.backend.clone() else {
            let message = self
                .startup_error
                .clone()
                .unwrap_or_else(|| "后台运行时尚未启动".to_string());
            self.emit_notice(NoticeLevel::Error, message);
            return false;
        };
        let Some(runtime) = self.runtime.as_ref() else {
            self.emit_notice(NoticeLevel::Error, "后台运行时尚未启动".to_string());
            return false;
        };
        match command {
            UiCommand::Regenerate {
                session_id,
                message_id,
            } => {
                let notice_tx = self.event_tx.clone();
                runtime.spawn(async move {
                    if let Err(error) = backend.regenerate_message(&session_id, &message_id)
                        && let Some(tx) = notice_tx
                    {
                        let _ = tx.send(PlatformEvent::Backend(BackendEvent::Notice(Notice {
                            level: NoticeLevel::Error,
                            message: error,
                            action: None,
                        })));
                    }
                });
                true
            }
        }
    }

    fn emit_notice(&self, level: NoticeLevel, message: String) {
        if let Some(tx) = &self.event_tx {
            let _ = tx.send(PlatformEvent::Backend(BackendEvent::Notice(Notice {
                level,
                message,
                action: None,
            })));
        }
    }

    /// Stop the runtime; called on real quit (tray `退出` / more menu).
    pub fn shutdown(&mut self) {
        self.backend.take();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(SHUTDOWN_TIMEOUT);
        }
    }
}

impl Drop for RuntimeBridge {
    fn drop(&mut self) {
        self.backend.take();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(SHUTDOWN_TIMEOUT);
        }
    }
}
