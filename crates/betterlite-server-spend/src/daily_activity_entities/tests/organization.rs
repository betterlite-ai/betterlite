#[tokio::test]
async fn organization_resolve_admin_reads_every_organization() {
    let database = Database::provision(ORGANIZATION_SEED).await;
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let resolved = resolve_organization(
        &context(&caller, &lookup, Some(database.store())),
        &EMPTY_QUERY,
    )
    .await
    .unwrap();
    database.close().await;
    let input = resolved.scope.as_ref();
    assert_eq!(input.entity_ids, None);
    assert_eq!(input.api_keys, None);
    let metadata = resolved.entity_metadata.unwrap();
    assert_eq!(metadata.len(), 2);
    assert_eq!(
        metadata["org-a"]["organization_alias"],
        Json::Text(String::from("Alpha"))
    );
    assert_eq!(
        metadata["org-b"]["organization_alias"],
        Json::Text(String::from("Beta"))
    );
}

#[tokio::test]
async fn organization_resolve_admin_keeps_the_requested_ids() {
    let database = Database::provision(ORGANIZATION_SEED).await;
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("org-a")]);
    let resolved = resolve_organization(&context(&caller, &lookup, Some(database.store())), &query)
        .await
        .unwrap();
    database.close().await;
    assert_eq!(
        resolved.scope.as_ref().entity_ids,
        Some(vec![String::from("org-a")])
    );
    let metadata = resolved.entity_metadata.unwrap();
    assert_eq!(metadata.len(), 1);
}

#[tokio::test]
async fn organization_resolve_admin_empty_request_stays_an_empty_list() {
    let database = Database::provision(ORGANIZATION_SEED).await;
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(Vec::new());
    let resolved = resolve_organization(&context(&caller, &lookup, Some(database.store())), &query)
        .await
        .unwrap();
    database.close().await;
    assert_eq!(
        resolved.scope.as_ref().entity_ids,
        Some(Vec::<String>::new())
    );
    assert_eq!(resolved.entity_metadata, Some(EntityMetadata::new()));
}

#[tokio::test]
async fn organization_resolve_non_admin_reads_the_administered_memberships() {
    let database = Database::provision(ORGANIZATION_SEED).await;
    let caller = auth(Some("user-1"), Some("internal_user"));
    let lookup = user_lookup().unwrap();
    let resolved = resolve_organization(
        &context(&caller, &lookup, Some(database.store())),
        &EMPTY_QUERY,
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
async fn organization_resolve_non_admin_without_memberships_gets_an_empty_list() {
    let database = Database::provision(ORGANIZATION_SEED).await;
    let caller = auth(Some("user-3"), Some("internal_user"));
    let lookup = user_lookup().unwrap();
    let resolved = resolve_organization(
        &context(&caller, &lookup, Some(database.store())),
        &EMPTY_QUERY,
    )
    .await
    .unwrap();
    database.close().await;
    assert_eq!(
        resolved.scope.as_ref().entity_ids,
        Some(Vec::<String>::new())
    );
    assert_eq!(resolved.entity_metadata, Some(EntityMetadata::new()));
}

#[tokio::test]
async fn organization_resolve_non_admin_requesting_an_administered_organization() {
    let database = Database::provision(ORGANIZATION_SEED).await;
    let caller = auth(Some("user-1"), Some("internal_user"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("org-a")]);
    let resolved = resolve_organization(&context(&caller, &lookup, Some(database.store())), &query)
        .await
        .unwrap();
    database.close().await;
    assert_eq!(
        resolved.scope.as_ref().entity_ids,
        Some(vec![String::from("org-a")])
    );
}

#[tokio::test]
async fn organization_resolve_non_admin_requesting_a_foreign_organization_is_forbidden() {
    let database = Database::provision(ORGANIZATION_SEED).await;
    let caller = auth(Some("user-1"), Some("internal_user"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("org-b")]);
    let error = resolve_organization(&context(&caller, &lookup, Some(database.store())), &query)
        .await
        .unwrap_err();
    database.close().await;
    assert_eq!(
        error.to_string(),
        "User is not org_admin for Organization= org-b."
    );
    let EntityScopeError::Organization(OrganizationActivityError::Forbidden { organization_id }) =
        error
    else {
        panic!("a foreign organization request is forbidden");
    };
    assert_eq!(organization_id, "org-b");
}

#[tokio::test]
async fn organization_resolve_admin_keeps_the_requested_key_and_exclusions() {
    let database = Database::provision(ORGANIZATION_SEED).await;
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("org-a")]);
    query.exclude_entity_ids = vec![String::from("org-b")];
    query.api_key_hash = Some(String::from("sk-1"));
    let resolved = resolve_organization(&context(&caller, &lookup, Some(database.store())), &query)
        .await
        .unwrap();
    database.close().await;
    let input = resolved.scope.as_ref();
    assert_eq!(input.api_keys, Some(vec![String::from("sk-1")]));
    assert_eq!(input.exclude_entity_ids, vec![String::from("org-b")]);
}

#[tokio::test]
async fn organization_resolve_empty_api_key_has_no_filter() {
    let database = Database::provision(ORGANIZATION_SEED).await;
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("org-a")]);
    query.api_key_hash = Some(String::new());
    let resolved = resolve_organization(&context(&caller, &lookup, Some(database.store())), &query)
        .await
        .unwrap();
    database.close().await;
    assert_eq!(resolved.scope.as_ref().api_keys, None);
}

#[tokio::test]
async fn organization_resolve_missing_database_reports_the_organization_error() {
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let error = resolve_organization(&context(&caller, &lookup, None), &EMPTY_QUERY)
        .await
        .unwrap_err();
    assert!(matches!(error, EntityScopeError::Organization(_)));
}
