use self::router::{RETRY_POLICY, RETRY_POLICY_TEXT, ROUTING_GROUP, UPDATE_ROUTER_CONFIG};
use super::{Definition, Field, Fill, Node, Shape};

mod router;

const TEXT: Node = Node::Plain("string");
const NUMBER: Node = Node::Plain("number");
const INTEGER: Node = Node::Plain("integer");
const FLAG: Node = Node::Plain("boolean");
const ANY_LIST: Node = Node::List(&Node::Any);
const ANY_MAP: Node = Node::Map(&Node::Any);
const TEXT_LIST: Node = Node::List(&TEXT);
const TEXT_LIST_MAP: Node = Node::Map(&TEXT_LIST);
const INTEGER_MAP: Node = Node::Map(&INTEGER);
// PositiveInt
const POSITIVE: Node = Node::Bounded("integer", &[("exclusiveMinimum", 0)]);
const LIMIT_TYPES: Node =
    Node::Choice(&["guaranteed_throughput", "best_effort_throughput", "dynamic"]);

// GenerateRequestBase, then KeyRequestBase, then GenerateKeyRequest's own fields, in declaration order
const GENERATE_KEY_REQUEST: [Field; 54] = [
    ("key_alias", TEXT, Fill::Null, None),
    ("duration", TEXT, Fill::Null, None),
    ("models", ANY_LIST, Fill::EmptyList, None),
    ("spend", NUMBER, Fill::Zero, None),
    ("max_budget", NUMBER, Fill::Null, None),
    ("user_id", TEXT, Fill::Null, None),
    ("team_id", TEXT, Fill::Null, None),
    ("agent_id", TEXT, Fill::Null, None),
    ("max_parallel_requests", INTEGER, Fill::Null, None),
    ("metadata", ANY_MAP, Fill::EmptyMap, None),
    ("tpm_limit", INTEGER, Fill::Null, None),
    ("rpm_limit", INTEGER, Fill::Null, None),
    ("budget_duration", TEXT, Fill::Null, None),
    (
        "budget_limits",
        Node::List(&Node::Ref("BudgetLimitEntry")),
        Fill::Null,
        None,
    ),
    ("allowed_cache_controls", ANY_LIST, Fill::EmptyList, None),
    ("config", ANY_MAP, Fill::EmptyMap, None),
    ("permissions", ANY_MAP, Fill::EmptyMap, None),
    ("model_max_budget", ANY_MAP, Fill::EmptyMap, None),
    ("budget_fallbacks", TEXT_LIST_MAP, Fill::Null, None),
    ("model_rpm_limit", ANY_MAP, Fill::Null, None),
    ("model_tpm_limit", ANY_MAP, Fill::Null, None),
    ("mcp_rpm_limit", INTEGER_MAP, Fill::Null, None),
    ("tag_rpm_limit", INTEGER_MAP, Fill::Null, None),
    ("guardrails", TEXT_LIST, Fill::Null, None),
    ("policies", TEXT_LIST, Fill::Null, None),
    ("prompts", TEXT_LIST, Fill::Null, None),
    ("blocked", FLAG, Fill::Null, None),
    ("aliases", ANY_MAP, Fill::EmptyMap, None),
    (
        "object_permission",
        Node::Ref("LiteLLM_ObjectPermissionBase"),
        Fill::Null,
        None,
    ),
    ("key", TEXT, Fill::Null, None),
    ("tpd_limit", INTEGER, Fill::Null, None),
    (
        "default_estimated_output_tokens",
        POSITIVE,
        Fill::Null,
        None,
    ),
    (
        "default_estimated_output_tokens_per_model",
        Node::Map(&POSITIVE),
        Fill::Null,
        None,
    ),
    ("budget_id", TEXT, Fill::Null, None),
    ("end_user_budget_id", TEXT, Fill::Null, None),
    ("tags", TEXT_LIST, Fill::Null, None),
    ("disable_global_guardrails", FLAG, Fill::Null, None),
    ("enable_prompt_caching", FLAG, Fill::Null, None),
    ("throttle_on_budget_exceeded", FLAG, Fill::Null, None),
    ("enforced_params", TEXT_LIST, Fill::Null, None),
    ("allowed_routes", ANY_LIST, Fill::EmptyList, None),
    ("allowed_passthrough_routes", ANY_LIST, Fill::Null, None),
    (
        "allowed_vector_store_indexes",
        Node::List(&Node::Ref("AllowedVectorStoreIndexItem")),
        Fill::Null,
        None,
    ),
    ("rpm_limit_type", LIMIT_TYPES, Fill::Null, None),
    ("tpm_limit_type", LIMIT_TYPES, Fill::Null, None),
    (
        "router_settings",
        Node::Ref("UpdateRouterConfig"),
        Fill::Null,
        None,
    ),
    ("access_group_ids", TEXT_LIST, Fill::Null, None),
    ("soft_budget", NUMBER, Fill::Null, None),
    ("send_invite_email", FLAG, Fill::Null, None),
    (
        "key_type",
        Node::Ref("LiteLLMKeyType"),
        Fill::Text("default"),
        Some("Type of key that determines default allowed routes."),
    ),
    (
        "auto_rotate",
        FLAG,
        Fill::False,
        Some("Whether this key should be automatically rotated"),
    ),
    (
        "rotation_interval",
        TEXT,
        Fill::Null,
        Some("How often to rotate this key (e.g., '30d', '90d'). Required if auto_rotate=True"),
    ),
    ("organization_id", TEXT, Fill::Null, None),
    ("project_id", TEXT, Fill::Null, None),
];

const ALLOWED_VECTOR_STORE_INDEX: [Field; 2] = [
    ("index_name", TEXT, Fill::Required, None),
    (
        "index_permissions",
        Node::List(&Node::Choice(&["read", "write"])),
        Fill::Required,
        None,
    ),
];

const BUDGET_LIMIT_ENTRY: [Field; 3] = [
    ("budget_duration", TEXT, Fill::Required, None),
    ("max_budget", NUMBER, Fill::Required, None),
    ("reset_at", Node::DateTime, Fill::Null, None),
];

const OBJECT_PERMISSION: [Field; 12] = [
    ("mcp_servers", TEXT_LIST, Fill::Null, None),
    ("mcp_access_groups", TEXT_LIST, Fill::Null, None),
    ("mcp_tool_permissions", TEXT_LIST_MAP, Fill::Null, None),
    ("mcp_toolsets", TEXT_LIST, Fill::Null, None),
    ("blocked_tools", TEXT_LIST, Fill::Null, None),
    ("vector_stores", TEXT_LIST, Fill::Null, None),
    ("agents", TEXT_LIST, Fill::Null, None),
    ("agent_access_groups", TEXT_LIST, Fill::Null, None),
    ("models", TEXT_LIST, Fill::Null, None),
    ("search_tools", TEXT_LIST, Fill::Null, None),
    ("mcp_tool_search_enabled", FLAG, Fill::Null, None),
    ("skills", TEXT_LIST, Fill::Null, None),
];

pub(super) const DEFINITIONS: [Definition; 8] = [
    Definition {
        name: "AllowedVectorStoreIndexItem",
        description: None,
        shape: Shape::Model(&ALLOWED_VECTOR_STORE_INDEX),
    },
    Definition {
        name: "BudgetLimitEntry",
        description: Some(
            "A single budget window with its own limit and independent reset schedule.",
        ),
        shape: Shape::Model(&BUDGET_LIMIT_ENTRY),
    },
    Definition {
        name: "GenerateKeyRequest",
        description: None,
        shape: Shape::Model(&GENERATE_KEY_REQUEST),
    },
    Definition {
        name: "LiteLLMKeyType",
        description: Some("Enum for key types that determine what routes a key can access"),
        shape: Shape::Enum(&["llm_api", "management", "read_only", "default"]),
    },
    Definition {
        name: "LiteLLM_ObjectPermissionBase",
        description: None,
        shape: Shape::Model(&OBJECT_PERMISSION),
    },
    Definition {
        name: "RetryPolicy",
        description: Some(RETRY_POLICY_TEXT),
        shape: Shape::Model(&RETRY_POLICY),
    },
    Definition {
        name: "RoutingGroup",
        description: Some("A group of models that share a routing strategy."),
        shape: Shape::Model(&ROUTING_GROUP),
    },
    Definition {
        name: "UpdateRouterConfig",
        description: Some("Set of params that you can modify via `router.update_settings()`."),
        shape: Shape::Model(&UPDATE_ROUTER_CONFIG),
    },
];
