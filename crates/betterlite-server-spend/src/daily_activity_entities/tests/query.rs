#[test]
fn query_tag_entity_query_splits_tags_and_copies_the_window() {
    let params = TagQueryParams {
        start_date: Some(String::from("2024-01-01")),
        end_date: Some(String::from("2024-01-31")),
        model: Some(String::from("gpt-4o")),
        api_key_hash: Some(String::from("sk-1")),
        tags: Some(String::from("alpha, beta")),
        timezone: Some(480),
    };
    let query = tag_entity_query(&params);
    assert_eq!(
        query.entity_ids,
        Some(vec![String::from("alpha"), String::from(" beta")])
    );
    assert!(query.exclude_entity_ids.is_empty());
    assert_eq!(query.api_key_hash.as_deref(), Some("sk-1"));
    assert_eq!(query.start_date.as_deref(), Some("2024-01-01"));
    assert_eq!(query.end_date.as_deref(), Some("2024-01-31"));
    assert_eq!(query.model.as_deref(), Some("gpt-4o"));
    assert_eq!(query.timezone_offset_minutes, Some(480));
    assert!(!query.include_current_utc_day);
}

#[test]
fn query_tag_entity_query_absent_and_empty_tags_are_none() {
    let absent = tag_entity_query(&TagQueryParams::default());
    assert_eq!(absent.entity_ids, None);
    assert!(absent.exclude_entity_ids.is_empty());
    let empty = tag_entity_query(&TagQueryParams {
        start_date: None,
        end_date: None,
        model: None,
        api_key_hash: None,
        tags: Some(String::new()),
        timezone: None,
    });
    assert_eq!(empty.entity_ids, None);
    assert!(!empty.include_current_utc_day);
}

#[test]
fn query_organization_entity_query_splits_ids_without_trimming() {
    let params = OrganizationQueryParams {
        organization_ids: Some(String::from("org-a, org-b")),
        exclude_organization_ids: Some(String::from("x,,y")),
        start_date: Some(String::from("2024-02-01")),
        end_date: Some(String::from("2024-02-29")),
        model: Some(String::from("gpt-4o-mini")),
        api_key_hash: Some(String::from("sk-2")),
        timezone: Some(-300),
    };
    let query = organization_entity_query(&params);
    assert_eq!(
        query.entity_ids,
        Some(vec![String::from("org-a"), String::from(" org-b")])
    );
    assert_eq!(
        query.exclude_entity_ids,
        vec![String::from("x"), String::new(), String::from("y")]
    );
    assert_eq!(query.api_key_hash.as_deref(), Some("sk-2"));
    assert_eq!(query.start_date.as_deref(), Some("2024-02-01"));
    assert_eq!(query.end_date.as_deref(), Some("2024-02-29"));
    assert_eq!(query.model.as_deref(), Some("gpt-4o-mini"));
    assert_eq!(query.timezone_offset_minutes, Some(-300));
    assert!(!query.include_current_utc_day);
}

#[test]
fn query_organization_entity_query_absent_and_empty_lists() {
    let absent = organization_entity_query(&OrganizationQueryParams::default());
    assert_eq!(absent.entity_ids, None);
    assert!(absent.exclude_entity_ids.is_empty());
    let empty = organization_entity_query(&OrganizationQueryParams {
        organization_ids: Some(String::new()),
        start_date: None,
        end_date: None,
        model: None,
        api_key_hash: None,
        exclude_organization_ids: Some(String::new()),
        timezone: None,
    });
    assert_eq!(empty.entity_ids, None);
    assert!(empty.exclude_entity_ids.is_empty());
    assert!(!empty.include_current_utc_day);
}

#[test]
fn query_customer_entity_query_uses_the_end_user_fields() {
    let params = CustomerQueryParams {
        end_user_ids: Some(String::from("customer-a,customer-b")),
        exclude_end_user_ids: Some(String::from("customer-x")),
        start_date: Some(String::from("2024-03-01")),
        end_date: Some(String::from("2024-03-31")),
        model: Some(String::from("gpt-4o")),
        api_key_hash: Some(String::from("sk-3")),
        timezone: Some(60),
    };
    let query = customer_entity_query(&params);
    assert_eq!(
        query.entity_ids,
        Some(vec![String::from("customer-a"), String::from("customer-b")])
    );
    assert_eq!(query.exclude_entity_ids, vec![String::from("customer-x")]);
    assert_eq!(query.api_key_hash.as_deref(), Some("sk-3"));
    assert_eq!(query.start_date.as_deref(), Some("2024-03-01"));
    assert_eq!(query.end_date.as_deref(), Some("2024-03-31"));
    assert_eq!(query.model.as_deref(), Some("gpt-4o"));
    assert_eq!(query.timezone_offset_minutes, Some(60));
    assert!(!query.include_current_utc_day);
}

#[test]
fn query_customer_entity_query_absent_and_empty_lists() {
    let absent = customer_entity_query(&CustomerQueryParams::default());
    assert_eq!(absent.entity_ids, None);
    assert!(absent.exclude_entity_ids.is_empty());
    let empty = customer_entity_query(&CustomerQueryParams {
        end_user_ids: Some(String::new()),
        start_date: None,
        end_date: None,
        model: None,
        api_key_hash: None,
        exclude_end_user_ids: Some(String::new()),
        timezone: None,
    });
    assert_eq!(empty.entity_ids, None);
    assert!(empty.exclude_entity_ids.is_empty());
    assert!(!empty.include_current_utc_day);
}

#[test]
fn query_agent_entity_query_splits_agent_ids() {
    let params = AgentQueryParams {
        agent_ids: Some(String::from("agent-a,agent-b")),
        exclude_agent_ids: Some(String::from("agent-x,agent-y")),
        start_date: Some(String::from("2024-04-01")),
        end_date: Some(String::from("2024-04-30")),
        model: Some(String::from("gpt-4o")),
        api_key_hash: Some(String::from("sk-4")),
        timezone: Some(-480),
    };
    let query = agent_entity_query(&params);
    assert_eq!(
        query.entity_ids,
        Some(vec![String::from("agent-a"), String::from("agent-b")])
    );
    assert_eq!(
        query.exclude_entity_ids,
        vec![String::from("agent-x"), String::from("agent-y")]
    );
    assert_eq!(query.api_key_hash.as_deref(), Some("sk-4"));
    assert_eq!(query.start_date.as_deref(), Some("2024-04-01"));
    assert_eq!(query.end_date.as_deref(), Some("2024-04-30"));
    assert_eq!(query.model.as_deref(), Some("gpt-4o"));
    assert_eq!(query.timezone_offset_minutes, Some(-480));
    assert!(!query.include_current_utc_day);
}

#[test]
fn query_agent_entity_query_absent_and_empty_lists() {
    let absent = agent_entity_query(&AgentQueryParams::default());
    assert_eq!(absent.entity_ids, None);
    assert!(absent.exclude_entity_ids.is_empty());
    let empty = agent_entity_query(&AgentQueryParams {
        agent_ids: Some(String::new()),
        start_date: None,
        end_date: None,
        model: None,
        api_key_hash: None,
        exclude_agent_ids: Some(String::new()),
        timezone: None,
    });
    assert_eq!(empty.entity_ids, None);
    assert!(empty.exclude_entity_ids.is_empty());
    assert!(!empty.include_current_utc_day);
}

#[test]
fn query_params_read_the_api_key_wire_name() {
    let tag: TagQueryParams = serde_json::from_str(r#"{"api_key":"sk-1"}"#).unwrap();
    assert_eq!(tag.api_key_hash.as_deref(), Some("sk-1"));
    let organization: OrganizationQueryParams =
        serde_json::from_str(r#"{"api_key":"sk-2"}"#).unwrap();
    assert_eq!(organization.api_key_hash.as_deref(), Some("sk-2"));
    let customer: CustomerQueryParams = serde_json::from_str(r#"{"api_key":"sk-3"}"#).unwrap();
    assert_eq!(customer.api_key_hash.as_deref(), Some("sk-3"));
    let agent: AgentQueryParams = serde_json::from_str(r#"{"api_key":"sk-4"}"#).unwrap();
    assert_eq!(agent.api_key_hash.as_deref(), Some("sk-4"));
}

#[test]
fn query_params_default_every_absent_field() {
    let tag: TagQueryParams = serde_json::from_str("{}").unwrap();
    assert_eq!(tag, TagQueryParams::default());
    let organization: OrganizationQueryParams = serde_json::from_str("{}").unwrap();
    assert_eq!(organization, OrganizationQueryParams::default());
    let customer: CustomerQueryParams = serde_json::from_str("{}").unwrap();
    assert_eq!(customer, CustomerQueryParams::default());
    let agent: AgentQueryParams = serde_json::from_str("{}").unwrap();
    assert_eq!(agent, AgentQueryParams::default());
}

#[test]
fn query_entity_query_params_reads_every_entity_tag() {
    let user: EntityQueryParams = serde_json::from_str(r#"{"user":{"user_id":"user-1"}}"#).unwrap();
    assert!(matches!(user, EntityQueryParams::User(_)));
    let team: EntityQueryParams =
        serde_json::from_str(r#"{"team":{"team_ids":"team-a"}}"#).unwrap();
    assert!(matches!(team, EntityQueryParams::Team(_)));
    let tag: EntityQueryParams = serde_json::from_str(r#"{"tag":{"tags":"alpha"}}"#).unwrap();
    assert!(matches!(tag, EntityQueryParams::Tag(_)));
    let organization: EntityQueryParams =
        serde_json::from_str(r#"{"organization":{"organization_ids":"org-a"}}"#).unwrap();
    assert!(matches!(organization, EntityQueryParams::Organization(_)));
    let customer: EntityQueryParams =
        serde_json::from_str(r#"{"customer":{"end_user_ids":"customer-a"}}"#).unwrap();
    assert!(matches!(customer, EntityQueryParams::Customer(_)));
    let agent: EntityQueryParams =
        serde_json::from_str(r#"{"agent":{"agent_ids":"agent-a"}}"#).unwrap();
    assert!(matches!(agent, EntityQueryParams::Agent(_)));
}
