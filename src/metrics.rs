use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskMetrics {
    #[serde(default)]
    pub queue_wait_ms: u64,
    /// Legacy aggregate from tab selection through send and dispatch pacing.
    #[serde(default)]
    pub cdp_dispatch_wait_ms: u64,
    /// Legacy post-send watchdog time minus acceptance, not model inference.
    #[serde(default)]
    pub generation_ms: u64,
    /// The initial UI-lock wait, excluding tab selection and lock hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_ui_lock_wait_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_connect_ms: Option<u64>,
    /// Under-lock browser readiness, gates, attachments and send confirmation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_prepare_and_send_ms: Option<u64>,
    /// Entire initial UI-lock hold, including activation and configured pacing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_ui_lock_held_ms: Option<u64>,
    /// Post-send observation, including monitoring/worker/tool/acceptance time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_send_observation_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_submit_to_claim_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_submit_to_first_successful_tool_ms: Option<u64>,
    #[serde(default)]
    pub mcp_tool_calls: u64,
    #[serde(default)]
    pub mcp_tool_time_ms: u64,
    #[serde(default)]
    pub acceptance_ms: u64,
    #[serde(default)]
    pub worktree_prepare_ms: u64,
    /// Count of rate-limit responses observed, including terminal exits.
    #[serde(default)]
    pub rate_limit_events: u64,
    /// Count of actual retry attempts, not advisory cooldowns.
    #[serde(default)]
    pub rate_limit_retries: u64,
    #[serde(default)]
    pub verification_preset_attempts: u64,
    #[serde(default)]
    pub verification_cache_hits: u64,
    #[serde(default)]
    pub total_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model_turns: Option<u64>,
    /// Serialized MCP call parameters, excluding the JSON-RPC/HTTP envelope.
    #[serde(default)]
    pub mcp_request_bytes: u64,
    /// Serialized MCP tool result, excluding the JSON-RPC/HTTP envelope.
    #[serde(default)]
    pub mcp_response_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_input_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_active_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rework_count: Option<u64>,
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
    // Sums of measured task spans; they may overlap and are not wall time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_ui_lock_wait_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_connect_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_prepare_and_send_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_ui_lock_held_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_send_observation_ms: Option<u64>,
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
    #[serde(default)]
    pub worktree_prepare_ms: u64,
    #[serde(default)]
    pub mcp_request_bytes: u64,
    #[serde(default)]
    pub mcp_response_bytes: u64,
    #[serde(default)]
    pub rate_limit_events: u64,
    #[serde(default)]
    pub rate_limit_retries: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_wait_ms: Option<u64>,
    #[serde(default)]
    pub verification_preset_attempts: u64,
    #[serde(default)]
    pub verification_cache_hits: u64,
    #[serde(default)]
    pub merge_preflight_ms: u64,
}

impl BatchMetrics {
    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

impl BatchMetrics {
    pub fn add(&mut self, metrics: &TaskMetrics) {
        fn add_observed(sum: &mut Option<u64>, value: Option<u64>) {
            if let Some(value) = value {
                *sum = Some(sum.unwrap_or(0).saturating_add(value));
            }
        }
        add_observed(&mut self.cdp_ui_lock_wait_ms, metrics.cdp_ui_lock_wait_ms);
        add_observed(&mut self.cdp_connect_ms, metrics.cdp_connect_ms);
        add_observed(
            &mut self.cdp_prepare_and_send_ms,
            metrics.cdp_prepare_and_send_ms,
        );
        add_observed(&mut self.cdp_ui_lock_held_ms, metrics.cdp_ui_lock_held_ms);
        add_observed(
            &mut self.post_send_observation_ms,
            metrics.post_send_observation_ms,
        );
        add_observed(&mut self.rate_limit_wait_ms, metrics.rate_limit_wait_ms);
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
        self.worktree_prepare_ms = self
            .worktree_prepare_ms
            .saturating_add(metrics.worktree_prepare_ms);
        self.mcp_request_bytes = self
            .mcp_request_bytes
            .saturating_add(metrics.mcp_request_bytes);
        self.mcp_response_bytes = self
            .mcp_response_bytes
            .saturating_add(metrics.mcp_response_bytes);
        self.rate_limit_events = self
            .rate_limit_events
            .saturating_add(metrics.rate_limit_events);
        self.rate_limit_retries = self
            .rate_limit_retries
            .saturating_add(metrics.rate_limit_retries);
        self.verification_preset_attempts = self
            .verification_preset_attempts
            .saturating_add(metrics.verification_preset_attempts);
        self.verification_cache_hits = self
            .verification_cache_hits
            .saturating_add(metrics.verification_cache_hits);
        self.task_total_ms = self.task_total_ms.saturating_add(metrics.total_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observed_phase_spans_and_rate_limit_events_aggregate_independently() {
        let mut batch = BatchMetrics::default();
        batch.add(&TaskMetrics::default());
        assert_eq!(batch.cdp_ui_lock_wait_ms, None);
        assert_eq!(batch.rate_limit_wait_ms, None);
        batch.add(&TaskMetrics {
            cdp_ui_lock_wait_ms: Some(0),
            cdp_prepare_and_send_ms: Some(10),
            rate_limit_events: 1,
            ..Default::default()
        });
        assert_eq!(batch.cdp_ui_lock_wait_ms, Some(0));
        assert_eq!(batch.rate_limit_events, 1);
        assert_eq!(batch.rate_limit_retries, 0);
        assert_eq!(batch.rate_limit_wait_ms, None);
        batch.add(&TaskMetrics {
            cdp_prepare_and_send_ms: Some(20),
            rate_limit_events: 2,
            rate_limit_retries: 1,
            rate_limit_wait_ms: Some(30),
            ..Default::default()
        });
        assert_eq!(batch.cdp_prepare_and_send_ms, Some(30));
        assert_eq!(batch.rate_limit_events, 3);
        assert_eq!(batch.rate_limit_retries, 1);
        assert_eq!(batch.rate_limit_wait_ms, Some(30));
    }

    #[test]
    fn externally_measured_values_remain_unknown_when_not_supplied() {
        let old_report = serde_json::json!({
            "queue_wait_ms": 4,
            "total_ms": 10
        });
        let metrics: TaskMetrics = serde_json::from_value(old_report).unwrap();
        assert_eq!(metrics.agent_model_turns, None);
        assert_eq!(metrics.human_active_ms, None);
        assert_eq!(metrics.mcp_request_bytes, 0);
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
