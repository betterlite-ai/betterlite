#[test]
fn resolver_const_tag_matches_litellm() {
    let resolver = &TAG_RESOLVER;
    assert_eq!(resolver.entity, Entity::Tag);
    assert_eq!(resolver.entity.name(), "tag");
    assert_eq!(resolver.table, DailyActivityTable::Tag);
    assert_eq!(resolver.entity_id_field, "tag");
    assert_eq!(resolver.route_prefixes, ["/tag"].as_slice());
    assert_eq!(resolver.tags, ["tag management"].as_slice());
    assert!(resolver.include_entity_breakdown);
    let names = resolver.operation_names;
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
    let resolver = &ORGANIZATION_RESOLVER;
    assert_eq!(resolver.entity, Entity::Organization);
    assert_eq!(resolver.entity.name(), "organization");
    assert_eq!(resolver.table, DailyActivityTable::Organization);
    assert_eq!(resolver.entity_id_field, "organization_id");
    assert_eq!(resolver.route_prefixes, ["/organization"].as_slice());
    assert_eq!(resolver.tags, ["organization management"].as_slice());
    assert!(resolver.include_entity_breakdown);
    let names = resolver.operation_names;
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
    let resolver = &CUSTOMER_RESOLVER;
    assert_eq!(resolver.entity, Entity::Customer);
    assert_eq!(resolver.entity.name(), "customer");
    assert_eq!(resolver.table, DailyActivityTable::Customer);
    assert_eq!(resolver.entity_id_field, "end_user_id");
    assert_eq!(
        resolver.route_prefixes,
        ["/customer", "/end_user"].as_slice()
    );
    assert_eq!(resolver.tags, ["Customer Management"].as_slice());
    assert!(resolver.include_entity_breakdown);
    let names = resolver.operation_names;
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
    let resolver = &AGENT_RESOLVER;
    assert_eq!(resolver.entity, Entity::Agent);
    assert_eq!(resolver.entity.name(), "agent");
    assert_eq!(resolver.table, DailyActivityTable::Agent);
    assert_eq!(resolver.entity_id_field, "agent_id");
    assert_eq!(resolver.route_prefixes, ["/agent"].as_slice());
    assert_eq!(resolver.tags, ["Agent Management"].as_slice());
    assert!(resolver.include_entity_breakdown);
    let names = resolver.operation_names;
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
