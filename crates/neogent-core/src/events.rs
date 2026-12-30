//! Event validation and monotonic de-duplication.
//!
//! Every event carries `(session_id, run_id, seq)`. Only the active run of a
//! session may deliver events, sequence numbers must strictly increase, and
//! finished runs reject all late events so completed or cancelled tasks cannot
//! be resurrected.

use std::collections::HashMap;

use thiserror::Error;

use crate::contracts::{AppEvent, AppEventKind, RunId, RunStatus, SessionId};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EventRejection {
    #[error("unknown run {run_id} for session {session_id}")]
    UnknownRun {
        session_id: SessionId,
        run_id: RunId,
    },
    #[error(
        "run {run_id} is not the active run for session {session_id} (current: {current_run:?})"
    )]
    RunNotActive {
        session_id: SessionId,
        run_id: RunId,
        current_run: Option<RunId>,
    },
    #[error("run {run_id} in session {session_id} already finished with status {status:?}")]
    RunAlreadyFinished {
        session_id: SessionId,
        run_id: RunId,
        status: RunStatus,
    },
    #[error("event seq {seq} for run {run_id} is not greater than last seq {last_seq}")]
    NonMonotonicSeq {
        session_id: SessionId,
        run_id: RunId,
        seq: u64,
        last_seq: u64,
    },
    #[error("RunFinished for run {run_id} carried non-terminal status {status:?}")]
    InvalidTerminalStatus { run_id: RunId, status: RunStatus },
}

/// Result of validating an event, before the gate state is updated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedEvent {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub seq: u64,
    /// Set when the event is a valid terminal `RunFinished` event.
    pub terminal_status: Option<RunStatus>,
}

#[derive(Debug, Clone)]
struct RunCursor {
    last_seq: Option<u64>,
    finished: Option<RunStatus>,
}

type RunKey = (SessionId, RunId);

#[derive(Debug, Clone, Default)]
pub struct EventGate {
    runs: HashMap<RunKey, RunCursor>,
    active: HashMap<SessionId, RunId>,
}

impl EventGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a freshly started run as the active run of its session.
    pub fn register_run(&mut self, session_id: impl Into<SessionId>, run_id: impl Into<RunId>) {
        let session_id = session_id.into();
        let run_id = run_id.into();
        self.runs.insert(
            (session_id.clone(), run_id.clone()),
            RunCursor {
                last_seq: None,
                finished: None,
            },
        );
        self.active.insert(session_id, run_id);
    }

    /// Validate an event without mutating the gate. Split validation from
    /// recording so callers can apply additional checks (for example tool-call
    /// ownership) before committing the sequence cursor.
    pub fn validate(&self, event: &AppEvent) -> Result<AcceptedEvent, EventRejection> {
        let key = (event.session_id.clone(), event.run_id.clone());
        let cursor = self
            .runs
            .get(&key)
            .ok_or_else(|| EventRejection::UnknownRun {
                session_id: event.session_id.clone(),
                run_id: event.run_id.clone(),
            })?;

        if let Some(status) = cursor.finished {
            return Err(EventRejection::RunAlreadyFinished {
                session_id: event.session_id.clone(),
                run_id: event.run_id.clone(),
                status,
            });
        }

        let is_active = self
            .active
            .get(&event.session_id)
            .is_some_and(|active| active == &event.run_id);
        if !is_active {
            return Err(EventRejection::RunNotActive {
                session_id: event.session_id.clone(),
                run_id: event.run_id.clone(),
                current_run: self.active.get(&event.session_id).cloned(),
            });
        }

        if let Some(last_seq) = cursor.last_seq
            && event.seq <= last_seq
        {
            return Err(EventRejection::NonMonotonicSeq {
                session_id: event.session_id.clone(),
                run_id: event.run_id.clone(),
                seq: event.seq,
                last_seq,
            });
        }

        let terminal_status = match &event.kind {
            AppEventKind::RunFinished { status, .. } => {
                if !status.is_terminal() {
                    return Err(EventRejection::InvalidTerminalStatus {
                        run_id: event.run_id.clone(),
                        status: *status,
                    });
                }
                Some(*status)
            }
            _ => None,
        };

        Ok(AcceptedEvent {
            session_id: event.session_id.clone(),
            run_id: event.run_id.clone(),
            seq: event.seq,
            terminal_status,
        })
    }

    /// Commit a previously validated event to the sequence cursor.
    pub fn record(&mut self, event: &AppEvent, accepted: &AcceptedEvent) {
        let key = (event.session_id.clone(), event.run_id.clone());
        if let Some(cursor) = self.runs.get_mut(&key) {
            cursor.last_seq = Some(accepted.seq);
            if let Some(status) = accepted.terminal_status {
                cursor.finished = Some(status);
            }
        }
        if accepted.terminal_status.is_some() {
            let should_remove = self
                .active
                .get(&event.session_id)
                .is_some_and(|active| active == &event.run_id);
            if should_remove {
                self.active.remove(&event.session_id);
            }
        }
    }

    /// Validate and commit an event in one step.
    pub fn accept(&mut self, event: &AppEvent) -> Result<AcceptedEvent, EventRejection> {
        let accepted = self.validate(event)?;
        self.record(event, &accepted);
        Ok(accepted)
    }

    /// Mark a run finished outside the event stream (for example a local
    /// cancellation). Late events for the run are then rejected.
    pub fn finish_run_externally(
        &mut self,
        session_id: &str,
        run_id: &str,
        status: RunStatus,
    ) -> Result<(), EventRejection> {
        if !status.is_terminal() {
            return Err(EventRejection::InvalidTerminalStatus {
                run_id: run_id.to_string(),
                status,
            });
        }
        let key = (session_id.to_string(), run_id.to_string());
        let cursor = self
            .runs
            .get_mut(&key)
            .ok_or_else(|| EventRejection::UnknownRun {
                session_id: session_id.to_string(),
                run_id: run_id.to_string(),
            })?;
        if let Some(existing) = cursor.finished {
            return Err(EventRejection::RunAlreadyFinished {
                session_id: session_id.to_string(),
                run_id: run_id.to_string(),
                status: existing,
            });
        }
        let is_active = self
            .active
            .get(session_id)
            .is_some_and(|active| active == run_id);
        if !is_active {
            return Err(EventRejection::RunNotActive {
                session_id: session_id.to_string(),
                run_id: run_id.to_string(),
                current_run: self.active.get(session_id).cloned(),
            });
        }
        cursor.finished = Some(status);
        self.active.remove(session_id);
        Ok(())
    }

    pub fn last_seq(&self, session_id: &str, run_id: &str) -> Option<u64> {
        self.runs
            .get(&(session_id.to_string(), run_id.to_string()))
            .and_then(|cursor| cursor.last_seq)
    }

    pub fn is_finished(&self, session_id: &str, run_id: &str) -> bool {
        self.runs
            .get(&(session_id.to_string(), run_id.to_string()))
            .is_some_and(|cursor| cursor.finished.is_some())
    }

    pub fn active_run_id(&self, session_id: &str) -> Option<&str> {
        self.active.get(session_id).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn event(session: &str, run: &str, seq: u64, kind: AppEventKind) -> AppEvent {
        AppEvent {
            session_id: session.to_string(),
            run_id: run.to_string(),
            seq,
            timestamp: Utc::now(),
            kind,
        }
    }

    fn delta(seq: u64) -> AppEvent {
        event(
            "s1",
            "r1",
            seq,
            AppEventKind::TextDelta {
                delta: format!("chunk-{seq}"),
            },
        )
    }

    #[test]
    fn accepts_monotonic_sequences_and_rejects_duplicates_and_older_events() {
        let mut gate = EventGate::new();
        gate.register_run("s1", "r1");
        let first = delta(1);
        gate.accept(&first).unwrap();
        assert_eq!(gate.last_seq("s1", "r1"), Some(1));

        let duplicate = delta(1);
        assert!(matches!(
            gate.accept(&duplicate),
            Err(EventRejection::NonMonotonicSeq {
                seq: 1,
                last_seq: 1,
                ..
            })
        ));
        let older = delta(0);
        assert!(matches!(
            gate.accept(&older),
            Err(EventRejection::NonMonotonicSeq { .. })
        ));
        let gap = delta(5);
        gate.accept(&gap).unwrap();
        assert_eq!(gate.last_seq("s1", "r1"), Some(5));
        let between = delta(3);
        assert!(matches!(
            gate.accept(&between),
            Err(EventRejection::NonMonotonicSeq { .. })
        ));
    }

    #[test]
    fn finished_run_rejects_late_events_and_never_resurrects() {
        let mut gate = EventGate::new();
        gate.register_run("s1", "r1");
        gate.accept(&delta(1)).unwrap();
        let finish = event(
            "s1",
            "r1",
            2,
            AppEventKind::RunFinished {
                status: RunStatus::Succeeded,
                message: None,
            },
        );
        let accepted = gate.accept(&finish).unwrap();
        assert_eq!(accepted.terminal_status, Some(RunStatus::Succeeded));
        assert!(gate.is_finished("s1", "r1"));
        assert!(gate.active_run_id("s1").is_none());

        let late = delta(3);
        assert!(matches!(
            gate.accept(&late),
            Err(EventRejection::RunAlreadyFinished {
                status: RunStatus::Succeeded,
                ..
            })
        ));
        // Even a duplicate terminal event is rejected.
        let duplicate_finish = event(
            "s1",
            "r1",
            4,
            AppEventKind::RunFinished {
                status: RunStatus::Failed,
                message: None,
            },
        );
        assert!(matches!(
            gate.accept(&duplicate_finish),
            Err(EventRejection::RunAlreadyFinished { .. })
        ));
    }

    #[test]
    fn only_active_run_of_session_is_accepted() {
        let mut gate = EventGate::new();
        gate.register_run("s1", "r1");
        gate.register_run("s2", "r2");

        let wrong_session = event("s2", "r1", 1, AppEventKind::TextDelta { delta: "x".into() });
        assert!(matches!(
            gate.accept(&wrong_session),
            Err(EventRejection::UnknownRun { .. })
        ));

        // A newer run in the same session makes the old run inactive even if
        // its terminal event never arrived.
        gate.register_run("s1", "r3");
        let stale = delta(2);
        assert!(matches!(
            gate.accept(&stale),
            Err(EventRejection::RunNotActive { current_run: Some(current), .. })
                if current == "r3"
        ));

        // Other sessions are unaffected.
        let other_session = event("s2", "r2", 1, AppEventKind::TextDelta { delta: "y".into() });
        gate.accept(&other_session).unwrap();
    }

    #[test]
    fn non_terminal_finish_is_rejected_without_consuming_seq() {
        let mut gate = EventGate::new();
        gate.register_run("s1", "r1");
        let invalid = event(
            "s1",
            "r1",
            1,
            AppEventKind::RunFinished {
                status: RunStatus::Running,
                message: None,
            },
        );
        assert!(matches!(
            gate.accept(&invalid),
            Err(EventRejection::InvalidTerminalStatus { .. })
        ));
        assert_eq!(gate.last_seq("s1", "r1"), None);

        let valid = event(
            "s1",
            "r1",
            1,
            AppEventKind::RunFinished {
                status: RunStatus::Failed,
                message: Some("boom".into()),
            },
        );
        gate.accept(&valid).unwrap();
    }

    #[test]
    fn externally_finished_run_rejects_late_events() {
        let mut gate = EventGate::new();
        gate.register_run("s1", "r1");
        gate.accept(&delta(1)).unwrap();
        gate.finish_run_externally("s1", "r1", RunStatus::Cancelled)
            .unwrap();
        assert!(matches!(
            gate.accept(&delta(2)),
            Err(EventRejection::RunAlreadyFinished {
                status: RunStatus::Cancelled,
                ..
            })
        ));
        assert!(matches!(
            gate.finish_run_externally("s1", "r1", RunStatus::Cancelled),
            Err(EventRejection::RunAlreadyFinished { .. })
        ));
    }

    #[test]
    fn validate_does_not_mutate_and_record_commits() {
        let mut gate = EventGate::new();
        gate.register_run("s1", "r1");
        let event = delta(1);
        let accepted = gate.validate(&event).unwrap();
        assert_eq!(gate.last_seq("s1", "r1"), None);
        gate.record(&event, &accepted);
        assert_eq!(gate.last_seq("s1", "r1"), Some(1));
    }
}
