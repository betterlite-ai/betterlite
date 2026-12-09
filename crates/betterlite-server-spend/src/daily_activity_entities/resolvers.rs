use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;

use crate::daily_activity_scopes::resolvers::{Entity, EntityScopeResolver, OperationNames};

pub const TAG_RESOLVER: EntityScopeResolver = EntityScopeResolver {
    entity: Entity::Tag,
    table: DailyActivityTable::Tag,
    entity_id_field: "tag",
    route_prefixes: &["/tag"],
    tags: &["tag management"],
    include_entity_breakdown: true,
    operation_names: OperationNames {
        aggregated: "get_tag_daily_activity_aggregated",
        search: "get_tag_daily_activity_aggregated_search",
        key_page: "get_tag_daily_activity_aggregated_keys",
        model_top_keys: "get_tag_daily_activity_model_top_keys",
        export: "get_tag_daily_activity_export",
        cache_leakage_keys: None,
    },
};

pub const ORGANIZATION_RESOLVER: EntityScopeResolver = EntityScopeResolver {
    entity: Entity::Organization,
    table: DailyActivityTable::Organization,
    entity_id_field: "organization_id",
    route_prefixes: &["/organization"],
    tags: &["organization management"],
    include_entity_breakdown: true,
    operation_names: OperationNames {
        aggregated: "get_organization_daily_activity_aggregated",
        search: "get_organization_daily_activity_aggregated_search",
        key_page: "get_organization_daily_activity_aggregated_keys",
        model_top_keys: "get_organization_daily_activity_model_top_keys",
        export: "get_organization_daily_activity_export",
        cache_leakage_keys: None,
    },
};

pub const CUSTOMER_RESOLVER: EntityScopeResolver = EntityScopeResolver {
    entity: Entity::Customer,
    table: DailyActivityTable::Customer,
    entity_id_field: "end_user_id",
    route_prefixes: &["/customer", "/end_user"],
    tags: &["Customer Management"],
    include_entity_breakdown: true,
    operation_names: OperationNames {
        aggregated: "get_customer_daily_activity_aggregated",
        search: "get_customer_daily_activity_aggregated_search",
        key_page: "get_customer_daily_activity_aggregated_keys",
        model_top_keys: "get_customer_daily_activity_model_top_keys",
        export: "get_customer_daily_activity_export",
        cache_leakage_keys: None,
    },
};

pub const AGENT_RESOLVER: EntityScopeResolver = EntityScopeResolver {
    entity: Entity::Agent,
    table: DailyActivityTable::Agent,
    entity_id_field: "agent_id",
    route_prefixes: &["/agent"],
    tags: &["Agent Management"],
    include_entity_breakdown: true,
    operation_names: OperationNames {
        aggregated: "get_agent_daily_activity_aggregated",
        search: "get_agent_daily_activity_aggregated_search",
        key_page: "get_agent_daily_activity_aggregated_keys",
        model_top_keys: "get_agent_daily_activity_model_top_keys",
        export: "get_agent_daily_activity_export",
        cache_leakage_keys: None,
    },
};
