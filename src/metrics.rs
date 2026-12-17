use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskMetrics {
    #[serde(default)]
    pub queue_wait_ms: u64,
    #[serde(default)]
    pub cdp_dispatch_wait_ms: u64,
    #[serde(default)]
    pub generation_ms: u64,
    #[serde(default)]
    pub mcp_tool_calls: u64,
    #[serde(default)]
    pub mcp_tool_time_ms: u64,
    #[serde(default)]
    pub acceptance_ms: u64,
    #[serde(default)]
    pub total_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model_turns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_request_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_response_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_input_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_active_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rework_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_cache_hits: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_wait_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_approval_wait_ms: Option<u64>,
}

impl TaskMetrics {
    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchMetrics {
    #[serde(default)]
    pub queue_wait_ms: u64,
    #[serde(default)]
    pub cdp_dispatch_wait_ms: u64,
    #[serde(default)]
    pub generation_ms: u64,
    #[serde(default)]
    pub mcp_tool_calls: u64,
    #[serde(default)]
    pub mcp_tool_time_ms: u64,
    #[serde(default)]
    pub acceptance_ms: u64,
    #[serde(default)]
    pub task_total_ms: u64,
    #[serde(default)]
    pub wall_total_ms: u64,
}

impl BatchMetrics {
    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn externally_measured_values_remain_unknown_when_not_supplied() {
        let old_report = serde_json::json!({
            "queue_wait_ms": 4,
            "total_ms": 10
        });
        let metrics: TaskMetrics = serde_json::from_value(old_report).unwrap();
        assert_eq!(metrics.agent_model_turns, None);
        assert_eq!(metrics.human_active_ms, None);
        assert_eq!(metrics.mcp_request_bytes, None);
        assert!(!metrics.is_zero());
        assert!(
            !serde_json::to_value(metrics)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("agent_model_turns")
        );
    }
}

impl BatchMetrics {
    pub fn add(&mut self, metrics: &TaskMetrics) {
        self.queue_wait_ms = self.queue_wait_ms.saturating_add(metrics.queue_wait_ms);
        self.cdp_dispatch_wait_ms = self
            .cdp_dispatch_wait_ms
            .saturating_add(metrics.cdp_dispatch_wait_ms);
        self.generation_ms = self.generation_ms.saturating_add(metrics.generation_ms);
        self.mcp_tool_calls = self.mcp_tool_calls.saturating_add(metrics.mcp_tool_calls);
        self.mcp_tool_time_ms = self
            .mcp_tool_time_ms
            .saturating_add(metrics.mcp_tool_time_ms);
        self.acceptance_ms = self.acceptance_ms.saturating_add(metrics.acceptance_ms);
        self.task_total_ms = self.task_total_ms.saturating_add(metrics.total_ms);
    }
}
