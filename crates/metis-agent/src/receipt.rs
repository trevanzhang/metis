//! `ToolReceipt` tracking.
//!
//! Every tool call gets a receipt with an explicit lifecycle:
//! `NotDispatched -> Dispatched -> Completed | Failed | Unknown` (or
//! `NotDispatched -> Denied`). A receipt is keyed by the provider's
//! `tool_call_id`, and once a call was dispatched (or ended `Unknown`) the
//! same id can never be dispatched again — no silent replay after a
//! cancellation or lost connection.

use std::collections::HashMap;
use std::sync::Mutex;

use metis_core::contracts::{ToolCallId, ToolPhase, ToolReceipt};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReceiptError {
    #[error("receipt not found for tool_call_id '{0}'")]
    NotFound(ToolCallId),
    #[error("tool_call_id '{id}' was already dispatched (phase {phase:?}); silent replay refused")]
    AlreadyDispatched { id: ToolCallId, phase: ToolPhase },
    #[error("invalid receipt transition for '{id}': {from:?} -> {to:?}")]
    InvalidTransition {
        id: ToolCallId,
        from: ToolPhase,
        to: ToolPhase,
    },
}

#[derive(Debug, Default)]
struct TrackerInner {
    order: Vec<ToolCallId>,
    receipts: HashMap<ToolCallId, ToolReceipt>,
}

/// Thread-safe receipt store shared by the policy gate, tool wrappers and the
/// adapter's event translator.
#[derive(Debug, Default)]
pub struct ReceiptTracker {
    inner: Mutex<TrackerInner>,
}

impl ReceiptTracker {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TrackerInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, id: &str) -> Option<ToolReceipt> {
        self.lock().receipts.get(id).cloned()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.lock().receipts.contains_key(id)
    }

    pub fn list(&self) -> Vec<ToolReceipt> {
        let guard = self.lock();
        guard
            .order
            .iter()
            .filter_map(|id| guard.receipts.get(id).cloned())
            .collect()
    }

    pub fn ids(&self) -> Vec<ToolCallId> {
        self.lock().order.clone()
    }

    /// Record a call as not yet dispatched. Idempotent while the receipt is
    /// still `NotDispatched`; any terminal/in-flight state refuses replay.
    pub fn ensure_not_dispatched(
        &self,
        id: &str,
        server_name: &str,
        tool_name: &str,
    ) -> Result<ToolReceipt, ReceiptError> {
        let mut guard = self.lock();
        if let Some(existing) = guard.receipts.get(id) {
            if existing.phase == ToolPhase::NotDispatched {
                return Ok(existing.clone());
            }
            return Err(ReceiptError::AlreadyDispatched {
                id: id.to_string(),
                phase: existing.phase,
            });
        }
        let receipt = ToolReceipt {
            tool_call_id: id.to_string(),
            server_name: server_name.to_string(),
            tool_name: tool_name.to_string(),
            phase: ToolPhase::NotDispatched,
            verifiable: true,
            summary: None,
            error: None,
        };
        guard.order.push(id.to_string());
        guard.receipts.insert(id.to_string(), receipt.clone());
        Ok(receipt)
    }

    /// Mark a call denied. Terminal receipts (`Completed`, `Failed`,
    /// `Unknown`, `Denied`) are never overwritten.
    pub fn mark_denied(
        &self,
        id: &str,
        server_name: &str,
        tool_name: &str,
        reason: &str,
    ) -> ToolReceipt {
        let mut guard = self.lock();
        if let Some(existing) = guard.receipts.get_mut(id) {
            match existing.phase {
                ToolPhase::NotDispatched | ToolPhase::WaitingApproval | ToolPhase::Dispatched => {
                    existing.phase = ToolPhase::Denied;
                    existing.verifiable = true;
                    existing.error = Some(reason.to_string());
                }
                ToolPhase::Completed
                | ToolPhase::Failed
                | ToolPhase::Unknown
                | ToolPhase::Denied => {}
            }
            return existing.clone();
        }
        let receipt = ToolReceipt {
            tool_call_id: id.to_string(),
            server_name: server_name.to_string(),
            tool_name: tool_name.to_string(),
            phase: ToolPhase::Denied,
            verifiable: true,
            summary: None,
            error: Some(reason.to_string()),
        };
        guard.order.push(id.to_string());
        guard.receipts.insert(id.to_string(), receipt.clone());
        receipt
    }

    /// Atomically move `NotDispatched -> WaitingApproval` before emitting an
    /// approval request.
    pub fn mark_waiting_approval(&self, id: &str) -> Result<ToolReceipt, ReceiptError> {
        let mut guard = self.lock();
        let Some(receipt) = guard.receipts.get_mut(id) else {
            return Err(ReceiptError::NotFound(id.to_string()));
        };
        match receipt.phase {
            ToolPhase::NotDispatched | ToolPhase::WaitingApproval => {
                receipt.phase = ToolPhase::WaitingApproval;
                Ok(receipt.clone())
            }
            from => Err(ReceiptError::InvalidTransition {
                id: id.to_string(),
                from,
                to: ToolPhase::WaitingApproval,
            }),
        }
    }

    /// After the user approved, move `WaitingApproval -> NotDispatched` so the
    /// normal dispatch path (`claim_dispatch`) still applies exactly once.
    pub fn approve_waiting(&self, id: &str) -> Result<ToolReceipt, ReceiptError> {
        let mut guard = self.lock();
        let Some(receipt) = guard.receipts.get_mut(id) else {
            return Err(ReceiptError::NotFound(id.to_string()));
        };
        match receipt.phase {
            ToolPhase::WaitingApproval => {
                receipt.phase = ToolPhase::NotDispatched;
                Ok(receipt.clone())
            }
            ToolPhase::NotDispatched => Ok(receipt.clone()),
            from => Err(ReceiptError::InvalidTransition {
                id: id.to_string(),
                from,
                to: ToolPhase::NotDispatched,
            }),
        }
    }

    /// Atomically move `NotDispatched -> Dispatched` right before the side
    /// effect is started. Refuses any other state, which is what prevents a
    /// cancelled/unknown call from being silently replayed.
    pub fn claim_dispatch(&self, id: &str) -> Result<ToolReceipt, ReceiptError> {
        let mut guard = self.lock();
        let Some(receipt) = guard.receipts.get_mut(id) else {
            return Err(ReceiptError::NotFound(id.to_string()));
        };
        if receipt.phase != ToolPhase::NotDispatched {
            return Err(ReceiptError::AlreadyDispatched {
                id: id.to_string(),
                phase: receipt.phase,
            });
        }
        receipt.phase = ToolPhase::Dispatched;
        receipt.verifiable = false;
        Ok(receipt.clone())
    }

    /// `Dispatched -> Completed` (or `Completed` idempotently).
    pub fn complete(&self, id: &str, summary: Option<String>) -> Result<ToolReceipt, ReceiptError> {
        let mut guard = self.lock();
        let Some(receipt) = guard.receipts.get_mut(id) else {
            return Err(ReceiptError::NotFound(id.to_string()));
        };
        match receipt.phase {
            ToolPhase::Dispatched | ToolPhase::Completed => {
                receipt.phase = ToolPhase::Completed;
                receipt.verifiable = true;
                receipt.summary = summary;
                Ok(receipt.clone())
            }
            from => Err(ReceiptError::InvalidTransition {
                id: id.to_string(),
                from,
                to: ToolPhase::Completed,
            }),
        }
    }

    /// `Dispatched -> Failed` (explicit failure reported by the tool/server).
    pub fn mark_failed(&self, id: &str, error: String) -> Result<ToolReceipt, ReceiptError> {
        let mut guard = self.lock();
        let Some(receipt) = guard.receipts.get_mut(id) else {
            return Err(ReceiptError::NotFound(id.to_string()));
        };
        match receipt.phase {
            ToolPhase::Dispatched | ToolPhase::Failed => {
                receipt.phase = ToolPhase::Failed;
                receipt.verifiable = true;
                receipt.error = Some(error);
                Ok(receipt.clone())
            }
            from => Err(ReceiptError::InvalidTransition {
                id: id.to_string(),
                from,
                to: ToolPhase::Failed,
            }),
        }
    }

    /// `Dispatched -> Unknown` with `verifiable = false`. Used when the call
    /// was dispatched but the result was lost (cancelled mid-flight, timeout,
    /// connection dropped).
    pub fn mark_unknown(&self, id: &str, reason: String) -> Result<ToolReceipt, ReceiptError> {
        let mut guard = self.lock();
        let Some(receipt) = guard.receipts.get_mut(id) else {
            return Err(ReceiptError::NotFound(id.to_string()));
        };
        match receipt.phase {
            ToolPhase::Dispatched | ToolPhase::Unknown => {
                receipt.phase = ToolPhase::Unknown;
                receipt.verifiable = false;
                receipt.error = Some(reason);
                Ok(receipt.clone())
            }
            from => Err(ReceiptError::InvalidTransition {
                id: id.to_string(),
                from,
                to: ToolPhase::Unknown,
            }),
        }
    }

    /// Close out anything left pending when a run ends.
    ///
    /// - `Dispatched` (no receipt recorded) becomes `Unknown`, never
    ///   `Completed`, so a reconnect cannot be mistaken for proof of success.
    /// - `NotDispatched` becomes `Denied` (cancelled before dispatch, or never
    ///   reached dispatch).
    ///
    /// Returns only receipts whose phase changed.
    pub fn finalize_pending(&self, cancelled: bool) -> Vec<ToolReceipt> {
        let mut guard = self.lock();
        let mut changed = Vec::new();
        for id in guard.order.clone() {
            let Some(receipt) = guard.receipts.get_mut(&id) else {
                continue;
            };
            match receipt.phase {
                ToolPhase::Dispatched => {
                    receipt.phase = ToolPhase::Unknown;
                    receipt.verifiable = false;
                    receipt.error = Some(if cancelled {
                        "run ended or was cancelled while the tool was in flight; result unknown"
                            .to_string()
                    } else {
                        "run ended before the tool result was recorded; result unknown".to_string()
                    });
                    changed.push(receipt.clone());
                }
                ToolPhase::NotDispatched | ToolPhase::WaitingApproval => {
                    receipt.phase = ToolPhase::Denied;
                    receipt.verifiable = true;
                    receipt.error = Some(if cancelled {
                        "cancelled before dispatch".to_string()
                    } else {
                        "not dispatched before the run ended".to_string()
                    });
                    changed.push(receipt.clone());
                }
                _ => {}
            }
        }
        changed
    }
}
