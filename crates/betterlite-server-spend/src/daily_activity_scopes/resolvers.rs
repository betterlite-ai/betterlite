use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entity {
    User,
    Team,
    Tag,
    Organization,
    Customer,
    Agent,
}

impl Entity {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Team => "team",
            Self::Tag => "tag",
            Self::Organization => "organization",
            Self::Customer => "customer",
            Self::Agent => "agent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationNames {
    pub aggregated: &'static str,
    pub search: &'static str,
    pub key_page: &'static str,
    pub model_top_keys: &'static str,
    pub export: &'static str,
    pub cache_leakage_keys: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntityScopeResolver {
    pub entity: Entity,
    pub table: DailyActivityTable,
    pub entity_id_field: &'static str,
    pub route_prefixes: &'static [&'static str],
    pub tags: &'static [&'static str],
    pub include_entity_breakdown: bool,
    pub operation_names: OperationNames,
}

pub const USER_RESOLVER: EntityScopeResolver = EntityScopeResolver {
    entity: Entity::User,
    table: DailyActivityTable::User,
    entity_id_field: "user_id",
    route_prefixes: &["/user"],
    tags: &["Budget & Spend Tracking", "Internal User management"],
    include_entity_breakdown: false,
    operation_names: OperationNames {
        aggregated: "get_user_daily_activity_aggregated",
        search: "get_user_daily_activity_aggregated_search",
        key_page: "get_user_daily_activity_aggregated_keys",
        model_top_keys: "get_user_daily_activity_model_top_keys",
        export: "get_user_daily_activity_export",
        cache_leakage_keys: Some("get_user_daily_activity_cache_leakage_keys"),
    },
};

pub const TEAM_RESOLVER: EntityScopeResolver = EntityScopeResolver {
    entity: Entity::Team,
    table: DailyActivityTable::Team,
    entity_id_field: "team_id",
    route_prefixes: &["/team"],
    tags: &["team management"],
    include_entity_breakdown: true,
    operation_names: OperationNames {
        aggregated: "get_team_daily_activity_aggregated",
        search: "get_team_daily_activity_aggregated_search",
        key_page: "get_team_daily_activity_aggregated_keys",
        model_top_keys: "get_team_daily_activity_model_top_keys",
        export: "get_team_daily_activity_export",
        cache_leakage_keys: None,
    },
};
