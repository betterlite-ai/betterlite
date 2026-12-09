#[tokio::test]
async fn tag_resolve_admin_keeps_the_requested_key_and_passes_the_tags() {
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.entity_ids = Some(vec![String::from("alpha"), String::from("beta")]);
    query.exclude_entity_ids = vec![String::from("gamma")];
    query.api_key_hash = Some(String::from("sk-1"));
    let resolved = resolve_tag(&context(&caller, &lookup, None), &query)
        .await
        .unwrap();
    let input = resolved.scope.as_ref();
    assert_eq!(
        input.entity_ids,
        Some(vec![String::from("alpha"), String::from("beta")])
    );
    assert_eq!(input.exclude_entity_ids, vec![String::from("gamma")]);
    assert_eq!(input.api_keys, Some(vec![String::from("sk-1")]));
    assert_eq!(input.table, DailyActivityTable::Tag);
    assert_eq!(input.entity_id_field, "tag");
    assert_eq!(resolved.entity_metadata, None);
}

#[tokio::test]
async fn tag_resolve_admin_without_a_key_has_no_filter() {
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let resolved = resolve_tag(&context(&caller, &lookup, None), &EMPTY_QUERY)
        .await
        .unwrap();
    assert_eq!(resolved.scope.as_ref().api_keys, None);
}

#[tokio::test]
async fn tag_resolve_admin_empty_key_has_no_filter() {
    let caller = auth(None, Some("proxy_admin"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.api_key_hash = Some(String::new());
    let resolved = resolve_tag(&context(&caller, &lookup, None), &query)
        .await
        .unwrap();
    assert_eq!(resolved.scope.as_ref().api_keys, None);
}

#[rstest]
#[case::no_role(None)]
#[case::customer(Some("customer"))]
#[case::team(Some("team"))]
#[case::org_admin(Some("org_admin"))]
#[tokio::test]
async fn tag_resolve_roles_outside_the_internal_users_skip_the_database(
    #[case] role: Option<&'static str>,
) {
    let lookup = user_lookup().unwrap();
    let caller = auth(Some("user-1"), role);
    let mut query = EMPTY_QUERY;
    query.api_key_hash = Some(String::from("sk-1"));
    let resolved = resolve_tag(&context(&caller, &lookup, None), &query)
        .await
        .unwrap();
    assert_eq!(
        resolved.scope.as_ref().api_keys,
        Some(vec![String::from("sk-1")])
    );
}

#[tokio::test]
async fn tag_resolve_internal_user_without_a_key_uses_the_owned_keys() {
    let database = Database::provision(TAG_SEED).await;
    let caller = auth(Some("user-1"), Some("internal_user"));
    let lookup = user_lookup().unwrap();
    let resolved = resolve_tag(
        &context(&caller, &lookup, Some(database.store())),
        &EMPTY_QUERY,
    )
    .await
    .unwrap();
    database.close().await;
    assert_eq!(
        resolved.scope.as_ref().api_keys,
        Some(vec![String::from("sk-owned-1"), String::from("sk-owned-2")])
    );
    assert_eq!(resolved.entity_metadata, None);
}

#[tokio::test]
async fn tag_resolve_internal_user_requesting_an_owned_key_keeps_it() {
    let database = Database::provision(TAG_SEED).await;
    let caller = auth(Some("user-1"), Some("internal_user"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.api_key_hash = Some(String::from("sk-owned-2"));
    let resolved = resolve_tag(&context(&caller, &lookup, Some(database.store())), &query)
        .await
        .unwrap();
    database.close().await;
    assert_eq!(
        resolved.scope.as_ref().api_keys,
        Some(vec![String::from("sk-owned-2")])
    );
}

#[tokio::test]
async fn tag_resolve_internal_user_requesting_a_foreign_key_sees_no_keys() {
    let database = Database::provision(TAG_SEED).await;
    let caller = auth(Some("user-1"), Some("internal_user"));
    let lookup = user_lookup().unwrap();
    let mut query = EMPTY_QUERY;
    query.api_key_hash = Some(String::from("sk-other"));
    let resolved = resolve_tag(&context(&caller, &lookup, Some(database.store())), &query)
        .await
        .unwrap();
    database.close().await;
    assert_eq!(resolved.scope.as_ref().api_keys, Some(Vec::<String>::new()));
}

#[tokio::test]
async fn tag_resolve_internal_user_without_owned_keys_sees_no_keys() {
    let database = Database::provision(TAG_SEED).await;
    let caller = auth(Some("user-3"), Some("internal_user"));
    let lookup = user_lookup().unwrap();
    let resolved = resolve_tag(
        &context(&caller, &lookup, Some(database.store())),
        &EMPTY_QUERY,
    )
    .await
    .unwrap();
    database.close().await;
    assert_eq!(resolved.scope.as_ref().api_keys, Some(Vec::<String>::new()));
}

#[tokio::test]
async fn tag_resolve_missing_database_reports_the_tag_error() {
    let caller = auth(Some("user-1"), Some("internal_user"));
    let lookup = user_lookup().unwrap();
    let error = resolve_tag(&context(&caller, &lookup, None), &EMPTY_QUERY)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        EntityScopeError::Tag(TagReadError::Database(DbError::NoDbConnected))
    ));
}
