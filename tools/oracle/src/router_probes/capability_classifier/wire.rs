use betterlite_models::decisions::Json;
use betterlite_router::classifier_verdict::call::RequestKwargs;
use betterlite_router::complexity_scoring::decision::RoutingDecision;
use serde::{Deserialize, Serialize};

use crate::router_probes::llm_classifier::router::RouterFacts;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Function {
    #[default]
    Classify,
    Decision,
}

// the one scripted provider answer: its text and its price
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Reply {
    pub(super) content: String,
    pub(super) cost: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Payload {
    pub(super) function: Function,
    pub(super) max_output_tokens: u32,
    pub(super) prompt: String,
    pub(super) request_kwargs: Option<RequestKwargs>,
    pub(super) reply: Reply,
    pub(super) decision: RoutingDecision,
}

impl Default for Payload {
    fn default() -> Self {
        Self {
            function: Function::Classify,
            max_output_tokens: 4096,
            prompt: String::new(),
            request_kwargs: None,
            reply: Reply::default(),
            decision: RoutingDecision::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Fields {
    pub(super) outcome: Option<Json>,
    pub(super) calls: Vec<CallOut>,
    pub(super) decision: Option<Json>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CallOut {
    pub(super) model: String,
    pub(super) metadata: RequestKwargs,
    pub(super) session_id: Option<String>,
    pub(super) logging_off: Option<bool>,
    pub(super) request: Json,
    pub(super) router: RouterFacts,
}
