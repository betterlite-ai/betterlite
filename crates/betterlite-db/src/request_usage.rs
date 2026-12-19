pub mod baseline_capture;
pub mod discovery;
pub mod enqueue;
pub mod flush;
pub mod payload;
pub mod queues;
pub mod turn_enqueue;

use crate::autorouter_turn_sql::transaction::AutoRouterTurnTransaction;
use crate::baseline::flush::queue::BaselineQueue;
use crate::daily_records::projection::{CallTypeEndpoints, DailyPricing};
use crate::spend_log_storage::rows::SpendLogQueue;

use self::queues::UsageQueue;

// get_llm_router: the proxy's pricing catalog and calendar arrive through the caller, never an ambient import.
pub struct TurnEnvironment<'run, C> {
    pub pricing: &'run DailyPricing<'run, C>,
    pub endpoints: &'run dyn CallTypeEndpoints,
}

// The request-time queues one auto-router turn enqueue writes to; None stands for a run with no database client.
#[derive(Clone, Copy)]
pub struct AutorouterQueues<'run> {
    pub turns: &'run UsageQueue<AutoRouterTurnTransaction>,
    pub baseline: &'run BaselineQueue,
    pub logs: &'run SpendLogQueue,
}

#[cfg(test)]
pub(crate) mod fixtures {
    // The metadata a routed request logs, with the capture only when the case records one.
    pub(crate) fn turn_metadata(capture: Option<&str>) -> String {
        let mut metadata = String::from(
            r#"{"routing_decision":{"router_model_name":"auto-router","savings_baseline_model":"anthropic/claude-opus-5"}"#,
        );
        if let Some(observation) = capture {
            metadata.push_str(r#","autorouter_baseline_observation":"#);
            metadata.push_str(&serde_json::to_string(observation).unwrap());
        }
        metadata.push('}');
        metadata
    }

    // A successful routed request whose daily attribution and turn both build.
    pub(crate) fn turn_payload(metadata: &str) -> String {
        let quoted = serde_json::to_string(metadata).unwrap();
        format!(
            r#"{{"status":"success","model":"anthropic/claude-sonnet-5","model_group":"claude-sonnet-5","api_key":"sk-capture","user":"u1","session_id":"sess-1","startTime":"2026-01-02T03:04:05Z","endTime":"2026-01-02T03:04:06Z","prompt_tokens":3,"completion_tokens":4,"spend":0.25,"request_id":"req-log","model_id":"dep-1","custom_llm_provider":"anthropic","metadata":{quoted}}}"#
        )
    }
}
