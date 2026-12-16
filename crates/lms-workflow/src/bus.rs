//! In-process fan-out bus for node payloads.
//!
//! The workflow engine delivers inputs along graph edges itself; this bus is
//! for status consumers and the run inspector, not for input delivery.

use std::sync::Arc;

use lms_types::{NodeId, NodeValue};
use tokio::sync::broadcast;

/// A published bus event.
#[derive(Debug, Clone)]
pub struct NodeEvent {
    pub node: NodeId,
    pub value: Arc<NodeValue>,
}

/// Fan-out bus for node values.
#[derive(Debug, Clone)]
pub struct WorkflowBus {
    sender: broadcast::Sender<NodeEvent>,
}

impl WorkflowBus {
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity.max(1));
        Self { sender }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<NodeEvent> {
        self.sender.subscribe()
    }

    /// Publish a value; returns the number of active receivers.
    pub fn publish(&self, node: NodeId, value: Arc<NodeValue>) -> usize {
        self.sender.send(NodeEvent { node, value }).unwrap_or(0)
    }

    pub fn receiver_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn publish_reaches_subscribers() {
        let bus = WorkflowBus::new(8);
        let mut receiver = bus.subscribe();
        let value = Arc::new(NodeValue::text("payload"));
        assert_eq!(
            bus.publish(NodeId::new("n1").expect("id"), value.clone()),
            1
        );
        let event = receiver.recv().await.expect("event");
        assert_eq!(event.node, NodeId::new("n1").expect("id"));
        assert_eq!(event.value.as_ref(), value.as_ref());
    }

    #[test]
    fn publishing_without_receivers_is_not_an_error() {
        let bus = WorkflowBus::new(1);
        assert_eq!(
            bus.publish(NodeId::new("n1").expect("id"), Arc::new(NodeValue::Signal)),
            0
        );
    }
}
