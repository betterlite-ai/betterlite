#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[tokio::test]
async fn sync_without_an_id_returns_none_and_logs(#[case] id: Option<&str>) {
    let (captured, _guard) = capture();
    let mut handler = RwLock::new(handler());
    let synced = sync_guardrail_from_db(&handler, guardrail(id, "no-id", BEDROCK_PRE)).await;
    assert!(synced.unwrap().is_none());
    assert!(held_ids(handler.get_mut()).is_empty());
    let text = logged(&captured);
    assert!(text.contains("ERROR"), "{text}");
    assert!(
        text.contains("Cannot sync guardrail without guardrail_id"),
        "{text}"
    );
}

#[tokio::test]
async fn sync_initializes_a_new_row_with_the_db_source() {
    let (captured, _guard) = capture();
    let mut handler = RwLock::new(handler());
    let synced = sync_guardrail_from_db(&handler, guardrail(Some("row-1"), "pii", BEDROCK_PRE))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(synced.guardrail_id.as_deref(), Some("row-1"));
    assert_eq!(
        handler.get_mut().get_source("row-1"),
        Some(GuardrailDefinitionLocation::Db)
    );
    assert_eq!(handler.get_mut().all_callbacks().count(), 1);
    let text = logged(&captured);
    assert!(
        text.contains("Guardrail 'pii' (ID: row-1) params changed, re-initializing..."),
        "{text}"
    );
}

#[tokio::test]
async fn sync_changed_params_reinitializes_the_guardrail() {
    let mut handler = RwLock::new(handler());
    initialize_guardrail(
        &handler,
        guardrail(Some("row-1"), "pii", BEDROCK_PRE),
        GuardrailDefinitionLocation::Db,
    )
    .await
    .unwrap();
    let synced = sync_guardrail_from_db(&handler, guardrail(Some("row-1"), "pii", BEDROCK_POST))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        synced.litellm_params.mode,
        LitellmParamsMode::One("post_call".to_owned())
    );
    let held = handler.get_mut().get_guardrail_by_id("row-1").unwrap();
    assert_eq!(held.litellm_params.mode, synced.litellm_params.mode);
    assert_eq!(
        handler.get_mut().get_source("row-1"),
        Some(GuardrailDefinitionLocation::Db)
    );
    assert_eq!(handler.get_mut().all_callbacks().count(), 1);
}

#[tokio::test]
async fn sync_changed_params_that_fail_keep_the_previous_guardrail() {
    let mut handler = RwLock::new(handler());
    initialize_guardrail(
        &handler,
        guardrail(Some("row-1"), "pii", BEDROCK_PRE),
        GuardrailDefinitionLocation::Db,
    )
    .await
    .unwrap();
    let failed =
        sync_guardrail_from_db(&handler, guardrail(Some("row-1"), "pii", UNSUPPORTED)).await;
    assert!(matches!(failed, Err(RegistryError::InitFailed { .. })));
    let held = handler.get_mut().get_guardrail_by_id("row-1").unwrap();
    assert_eq!(held.litellm_params.guardrail, "bedrock");
}

#[tokio::test]
async fn sync_unchanged_params_keep_the_callbacks_and_set_the_source_to_db() {
    let mut handler = RwLock::new(handler());
    let mut original = guardrail(Some("row-1"), "pii", BEDROCK_PRE);
    original.guardrail_info = Some(OpaqueParams(BTreeMap::from([(
        "owner".to_owned(),
        GuardrailValue::Text("config".to_owned()),
    )])));
    initialize_guardrail(&handler, original, GuardrailDefinitionLocation::Config)
        .await
        .unwrap();
    let mut from_db = guardrail(Some("row-1"), "pii", BEDROCK_PRE);
    from_db.guardrail_info = Some(OpaqueParams(BTreeMap::from([(
        "owner".to_owned(),
        GuardrailValue::Text("db".to_owned()),
    )])));
    let synced = sync_guardrail_from_db(&handler, from_db)
        .await
        .unwrap()
        .unwrap();
    // a rebuild would carry the new info, so the old info proves nothing was rebuilt
    let owner = synced.guardrail_info.unwrap().0["owner"].clone();
    assert_eq!(owner, GuardrailValue::Text("config".to_owned()));
    assert_eq!(
        handler.get_mut().get_source("row-1"),
        Some(GuardrailDefinitionLocation::Db)
    );
    assert_eq!(handler.get_mut().all_callbacks().count(), 1);
    let removed = handler.get_mut().reconcile_db_guardrails(&BTreeSet::new());
    assert_eq!(removed, ["row-1"]);
}

#[tokio::test]
async fn sync_unchanged_params_log_nothing_at_info() {
    let handler = RwLock::new(handler());
    initialize_guardrail(
        &handler,
        guardrail(Some("row-1"), "pii", BEDROCK_PRE),
        GuardrailDefinitionLocation::Db,
    )
    .await
    .unwrap();
    let (captured, _guard) = capture();
    sync_guardrail_from_db(&handler, guardrail(Some("row-1"), "pii", BEDROCK_PRE))
        .await
        .unwrap();
    assert!(!logged(&captured).contains("re-initializing"));
}

#[tokio::test]
async fn sync_a_renamed_guardrail_counts_as_changed() {
    let mut handler = RwLock::new(handler());
    initialize_guardrail(
        &handler,
        guardrail(Some("row-1"), "pii", BEDROCK_PRE),
        GuardrailDefinitionLocation::Db,
    )
    .await
    .unwrap();
    let synced = sync_guardrail_from_db(&handler, guardrail(Some("row-1"), "renamed", BEDROCK_PRE))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(synced.guardrail_name, "renamed");
    assert_eq!(
        handler
            .get_mut()
            .get_guardrail_by_id("row-1")
            .unwrap()
            .guardrail_name,
        "renamed"
    );
}
