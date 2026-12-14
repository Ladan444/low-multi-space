//! Internal Zero-MCP value bus for headless agents and workflow nodes.
//!
//! Process execution lives in `lms-pty` (stdin/stdout streaming, timeouts,
//! process-tree cancellation); this crate only fans out resulting
//! [`NodeValue`] payloads to consumers.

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
    async fn bus_fans_out_values() {
        let bus = WorkflowBus::new(8);
        let mut rx = bus.subscribe();
        let node = NodeId::new("n1").expect("id");
        let value = Arc::new(NodeValue::text("payload"));
        assert_eq!(bus.publish(node.clone(), Arc::clone(&value)), 1);
        let event = rx.recv().await.expect("event");
        assert_eq!(event.node, node);
        assert_eq!(event.value.as_ref(), value.as_ref());
    }
}
