use betterlite_router::routing_groups::group::MAX_MODEL_PRIORITY;

use super::{ANY_MAP, FLAG, INTEGER, NUMBER, TEXT, TEXT_LIST, TEXT_LIST_MAP};
use crate::routes::key_management::openapi::{Field, Fill, Node};

const PRIORITY: Node = Node::Bounded(
    "integer",
    &[("maximum", MAX_MODEL_PRIORITY), ("minimum", 1)],
);
const WEIGHT: Node = Node::Bounded("number", &[("minimum", 0)]);

pub(super) const RETRY_POLICY_TEXT: &str = "Use this to set a custom number of retries per exception type\n\
If RateLimitErrorRetries = 3, then 3 retries will be made for RateLimitError\n\
Mapping of Exception type to number of retries\n\
https://docs.litellm.ai/docs/exception_mapping";

pub(super) const RETRY_POLICY: [Field; 9] = [
    ("BadRequestErrorRetries", INTEGER, Fill::Null, None),
    ("AuthenticationErrorRetries", INTEGER, Fill::Null, None),
    ("TimeoutErrorRetries", INTEGER, Fill::Null, None),
    ("RateLimitErrorRetries", INTEGER, Fill::Null, None),
    (
        "ContentPolicyViolationErrorRetries",
        INTEGER,
        Fill::Null,
        None,
    ),
    ("InternalServerErrorRetries", INTEGER, Fill::Null, None),
    ("ServiceUnavailableErrorRetries", INTEGER, Fill::Null, None),
    ("NotFoundErrorRetries", INTEGER, Fill::Null, None),
    ("DefaultRetries", INTEGER, Fill::Null, None),
];

pub(super) const ROUTING_GROUP: [Field; 5] = [
    ("group_name", TEXT, Fill::Required, None),
    ("models", TEXT_LIST, Fill::Required, None),
    ("routing_strategy", TEXT, Fill::Required, None),
    ("routing_strategy_args", ANY_MAP, Fill::Null, None),
    (
        "model_priorities",
        Node::Map(&PRIORITY),
        Fill::Null,
        Some(
            "For priority groups, every model's priority. Lower numbers are tried first; equal numbers share traffic.",
        ),
    ),
];

pub(super) const UPDATE_ROUTER_CONFIG: [Field; 19] = [
    ("routing_strategy_args", ANY_MAP, Fill::Null, None),
    ("routing_strategy", TEXT, Fill::Null, None),
    (
        "routing_groups",
        Node::List(&Node::Ref("RoutingGroup")),
        Fill::Null,
        None,
    ),
    ("retry_policy", Node::Ref("RetryPolicy"), Fill::Null, None),
    (
        "model_group_retry_policy",
        Node::Map(&Node::Ref("RetryPolicy")),
        Fill::Null,
        None,
    ),
    (
        "model_group_affinity_config",
        TEXT_LIST_MAP,
        Fill::Null,
        None,
    ),
    ("allowed_fails", INTEGER, Fill::Null, None),
    ("cooldown_time", NUMBER, Fill::Null, None),
    ("num_retries", INTEGER, Fill::Null, None),
    ("timeout", NUMBER, Fill::Null, None),
    ("max_retries", INTEGER, Fill::Null, None),
    ("retry_after", NUMBER, Fill::Null, None),
    ("fallbacks", Node::List(&ANY_MAP), Fill::Null, None),
    (
        "context_window_fallbacks",
        Node::List(&ANY_MAP),
        Fill::Null,
        None,
    ),
    (
        "model_group_alias",
        Node::Map(&Node::Either(&[TEXT, ANY_MAP])),
        Fill::EmptyMap,
        None,
    ),
    ("enable_tag_filtering", FLAG, Fill::Null, None),
    (
        "weights",
        Node::Keyed(&Node::Keyed(&WEIGHT)),
        Fill::Null,
        None,
    ),
    ("tag_routing_prefix", TEXT, Fill::Null, None),
    (
        "optional_pre_call_checks",
        Node::List(&Node::Choice(&[
            "prompt_caching",
            "router_budget_limiting",
            "responses_api_deployment_check",
            "deployment_affinity",
            "session_affinity",
            "forward_client_headers_by_model_group",
            "enforce_model_rate_limits",
            "encrypted_content_affinity",
        ])),
        Fill::Null,
        None,
    ),
];
