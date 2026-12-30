//! Core-owned per-session message queue.
//!
//! Normal user messages submitted while a session is busy are held here by
//! `neogent-core` instead of being pushed into a framework-internal follow-up
//! queue. That ownership is what makes editing, deleting, and failure-pausing
//! reliable.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::contracts::{QueueItemId, SessionId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueState {
    Active,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub id: QueueItemId,
    pub session_id: SessionId,
    pub position: u64,
    pub content: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum QueueError {
    #[error("queued message content cannot be empty")]
    EmptyContent,
    #[error("queued message not found: {0}")]
    NotFound(QueueItemId),
}

/// Ordered queue for a single session.
///
/// Every mutating operation requires `&mut self`; `take_next` both removes the
/// head item and refuses to do so while paused, so an item can only be claimed
/// by one dispatcher.
#[derive(Debug, Clone)]
pub struct MessageQueue {
    session_id: SessionId,
    state: QueueState,
    items: Vec<QueuedMessage>,
    next_position: u64,
}

impl MessageQueue {
    pub fn new(session_id: impl Into<SessionId>) -> Self {
        Self {
            session_id: session_id.into(),
            state: QueueState::Active,
            items: Vec::new(),
            next_position: 0,
        }
    }

    /// Rebuild a queue from persisted items, sorting by position.
    pub fn restore(
        session_id: impl Into<SessionId>,
        state: QueueState,
        mut items: Vec<QueuedMessage>,
    ) -> Self {
        items.sort_by_key(|item| item.position);
        let next_position = items
            .last()
            .map_or(0, |item| item.position.saturating_add(1));
        Self {
            session_id: session_id.into(),
            state,
            items,
            next_position,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn state(&self) -> QueueState {
        self.state
    }

    pub fn is_paused(&self) -> bool {
        self.state == QueueState::Paused
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn pause(&mut self) {
        self.state = QueueState::Paused;
    }

    pub fn resume(&mut self) {
        self.state = QueueState::Active;
    }

    pub fn set_state(&mut self, state: QueueState) {
        self.state = state;
    }

    /// Snapshot of queued messages ordered by queue position.
    pub fn list(&self) -> Vec<QueuedMessage> {
        self.items.clone()
    }

    pub fn get(&self, id: &str) -> Option<&QueuedMessage> {
        self.items.iter().find(|item| item.id == id)
    }

    /// Append a new message at the tail of the queue.
    pub fn enqueue(&mut self, content: impl Into<String>) -> Result<QueuedMessage, QueueError> {
        let content = content.into();
        if content.trim().is_empty() {
            return Err(QueueError::EmptyContent);
        }
        let item = QueuedMessage {
            id: Uuid::new_v4().to_string(),
            session_id: self.session_id.clone(),
            position: self.next_position,
            content,
            created_at: Utc::now(),
        };
        self.next_position = self.next_position.saturating_add(1);
        self.items.push(item.clone());
        Ok(item)
    }

    /// Replace the content of a queued message without changing its order.
    pub fn edit(
        &mut self,
        id: &str,
        content: impl Into<String>,
    ) -> Result<QueuedMessage, QueueError> {
        let content = content.into();
        if content.trim().is_empty() {
            return Err(QueueError::EmptyContent);
        }
        let item = self
            .items
            .iter_mut()
            .find(|item| item.id == id)
            .ok_or_else(|| QueueError::NotFound(id.to_string()))?;
        item.content = content;
        Ok(item.clone())
    }

    /// Remove and return a queued message.
    pub fn remove(&mut self, id: &str) -> Result<QueuedMessage, QueueError> {
        let index = self
            .items
            .iter()
            .position(|item| item.id == id)
            .ok_or_else(|| QueueError::NotFound(id.to_string()))?;
        Ok(self.items.remove(index))
    }

    /// Inspect the next item that would be dispatched, if dispatching is
    /// currently allowed.
    pub fn peek_next(&self) -> Option<&QueuedMessage> {
        if self.is_paused() {
            return None;
        }
        self.items.first()
    }

    /// Claim the next item for dispatch. Returns `None` while paused or empty.
    pub fn take_next(&mut self) -> Option<QueuedMessage> {
        if self.is_paused() || self.items.is_empty() {
            return None;
        }
        Some(self.items.remove(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enqueue_edit_remove_and_list_keep_order() {
        let mut queue = MessageQueue::new("s1");
        assert!(queue.is_empty());
        let first = queue.enqueue("first").unwrap();
        let second = queue.enqueue("second").unwrap();
        let third = queue.enqueue("third").unwrap();
        assert_eq!(first.position, 0);
        assert_eq!(second.position, 1);
        assert_eq!(third.position, 2);
        assert_eq!(queue.len(), 3);

        let edited = queue.edit(&second.id, "second edited").unwrap();
        assert_eq!(edited.position, 1);
        assert_eq!(edited.content, "second edited");

        let listed: Vec<String> = queue.list().into_iter().map(|m| m.content).collect();
        assert_eq!(listed, vec!["first", "second edited", "third"]);

        let removed = queue.remove(&first.id).unwrap();
        assert_eq!(removed.content, "first");
        assert_eq!(queue.len(), 2);
        assert!(queue.get(&first.id).is_none());
        assert!(matches!(
            queue.remove(&first.id),
            Err(QueueError::NotFound(_))
        ));
        assert!(matches!(
            queue.edit("missing", "x"),
            Err(QueueError::NotFound(_))
        ));
    }

    #[test]
    fn rejects_empty_or_whitespace_content() {
        let mut queue = MessageQueue::new("s1");
        assert_eq!(
            queue.enqueue("   \n").unwrap_err(),
            QueueError::EmptyContent
        );
        let item = queue.enqueue("ok").unwrap();
        assert_eq!(
            queue.edit(&item.id, "").unwrap_err(),
            QueueError::EmptyContent
        );
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn paused_queue_refuses_dispatch_until_resumed() {
        let mut queue = MessageQueue::new("s1");
        queue.enqueue("a").unwrap();
        queue.enqueue("b").unwrap();
        queue.pause();
        assert_eq!(queue.state(), QueueState::Paused);
        assert!(queue.peek_next().is_none());
        assert!(queue.take_next().is_none());
        assert_eq!(queue.len(), 2);

        queue.resume();
        assert_eq!(queue.take_next().unwrap().content, "a");
        assert_eq!(queue.take_next().unwrap().content, "b");
        assert!(queue.take_next().is_none());
    }

    #[test]
    fn restore_sorts_and_continues_positions() {
        let queue = MessageQueue::restore(
            "s1",
            QueueState::Paused,
            vec![
                QueuedMessage {
                    id: "b".into(),
                    session_id: "s1".into(),
                    position: 4,
                    content: "second".into(),
                    created_at: Utc::now(),
                },
                QueuedMessage {
                    id: "a".into(),
                    session_id: "s1".into(),
                    position: 2,
                    content: "first".into(),
                    created_at: Utc::now(),
                },
            ],
        );
        assert_eq!(queue.state(), QueueState::Paused);
        let ids: Vec<String> = queue.list().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, vec!["a", "b"]);

        let mut queue = queue;
        queue.resume();
        let next = queue.enqueue("third").unwrap();
        assert_eq!(next.position, 5);
    }
}
