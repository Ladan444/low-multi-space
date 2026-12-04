//! Payload values exchanged on the internal (Zero-MCP) data bus.
//!
//! Values are cheap to clone: the heavy variants are reference counted.
//! The bus itself uses `Arc<NodeValue>` so several consumers can observe
//! the same payload without copying.

use std::sync::Arc;

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum NodeValue {
    Empty,
    Bool(bool),
    Number(f64),
    Text(Arc<str>),
    Json(Arc<Value>),
    Bytes(Arc<[u8]>),
}

impl NodeValue {
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(Arc::from(value.into()))
    }

    pub fn json(value: Value) -> Self {
        Self::Json(Arc::new(value))
    }

    pub fn bytes(value: impl Into<Vec<u8>>) -> Self {
        Self::Bytes(Arc::from(value.into()))
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    /// Best-effort textual representation, used by debug/inspection UI.
    pub fn to_display_string(&self) -> String {
        match self {
            Self::Empty => String::new(),
            Self::Bool(v) => v.to_string(),
            Self::Number(v) => v.to_string(),
            Self::Text(v) => v.to_string(),
            Self::Json(v) => v.to_string(),
            Self::Bytes(v) => format!("<{} bytes>", v.len()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_cheap_to_clone() {
        let text = NodeValue::text("привет");
        let shared = Arc::new(text.clone());
        let cloned = Arc::clone(&shared);
        assert_eq!(cloned.to_display_string(), "привет");
        assert_eq!(NodeValue::Empty.to_display_string(), "");
    }

    #[test]
    fn bytes_report_length() {
        let value = NodeValue::bytes(vec![1, 2, 3, 4]);
        assert_eq!(value.to_display_string(), "<4 bytes>");
    }
}
