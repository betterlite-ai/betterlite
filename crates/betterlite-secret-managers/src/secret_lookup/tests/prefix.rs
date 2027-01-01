#[tokio::test]
async fn prefix_removes_a_single_os_environ_reference() {
    let environment = environment(&[("DB_PASSWORD", "db-secret")]);
    let value = base_lookup()
        .get_secret(&environment, "os.environ/DB_PASSWORD", None)
        .await
        .expect("the lookup should succeed");
    assert_eq!(text_value(value.as_ref()).as_deref(), Some("db-secret"));
}

#[tokio::test]
async fn prefix_removes_every_os_environ_occurrence() {
    let environment = environment(&[("DB_PASSWORD", "db-secret"), ("AB", "joined")]);
    let lookup = base_lookup();
    let repeated = lookup
        .get_secret(&environment, "os.environ/os.environ/DB_PASSWORD", None)
        .await
        .expect("two leading prefixes should resolve");
    assert_eq!(text_value(repeated.as_ref()).as_deref(), Some("db-secret"));
    let embedded = lookup
        .get_secret(&environment, "os.environ/Aos.environ/B", None)
        .await
        .expect("an embedded prefix should be removed too");
    assert_eq!(text_value(embedded.as_ref()).as_deref(), Some("joined"));
}

#[tokio::test]
async fn prefix_formed_by_replacement_is_part_of_the_secret_name() {
    let variables = environment(&[("os.environ/KEY", "literal"), ("KEY", "stripped")]);
    let lookup = base_lookup();
    let name = "os.environ/os.os.environ/environ/KEY";
    let local = lookup.get_secret(&variables, name, None).await.unwrap();
    assert_eq!(text_value(local.as_ref()).as_deref(), Some("literal"));
    let manager = Arc::new(FakeManager::with(ManagerReply::Text("managed")));
    let mut state = manager_state(
        custom_client_with(&manager),
        Some(SecretManagerSettings::default()),
    );
    state.hosted_keys = Some(vec!["os.environ/KEY".to_owned()]);
    *lookup.manager.write().unwrap() = Some(Arc::new(state));
    let secret = lookup.get_secret(&variables, name, None).await.unwrap();
    assert_eq!(text_value(secret.as_ref()).as_deref(), Some("managed"));
    assert_eq!(manager.reads(), vec!["os.environ/KEY".to_owned()]);
    let snapshot = lookup
        .resolve(SecretRequest {
            source: ManagerSource::Snapshot(None),
            env: &variables,
            name,
        })
        .await
        .unwrap();
    assert_eq!(text_value(snapshot.as_ref()).as_deref(), Some("literal"));
}

#[tokio::test]
async fn prefix_leaves_a_name_that_starts_differently_alone() {
    let environment = environment(&[("prefix/os.environ/NAME", "literal")]);
    let value = base_lookup()
        .get_secret(&environment, "prefix/os.environ/NAME", None)
        .await
        .expect("the literal name should resolve");
    assert_eq!(text_value(value.as_ref()).as_deref(), Some("literal"));
}

#[tokio::test]
async fn prefix_missing_name_returns_none() {
    let value = base_lookup()
        .get_secret(&BTreeMap::new(), "os.environ/MISSING", None)
        .await
        .expect("a missing name is not an error");
    assert!(value.is_none());
}
