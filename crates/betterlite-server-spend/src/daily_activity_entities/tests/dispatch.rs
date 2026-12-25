#[tokio::test]
async fn dispatch_user_arm_scopes_to_the_caller() {
    let caller = auth(Some("user-1"), Some("internal_user"));
    let lookup = user_lookup().unwrap();
    let resolved =
        resolve_entity_scope(Entity::User, &context(&caller, &lookup, None), &EMPTY_QUERY)
            .await
            .unwrap();
    assert_eq!(
        resolved.scope.as_ref().entity_ids,
        Some(vec![String::from("user-1")])
    );
    assert_eq!(resolved.entity_metadata, None);
}

#[tokio::test]
async fn dispatch_user_denial_lifts_into_denied() {
    let caller = auth(Some("user-1"), Some("internal_user"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("user-2")]);
    let error = resolve_entity_scope(Entity::User, &context(&caller, &lookup, None), &query)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Non-admin users can only view their own spend data."
    );
    let EntityScopeError::Denied(denied) = error else {
        panic!("a user denial is a Denied");
    };
    assert_eq!(denied.status, ScopeDenial::Forbidden);
    assert_eq!(
        denied.reason,
        "Non-admin users can only view their own spend data."
    );
}

#[tokio::test]
async fn dispatch_team_arm_reads_the_database() {
    let database = Database::provision(TEAM_SEED).await;
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let resolved = resolve_entity_scope(
        Entity::Team,
        &context(&caller, &lookup, Some(database.store())),
        &EMPTY_QUERY,
    )
    .await
    .unwrap();
    database.close().await;
    assert_eq!(resolved.scope.as_ref().entity_ids, None);
    let metadata = resolved.entity_metadata.unwrap();
    assert_eq!(metadata.len(), 2);
    assert_eq!(
        metadata["team-a"]["team_alias"],
        Json::Text(String::from("Alpha"))
    );
    assert_eq!(metadata["team-b"]["team_alias"], Json::Null);
}

#[tokio::test]
async fn dispatch_tag_arm_keeps_the_requested_key_and_tags() {
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("alpha"), String::from("beta")]);
    query.api_key_hash = Some(String::from("sk-1"));
    let resolved = resolve_entity_scope(Entity::Tag, &context(&caller, &lookup, None), &query)
        .await
        .unwrap();
    let input = resolved.scope.as_ref();
    assert_eq!(
        input.entity_ids,
        Some(vec![String::from("alpha"), String::from("beta")])
    );
    assert_eq!(input.api_keys, Some(vec![String::from("sk-1")]));
    assert!(input.exclude_entity_ids.is_empty());
    assert_eq!(resolved.entity_metadata, None);
}

#[tokio::test]
async fn dispatch_organization_arm_builds_the_alias_metadata() {
    let database = Database::provision(ORGANIZATION_SEED).await;
    let caller = auth(Some("admin-1"), Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("org-a")]);
    let resolved = resolve_entity_scope(
        Entity::Organization,
        &context(&caller, &lookup, Some(database.store())),
        &query,
    )
    .await
    .unwrap();
    database.close().await;
    assert_eq!(
        resolved.scope.as_ref().entity_ids,
        Some(vec![String::from("org-a")])
    );
    let metadata = resolved.entity_metadata.unwrap();
    assert_eq!(metadata.len(), 1);
    assert_eq!(
        metadata["org-a"]["organization_alias"],
        Json::Text(String::from("Alpha"))
    );
}

#[tokio::test]
async fn dispatch_customer_arm_builds_the_alias_metadata() {
    let database = Database::provision(CUSTOMER_SEED).await;
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("customer-a")]);
    let resolved = resolve_entity_scope(
        Entity::Customer,
        &context(&caller, &lookup, Some(database.store())),
        &query,
    )
    .await
    .unwrap();
    database.close().await;
    assert_eq!(
        resolved.scope.as_ref().entity_ids,
        Some(vec![String::from("customer-a")])
    );
    let metadata = resolved.entity_metadata.unwrap();
    assert_eq!(metadata.len(), 1);
    assert_eq!(
        metadata["customer-a"]["alias"],
        Json::Text(String::from("Alias A"))
    );
}

#[tokio::test]
async fn dispatch_agent_arm_answers_not_built() {
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let result = resolve_entity_scope(
        Entity::Agent,
        &context(&caller, &lookup, None),
        &EMPTY_QUERY,
    )
    .await;
    assert!(matches!(
        result,
        Err(EntityScopeError::NotBuilt { entity: "agent" })
    ));
}

#[rstest]
#[case(Entity::User)]
#[case(Entity::Team)]
#[case(Entity::Tag)]
#[case(Entity::Organization)]
#[case(Entity::Customer)]
#[case(Entity::Agent)]
fn dispatch_entity_resolver_returns_the_matching_entity(#[case] entity: Entity) {
    assert_eq!(entity_resolver(entity).entity, entity);
}

#[test]
fn dispatch_parse_entity_query_dispatches_every_entity() {
    let user: UserQueryParams =
        serde_json::from_str(r#"{"user_id":"user-1","timezone":60}"#).unwrap();
    assert_eq!(
        parse_entity_query(EntityQueryParams::User(user.clone())),
        user_entity_query(user)
    );
    let team: TeamQueryParams =
        serde_json::from_str(r#"{"team_ids":"team-a,team-b","exclude_team_ids":"team-x"}"#)
            .unwrap();
    assert_eq!(
        parse_entity_query(EntityQueryParams::Team(team.clone())),
        team_entity_query(team)
    );
    let tag: TagQueryParams =
        serde_json::from_str(r#"{"tags":"alpha,beta","api_key":"sk-1"}"#).unwrap();
    assert_eq!(
        parse_entity_query(EntityQueryParams::Tag(tag.clone())),
        tag_entity_query(&tag)
    );
    let organization: OrganizationQueryParams =
        serde_json::from_str(r#"{"organization_ids":"org-a","exclude_organization_ids":"org-b"}"#)
            .unwrap();
    assert_eq!(
        parse_entity_query(EntityQueryParams::Organization(organization.clone())),
        organization_entity_query(&organization)
    );
    let customer: CustomerQueryParams = serde_json::from_str(
        r#"{"end_user_ids":"customer-a","exclude_end_user_ids":"customer-b"}"#,
    )
    .unwrap();
    assert_eq!(
        parse_entity_query(EntityQueryParams::Customer(customer.clone())),
        customer_entity_query(&customer)
    );
    let agent: AgentQueryParams =
        serde_json::from_str(r#"{"agent_ids":"agent-a","exclude_agent_ids":"agent-b"}"#).unwrap();
    assert_eq!(
        parse_entity_query(EntityQueryParams::Agent(agent.clone())),
        agent_entity_query(&agent)
    );
}
