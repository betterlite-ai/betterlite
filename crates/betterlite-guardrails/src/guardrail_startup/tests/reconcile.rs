async fn initialized(
    handler: &RwLock<InMemoryGuardrailHandler>,
    id: &str,
    source: GuardrailDefinitionLocation,
) {
    let entry = guardrail(Some(id), id, BEDROCK_PRE);
    initialize_guardrail(handler, entry, source).await.unwrap();
}

#[tokio::test]
async fn reconcile_removes_db_entries_missing_from_the_set_in_the_order_found() {
    let mut handler = RwLock::new(handler());
    initialized(&handler, "first", GuardrailDefinitionLocation::Db).await;
    initialized(&handler, "second", GuardrailDefinitionLocation::Db).await;
    initialized(&handler, "third", GuardrailDefinitionLocation::Db).await;
    initialized(&handler, "fourth", GuardrailDefinitionLocation::Db).await;
    let kept = BTreeSet::from(["second".to_owned()]);
    assert_eq!(
        handler.get_mut().reconcile_db_guardrails(&kept),
        ["first", "third", "fourth"]
    );
    assert_eq!(held_ids(handler.get_mut()), ["second"]);
    assert_eq!(handler.get_mut().all_callbacks().count(), 1);
}

#[tokio::test]
async fn reconcile_never_touches_config_guardrails() {
    let mut handler = RwLock::new(handler());
    initialized(&handler, "from-file", GuardrailDefinitionLocation::Config).await;
    initialized(&handler, "from-db", GuardrailDefinitionLocation::Db).await;
    let removed = handler.get_mut().reconcile_db_guardrails(&BTreeSet::new());
    assert_eq!(removed, ["from-db"]);
    assert_eq!(held_ids(handler.get_mut()), ["from-file"]);
    assert_eq!(
        handler.get_mut().get_source("from-file"),
        Some(GuardrailDefinitionLocation::Config)
    );
}

#[tokio::test]
async fn reconcile_keeps_every_db_entry_the_database_still_has() {
    let mut handler = RwLock::new(handler());
    initialized(&handler, "kept", GuardrailDefinitionLocation::Db).await;
    let present = BTreeSet::from(["kept".to_owned(), "elsewhere".to_owned()]);
    assert!(
        handler
            .get_mut()
            .reconcile_db_guardrails(&present)
            .is_empty()
    );
    assert_eq!(held_ids(handler.get_mut()), ["kept"]);
}

#[tokio::test]
async fn reconcile_logs_each_removal_at_info() {
    let (captured, _guard) = capture();
    let mut handler = RwLock::new(handler());
    initialized(&handler, "gone", GuardrailDefinitionLocation::Db).await;
    handler.get_mut().reconcile_db_guardrails(&BTreeSet::new());
    let text = logged(&captured);
    assert!(text.contains("INFO"), "{text}");
    assert!(
        text.contains("Reconcile: removing stale DB-backed guardrail 'gone' from memory (deleted in DB by another pod)"),
        "{text}"
    );
}
