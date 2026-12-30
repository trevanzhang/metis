//! Run and tool-call state machines.
//!
//! Runs are terminal once they reach one of `Succeeded`, `Failed`, `Cancelled`,
//! or `Unverified`; late transitions are rejected so an interrupted or finished
//! task can never be resurrected. Tool calls require an explicit policy
//! approval before dispatch and accept one terminal receipt.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::contracts::{
    RunId, RunStatus, SessionId, ToolCallId, ToolPhase, ToolPolicyDecision, ToolReceipt,
};

impl RunStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            RunStatus::Succeeded | RunStatus::Failed | RunStatus::Cancelled | RunStatus::Unverified
        )
    }

    pub fn is_active(self) -> bool {
        matches!(self, RunStatus::Running | RunStatus::WaitingApproval)
    }

    /// Failure, cancellation, and interrupted runs pause the session queue
    /// until the user explicitly resumes it.
    pub fn pauses_queue(self) -> bool {
        matches!(
            self,
            RunStatus::Failed | RunStatus::Cancelled | RunStatus::Unverified
        )
    }
}

impl ToolPhase {
    /// Terminal phases reject further automatic transitions. `Unknown` means
    /// the result could not be confirmed and must not be retried automatically.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            ToolPhase::Completed | ToolPhase::Denied | ToolPhase::Failed | ToolPhase::Unknown
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RunTransitionError {
    #[error("run {run_id} is already finished with status {status:?}")]
    AlreadyFinished { run_id: RunId, status: RunStatus },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunState {
    pub id: RunId,
    pub session_id: SessionId,
    pub status: RunStatus,
    pub last_seq: u64,
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl RunState {
    pub fn new(session_id: impl Into<SessionId>, now: DateTime<Utc>) -> Self {
        Self::with_id(Uuid::new_v4().to_string(), session_id, now)
    }

    pub fn with_id(
        id: impl Into<RunId>,
        session_id: impl Into<SessionId>,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            id: id.into(),
            session_id: session_id.into(),
            status: RunStatus::Running,
            last_seq: 0,
            error_message: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn is_active(&self) -> bool {
        self.status.is_active()
    }

    pub fn is_terminal(&self) -> bool {
        self.status.is_terminal()
    }

    pub fn apply_status(
        &mut self,
        status: RunStatus,
        error_message: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<(), RunTransitionError> {
        if self.status.is_terminal() {
            return Err(RunTransitionError::AlreadyFinished {
                run_id: self.id.clone(),
                status: self.status,
            });
        }
        self.status = status;
        self.error_message = error_message;
        self.updated_at = now;
        Ok(())
    }

    pub fn observe_seq(&mut self, seq: u64, now: DateTime<Utc>) {
        if seq > self.last_seq {
            self.last_seq = seq;
        }
        self.updated_at = now;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolTransitionError {
    #[error("tool call {tool_call_id} is already in terminal phase {phase:?}")]
    AlreadyTerminal {
        tool_call_id: ToolCallId,
        phase: ToolPhase,
    },
    #[error("tool call {tool_call_id} cannot change policy in phase {phase:?}")]
    PolicyLocked {
        tool_call_id: ToolCallId,
        phase: ToolPhase,
    },
    #[error(
        "tool call {tool_call_id} must be allowed before dispatch (current policy: {policy:?})"
    )]
    NotApproved {
        tool_call_id: ToolCallId,
        policy: Option<ToolPolicyDecision>,
    },
    #[error("tool call {tool_call_id} cannot be dispatched from phase {phase:?}")]
    CannotDispatch {
        tool_call_id: ToolCallId,
        phase: ToolPhase,
    },
    #[error("receipt tool_call_id mismatch: expected {expected}, got {actual}")]
    MismatchedToolCallId {
        expected: ToolCallId,
        actual: ToolCallId,
    },
    #[error("receipt phase {phase:?} is not a terminal receipt phase")]
    InvalidReceiptPhase { phase: ToolPhase },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub tool_call_id: ToolCallId,
    pub run_id: RunId,
    pub session_id: SessionId,
    pub server_name: String,
    pub tool_name: String,
    pub redacted_args: String,
    pub policy_decision: Option<ToolPolicyDecision>,
    pub phase: ToolPhase,
    pub verifiable: bool,
    pub summary: Option<String>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl ToolCallRecord {
    pub fn from_request(
        session_id: impl Into<SessionId>,
        run_id: impl Into<RunId>,
        tool_call_id: impl Into<ToolCallId>,
        server_name: impl Into<String>,
        tool_name: impl Into<String>,
        redacted_args: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            run_id: run_id.into(),
            session_id: session_id.into(),
            server_name: server_name.into(),
            tool_name: tool_name.into(),
            redacted_args: redacted_args.into(),
            policy_decision: None,
            phase: ToolPhase::NotDispatched,
            verifiable: false,
            summary: None,
            error: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn is_terminal(&self) -> bool {
        self.phase.is_terminal()
    }

    fn ensure_not_terminal(&self) -> Result<(), ToolTransitionError> {
        if self.phase.is_terminal() {
            return Err(ToolTransitionError::AlreadyTerminal {
                tool_call_id: self.tool_call_id.clone(),
                phase: self.phase,
            });
        }
        Ok(())
    }

    /// Record the policy decision for a requested tool call.
    pub fn apply_policy(
        &mut self,
        decision: ToolPolicyDecision,
        now: DateTime<Utc>,
    ) -> Result<(), ToolTransitionError> {
        self.ensure_not_terminal()?;
        if !matches!(
            self.phase,
            ToolPhase::NotDispatched | ToolPhase::WaitingApproval
        ) {
            return Err(ToolTransitionError::PolicyLocked {
                tool_call_id: self.tool_call_id.clone(),
                phase: self.phase,
            });
        }
        self.phase = match &decision {
            ToolPolicyDecision::Allow => ToolPhase::NotDispatched,
            ToolPolicyDecision::Deny { .. } => ToolPhase::Denied,
            ToolPolicyDecision::RequireApproval { .. } => ToolPhase::WaitingApproval,
        };
        self.policy_decision = Some(decision);
        self.updated_at = now;
        Ok(())
    }

    /// Mark the call as dispatched to the tool server. Only an allowed,
    /// not-yet-dispatched call can transition.
    pub fn mark_dispatched(&mut self, now: DateTime<Utc>) -> Result<(), ToolTransitionError> {
        self.ensure_not_terminal()?;
        if self.phase != ToolPhase::NotDispatched {
            return Err(ToolTransitionError::CannotDispatch {
                tool_call_id: self.tool_call_id.clone(),
                phase: self.phase,
            });
        }
        if !matches!(self.policy_decision, Some(ToolPolicyDecision::Allow)) {
            return Err(ToolTransitionError::NotApproved {
                tool_call_id: self.tool_call_id.clone(),
                policy: self.policy_decision.clone(),
            });
        }
        self.phase = ToolPhase::Dispatched;
        self.updated_at = now;
        Ok(())
    }

    /// Apply the terminal receipt reported for this call.
    pub fn apply_receipt(
        &mut self,
        receipt: &ToolReceipt,
        now: DateTime<Utc>,
    ) -> Result<(), ToolTransitionError> {
        if receipt.tool_call_id != self.tool_call_id {
            return Err(ToolTransitionError::MismatchedToolCallId {
                expected: self.tool_call_id.clone(),
                actual: receipt.tool_call_id.clone(),
            });
        }
        self.ensure_not_terminal()?;
        if !receipt.phase.is_terminal() {
            return Err(ToolTransitionError::InvalidReceiptPhase {
                phase: receipt.phase,
            });
        }
        self.phase = receipt.phase;
        self.verifiable = receipt.verifiable;
        self.summary = receipt.summary.clone();
        self.error = receipt.error.clone();
        self.updated_at = now;
        Ok(())
    }

    /// Mark an unsettled call as unknown after a crash. Terminal calls are
    /// left untouched; an unknown call must not be replayed automatically.
    pub fn mark_unknown(&mut self, now: DateTime<Utc>) {
        if !self.is_terminal() {
            self.phase = ToolPhase::Unknown;
            self.updated_at = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(id: &str, phase: ToolPhase) -> ToolReceipt {
        ToolReceipt {
            tool_call_id: id.to_string(),
            server_name: "search".into(),
            tool_name: "web_search".into(),
            phase,
            verifiable: true,
            summary: Some("ok".into()),
            error: None,
        }
    }

    #[test]
    fn run_becomes_terminal_once() {
        let now = Utc::now();
        let mut run = RunState::new("s1", now);
        assert!(run.is_active());
        run.observe_seq(3, now);
        assert_eq!(run.last_seq, 3);
        run.observe_seq(2, now);
        assert_eq!(run.last_seq, 3);

        run.apply_status(RunStatus::WaitingApproval, None, now)
            .unwrap();
        run.apply_status(RunStatus::Succeeded, None, now).unwrap();
        assert!(run.is_terminal());
        let err = run.apply_status(RunStatus::Running, None, now).unwrap_err();
        assert!(matches!(err, RunTransitionError::AlreadyFinished { .. }));
    }

    #[test]
    fn tool_requires_allow_policy_before_dispatch_and_accepts_one_receipt() {
        let now = Utc::now();
        let mut call = ToolCallRecord::from_request(
            "s1",
            "r1",
            "t1",
            "search",
            "web_search",
            "{\"q\":\"rust\"}",
            now,
        );
        assert_eq!(call.phase, ToolPhase::NotDispatched);

        // Dispatch without an allow decision is rejected.
        assert!(matches!(
            call.mark_dispatched(now),
            Err(ToolTransitionError::NotApproved { .. })
        ));

        call.apply_policy(ToolPolicyDecision::Allow, now).unwrap();
        call.mark_dispatched(now).unwrap();
        assert_eq!(call.phase, ToolPhase::Dispatched);

        // Receipts must carry a terminal phase.
        assert!(matches!(
            call.apply_receipt(&receipt("t1", ToolPhase::Dispatched), now),
            Err(ToolTransitionError::InvalidReceiptPhase { .. })
        ));
        assert!(matches!(
            call.apply_receipt(&receipt("other", ToolPhase::Completed), now),
            Err(ToolTransitionError::MismatchedToolCallId { .. })
        ));

        call.apply_receipt(&receipt("t1", ToolPhase::Completed), now)
            .unwrap();
        assert_eq!(call.phase, ToolPhase::Completed);
        assert!(call.verifiable);

        // Late receipts or policy changes cannot revive a finished call.
        assert!(matches!(
            call.apply_receipt(&receipt("t1", ToolPhase::Failed), now),
            Err(ToolTransitionError::AlreadyTerminal { .. })
        ));
        assert!(matches!(
            call.apply_policy(
                ToolPolicyDecision::Deny {
                    reason: "late".into()
                },
                now
            ),
            Err(ToolTransitionError::AlreadyTerminal { .. })
        ));
        assert!(matches!(
            call.mark_dispatched(now),
            Err(ToolTransitionError::AlreadyTerminal { .. })
        ));
    }

    #[test]
    fn denied_and_waiting_approval_transitions() {
        let now = Utc::now();
        let mut denied = ToolCallRecord::from_request("s1", "r1", "t1", "s", "t", "{}", now);
        denied
            .apply_policy(
                ToolPolicyDecision::Deny {
                    reason: "no".into(),
                },
                now,
            )
            .unwrap();
        assert_eq!(denied.phase, ToolPhase::Denied);
        assert!(matches!(
            denied.mark_dispatched(now),
            Err(ToolTransitionError::AlreadyTerminal { .. })
        ));

        let mut waiting = ToolCallRecord::from_request("s1", "r1", "t2", "s", "t", "{}", now);
        waiting
            .apply_policy(
                ToolPolicyDecision::RequireApproval {
                    summary: "confirm".into(),
                },
                now,
            )
            .unwrap();
        assert_eq!(waiting.phase, ToolPhase::WaitingApproval);
        assert!(matches!(
            waiting.mark_dispatched(now),
            Err(ToolTransitionError::CannotDispatch { .. })
        ));
        waiting
            .apply_policy(ToolPolicyDecision::Allow, now)
            .unwrap();
        waiting.mark_dispatched(now).unwrap();
        assert_eq!(waiting.phase, ToolPhase::Dispatched);
        assert!(matches!(
            waiting.apply_policy(ToolPolicyDecision::Allow, now),
            Err(ToolTransitionError::PolicyLocked { .. })
        ));
    }

    #[test]
    fn unknown_recovery_is_terminal_and_idempotent() {
        let now = Utc::now();
        let mut call = ToolCallRecord::from_request("s1", "r1", "t1", "s", "t", "{}", now);
        call.apply_policy(ToolPolicyDecision::Allow, now).unwrap();
        call.mark_dispatched(now).unwrap();
        call.mark_unknown(now);
        assert_eq!(call.phase, ToolPhase::Unknown);
        assert!(call.is_terminal());
        call.mark_unknown(now);
        assert_eq!(call.phase, ToolPhase::Unknown);
        assert!(matches!(
            call.apply_receipt(&receipt("t1", ToolPhase::Completed), now),
            Err(ToolTransitionError::AlreadyTerminal { .. })
        ));
    }
}
