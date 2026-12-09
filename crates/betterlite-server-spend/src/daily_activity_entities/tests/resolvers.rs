#[test]
fn resolver_const_tag_matches_litellm() {
    assert_eq!(TAG_RESOLVER.entity, Entity::Tag);
    assert_eq!(TAG_RESOLVER.entity.name(), "tag");
    assert_eq!(TAG_RESOLVER.table, DailyActivityTable::Tag);
    assert_eq!(TAG_RESOLVER.entity_id_field, "tag");
    assert_eq!(TAG_RESOLVER.route_prefixes, ["/tag"].as_slice());
    assert_eq!(TAG_RESOLVER.tags, ["tag management"].as_slice());
    let include_entity_breakdown = TAG_RESOLVER.include_entity_breakdown;
    assert!(include_entity_breakdown);
    let names = TAG_RESOLVER.operation_names;
    assert_eq!(names.aggregated, "get_tag_daily_activity_aggregated");
    assert_eq!(names.search, "get_tag_daily_activity_aggregated_search");
    assert_eq!(names.key_page, "get_tag_daily_activity_aggregated_keys");
    assert_eq!(
        names.model_top_keys,
        "get_tag_daily_activity_model_top_keys"
    );
    assert_eq!(names.export, "get_tag_daily_activity_export");
    assert_eq!(names.cache_leakage_keys, None);
}

#[test]
fn resolver_const_organization_matches_litellm() {
    assert_eq!(ORGANIZATION_RESOLVER.entity, Entity::Organization);
    assert_eq!(ORGANIZATION_RESOLVER.entity.name(), "organization");
    assert_eq!(
        ORGANIZATION_RESOLVER.table,
        DailyActivityTable::Organization
    );
    assert_eq!(ORGANIZATION_RESOLVER.entity_id_field, "organization_id");
    assert_eq!(
        ORGANIZATION_RESOLVER.route_prefixes,
        ["/organization"].as_slice()
    );
    assert_eq!(
        ORGANIZATION_RESOLVER.tags,
        ["organization management"].as_slice()
    );
    let include_entity_breakdown = ORGANIZATION_RESOLVER.include_entity_breakdown;
    assert!(include_entity_breakdown);
    let names = ORGANIZATION_RESOLVER.operation_names;
    assert_eq!(
        names.aggregated,
        "get_organization_daily_activity_aggregated"
    );
    assert_eq!(
        names.search,
        "get_organization_daily_activity_aggregated_search"
    );
    assert_eq!(
        names.key_page,
        "get_organization_daily_activity_aggregated_keys"
    );
    assert_eq!(
        names.model_top_keys,
        "get_organization_daily_activity_model_top_keys"
    );
    assert_eq!(names.export, "get_organization_daily_activity_export");
    assert_eq!(names.cache_leakage_keys, None);
}

#[test]
fn resolver_const_customer_matches_litellm() {
    assert_eq!(CUSTOMER_RESOLVER.entity, Entity::Customer);
    assert_eq!(CUSTOMER_RESOLVER.entity.name(), "customer");
    assert_eq!(CUSTOMER_RESOLVER.table, DailyActivityTable::Customer);
    assert_eq!(CUSTOMER_RESOLVER.entity_id_field, "end_user_id");
    assert_eq!(
        CUSTOMER_RESOLVER.route_prefixes,
        ["/customer", "/end_user"].as_slice()
    );
    assert_eq!(CUSTOMER_RESOLVER.tags, ["Customer Management"].as_slice());
    let include_entity_breakdown = CUSTOMER_RESOLVER.include_entity_breakdown;
    assert!(include_entity_breakdown);
    let names = CUSTOMER_RESOLVER.operation_names;
    assert_eq!(names.aggregated, "get_customer_daily_activity_aggregated");
    assert_eq!(
        names.search,
        "get_customer_daily_activity_aggregated_search"
    );
    assert_eq!(
        names.key_page,
        "get_customer_daily_activity_aggregated_keys"
    );
    assert_eq!(
        names.model_top_keys,
        "get_customer_daily_activity_model_top_keys"
    );
    assert_eq!(names.export, "get_customer_daily_activity_export");
    assert_eq!(names.cache_leakage_keys, None);
}

#[test]
fn resolver_const_agent_matches_litellm() {
    assert_eq!(AGENT_RESOLVER.entity, Entity::Agent);
    assert_eq!(AGENT_RESOLVER.entity.name(), "agent");
    assert_eq!(AGENT_RESOLVER.table, DailyActivityTable::Agent);
    assert_eq!(AGENT_RESOLVER.entity_id_field, "agent_id");
    assert_eq!(AGENT_RESOLVER.route_prefixes, ["/agent"].as_slice());
    assert_eq!(AGENT_RESOLVER.tags, ["Agent Management"].as_slice());
    let include_entity_breakdown = AGENT_RESOLVER.include_entity_breakdown;
    assert!(include_entity_breakdown);
    let names = AGENT_RESOLVER.operation_names;
    assert_eq!(names.aggregated, "get_agent_daily_activity_aggregated");
    assert_eq!(names.search, "get_agent_daily_activity_aggregated_search");
    assert_eq!(names.key_page, "get_agent_daily_activity_aggregated_keys");
    assert_eq!(
        names.model_top_keys,
        "get_agent_daily_activity_model_top_keys"
    );
    assert_eq!(names.export, "get_agent_daily_activity_export");
    assert_eq!(names.cache_leakage_keys, None);
}

#[test]
fn resolver_const_entity_resolver_returns_b3094_constants() {
    assert_eq!(entity_resolver(Entity::User), &USER_RESOLVER);
    assert_eq!(entity_resolver(Entity::Team), &TEAM_RESOLVER);
}
