#[tokio::test]
async fn customer_resolve_internal_user_is_denied_before_the_database() {
    let caller = auth(Some("user-1"), Some("internal_user"));
    let lookup = user_lookup().unwrap();
    let error = resolve_customer(&context(&caller, &lookup, None), &EMPTY_QUERY)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Admin-only endpoint. Your user role=internal_user"
    );
    let EntityScopeError::Denied(denied) = error else {
        panic!("a non-admin customer request is denied");
    };
    assert_eq!(denied.status, ScopeDenial::Forbidden);
    assert_eq!(denied.status.status_code(), 403);
    assert_eq!(
        denied.reason,
        "Admin-only endpoint. Your user role=internal_user"
    );
}

#[tokio::test]
async fn customer_resolve_customer_role_is_denied_with_its_role_name() {
    let caller = auth(Some("user-1"), Some("customer"));
    let lookup = user_lookup().unwrap();
    let error = resolve_customer(&context(&caller, &lookup, None), &EMPTY_QUERY)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Admin-only endpoint. Your user role=customer"
    );
}

#[tokio::test]
async fn customer_resolve_no_role_is_denied_with_none() {
    let caller = auth(Some("user-1"), None);
    let lookup = user_lookup().unwrap();
    let error = resolve_customer(&context(&caller, &lookup, None), &EMPTY_QUERY)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Admin-only endpoint. Your user role=None"
    );
}

#[tokio::test]
async fn customer_resolve_admin_viewer_reads_the_requested_alias() {
    let database = Database::provision(CUSTOMER_SEED).await;
    let caller = auth(None, Some("proxy_admin_viewer"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("customer-a")]);
    let resolved = resolve_customer(&context(&caller, &lookup, Some(database.store())), &query)
        .await
        .unwrap();
    database.close().await;
    let input = resolved.scope.as_ref();
    assert_eq!(input.entity_ids, Some(vec![String::from("customer-a")]));
    assert_eq!(input.table, DailyActivityTable::Customer);
    assert_eq!(input.entity_id_field, "end_user_id");
    let metadata = resolved.entity_metadata.unwrap();
    assert_eq!(metadata.len(), 1);
    assert_eq!(
        metadata["customer-a"]["alias"],
        Json::Text(String::from("Alias A"))
    );
}

#[tokio::test]
async fn customer_resolve_admin_reads_every_customer() {
    let database = Database::provision(CUSTOMER_SEED).await;
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let resolved = resolve_customer(
        &context(&caller, &lookup, Some(database.store())),
        &EMPTY_QUERY,
    )
    .await
    .unwrap();
    database.close().await;
    assert_eq!(resolved.scope.as_ref().entity_ids, None);
    let metadata = resolved.entity_metadata.unwrap();
    assert_eq!(metadata.len(), 2);
    assert_eq!(metadata["customer-b"]["alias"], Json::Null);
}

#[tokio::test]
async fn customer_resolve_admin_keeps_the_requested_key_and_exclusions() {
    let database = Database::provision(CUSTOMER_SEED).await;
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("customer-a")]);
    query.exclude_entity_ids = vec![String::from("customer-b")];
    query.api_key_hash = Some(String::from("sk-1"));
    let resolved = resolve_customer(&context(&caller, &lookup, Some(database.store())), &query)
        .await
        .unwrap();
    database.close().await;
    let input = resolved.scope.as_ref();
    assert_eq!(input.api_keys, Some(vec![String::from("sk-1")]));
    assert_eq!(input.exclude_entity_ids, vec![String::from("customer-b")]);
}

#[tokio::test]
async fn customer_resolve_empty_api_key_has_no_filter() {
    let database = Database::provision(CUSTOMER_SEED).await;
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("customer-a")]);
    query.api_key_hash = Some(String::new());
    let resolved = resolve_customer(&context(&caller, &lookup, Some(database.store())), &query)
        .await
        .unwrap();
    database.close().await;
    assert_eq!(resolved.scope.as_ref().api_keys, None);
}

#[tokio::test]
async fn customer_resolve_missing_database_reports_the_customer_error() {
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let error = resolve_customer(&context(&caller, &lookup, None), &EMPTY_QUERY)
        .await
        .unwrap_err();
    assert!(matches!(error, EntityScopeError::Customer(_)));
}
