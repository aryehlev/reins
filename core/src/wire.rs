//! The wire tap: every message the engine produces, as the JSON a wire peer would see.
//!
//! The engine runs native controllers and adapters in process, but everything it hands them or
//! receives from them has a wire form: a decide request and reply (contract 2), an invoke request
//! and reply for each model and tool call (contract 3), every event, and every reply to a host
//! operation (contract 1). A [`Tap`] installed with
//! [`EngineBuilder::tap`](crate::engine::EngineBuilder::tap) receives each of them.
//!
//! [`SchemaCheck`] is the test-mode assertion hook: it validates every message against the
//! embedded schemas of `reins-protocol` and records what does not validate, so a test can assert
//! that an engine only ever produced valid protocol messages.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use reins_protocol::schema::Definition;
use serde_json::Value;

/// What a tapped message is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageKind {
    /// A decide request the engine sent to a controller.
    DecideRequest,
    /// The reply of a controller (for a native controller: the wire form of its decision).
    DecideReply,
    /// The invoke request equivalent to a model or tool call.
    InvokeRequest,
    /// The invoke reply equivalent to what the adapter returned.
    InvokeReply,
    /// An event, durable or ephemeral.
    Event,
    /// The reply to a host operation, with the operation's name.
    HostReply(&'static str),
    /// A notification of a subscription (`event` or `end`).
    Notification,
}

/// Receives every message the engine produces.
pub trait Tap: Send + Sync {
    /// One message.
    fn message(&self, kind: MessageKind, message: &Value);
}

/// Validates every tapped message against the embedded schemas.
#[derive(Debug, Default)]
pub struct SchemaCheck {
    seen: AtomicUsize,
    kinds: Mutex<Vec<MessageKind>>,
    problems: Mutex<Vec<String>>,
}

impl SchemaCheck {
    /// A check that has seen nothing.
    pub fn new() -> Self {
        Self::default()
    }

    /// How many messages were validated.
    pub fn seen(&self) -> usize {
        self.seen.load(Ordering::SeqCst)
    }

    /// Whether at least one message of this kind was validated.
    pub fn saw(&self, kind: MessageKind) -> bool {
        self.kinds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&kind)
    }

    /// Every message that did not validate, with the issues.
    pub fn problems(&self) -> Vec<String> {
        self.problems
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Panic with the problems when a message did not validate.
    ///
    /// # Panics
    ///
    /// When any tapped message failed validation.
    pub fn assert_clean(&self) {
        let problems = self.problems();
        assert!(
            problems.is_empty(),
            "{} of {} messages did not validate:\n{}",
            problems.len(),
            self.seen(),
            problems.join("\n")
        );
    }

    fn definition(kind: MessageKind, message: &Value) -> Option<Definition> {
        match kind {
            MessageKind::DecideRequest => Some(Definition::DECIDE_REQUEST),
            MessageKind::DecideReply => Some(Definition::DECIDE_REPLY),
            MessageKind::InvokeRequest => Some(Definition::INVOKE_REQUEST),
            MessageKind::InvokeReply => Some(Definition::INVOKE_REPLY),
            MessageKind::Event => Some(Definition::EVENT),
            MessageKind::HostReply(op) => Definition::host_reply(op),
            MessageKind::Notification => match message.get("op").and_then(Value::as_str) {
                Some("end") => Some(Definition::END_NOTIFICATION),
                _ => Some(Definition::EVENT_NOTIFICATION),
            },
        }
    }
}

impl Tap for SchemaCheck {
    fn message(&self, kind: MessageKind, message: &Value) {
        self.seen.fetch_add(1, Ordering::SeqCst);
        {
            let mut kinds = self.kinds.lock().unwrap_or_else(PoisonError::into_inner);
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        let problem = match Self::definition(kind, message) {
            None => Some(format!("{kind:?}: no schema definition")),
            Some(definition) => definition.validate(message).err().map(|issues| {
                let details: Vec<String> = issues
                    .iter()
                    .map(|issue| format!("{} {}", issue.path, issue.message))
                    .collect();
                format!("{kind:?} {message}: {}", details.join("; "))
            }),
        };
        if let Some(problem) = problem {
            self.problems
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(problem);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn invalid_messages_are_recorded() {
        let check = SchemaCheck::new();
        check.message(
            MessageKind::Event,
            &json!({"type": "run.status", "run": "r", "seq": 2, "status": "running"}),
        );
        check.assert_clean();
        check.message(
            MessageKind::Event,
            &json!({"type": "run.status", "run": "r", "seq": 0, "status": "running"}),
        );
        assert_eq!(check.problems().len(), 1);
        assert_eq!(check.seen(), 2);
        assert!(check.saw(MessageKind::Event));
    }
}
