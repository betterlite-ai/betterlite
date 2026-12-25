#[tokio::test]
async fn agent_resolve_returns_not_built() {
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let error = resolve_entity_scope(
        Entity::Agent,
        &context(&caller, &lookup, None),
        &EMPTY_QUERY,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "agent analytics is not built yet");
    let EntityScopeError::NotBuilt { entity } = error else {
        panic!("the agent scope is not built");
    };
    assert_eq!(entity, "agent");
}

#[tokio::test]
async fn agent_resolve_requested_ids_are_still_not_built() {
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("agent-a")]);
    let error = resolve_entity_scope(Entity::Agent, &context(&caller, &lookup, None), &query)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        EntityScopeError::NotBuilt { entity: "agent" }
    ));
}
