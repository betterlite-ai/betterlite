fn install_custom_reader(lookup: &SecretLookup) -> Arc<FakeManager> {
    let manager = Arc::new(FakeManager::with(ManagerReply::Text("manager-value")));
    let state = manager_state(
        custom_client_with(&manager),
        Some(SecretManagerSettings::default()),
    );
    *lookup.manager.write().unwrap() = Some(Arc::new(state));
    manager
}

#[tokio::test]
async fn manager_reads_a_text_value_through_the_client() {
    let lookup = base_lookup();
    let manager = install_custom_reader(&lookup);
    let value = lookup
        .get_secret(&BTreeMap::new(), "db-password", None)
        .await
        .expect("the manager read should succeed");
    assert_eq!(text_value(value.as_ref()).as_deref(), Some("manager-value"));
    assert_eq!(manager.reads(), vec!["db-password".to_owned()]);
}

#[rstest]
#[case::padded_true("  True\n", Some(true), None)]
#[case::plain_false("False", Some(false), None)]
#[case::trailing_space("True ", Some(true), None)]
#[case::lowercase_true("true", None, Some("true"))]
#[case::commented("True # comment", None, Some("True # comment"))]
#[case::parenthesized("(True)", None, Some("(True)"))]
#[case::number("1", None, Some("1"))]
#[tokio::test]
async fn manager_text_becomes_a_boolean_only_for_the_python_literals(
    #[case] text: &'static str,
    #[case] expected_bool: Option<bool>,
    #[case] expected_text: Option<&str>,
) {
    let lookup = base_lookup();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager_state(
        custom_client(ManagerReply::Text(text)),
        Some(SecretManagerSettings::default()),
    )));
    let value = lookup
        .get_secret(&BTreeMap::new(), "db-password", None)
        .await
        .expect("the manager read should succeed");
    assert_eq!(bool_value(value.as_ref()), expected_bool);
    assert_eq!(text_value(value.as_ref()).as_deref(), expected_text);
    let credential = lookup
        .get_secret_str(&BTreeMap::new(), "os.environ/db-password", None)
        .await
        .unwrap();
    assert_eq!(
        credential.as_ref().map(ExposeSecret::expose_secret),
        expected_text
    );
}

#[tokio::test]
async fn manager_dispatch_error_falls_back_to_the_environment() {
    let (logs, _guard) = capture_logs();
    let lookup = base_lookup();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager_state(
        custom_client(ManagerReply::Failure),
        Some(SecretManagerSettings::default()),
    )));
    let environment = environment(&[("db-password", "True")]);
    let value = lookup
        .get_secret(&environment, "db-password", None)
        .await
        .expect("the environment fallback should succeed");
    assert_eq!(bool_value(value.as_ref()), Some(true));
    assert!(
        logs.text().contains(
            "Defaulting to os.environ value for key=db-password. An exception occurred - "
        )
    );
}

#[tokio::test]
async fn manager_dispatch_error_without_an_environment_value_returns_none() {
    let lookup = base_lookup();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager_state(
        custom_client(ManagerReply::Failure),
        Some(SecretManagerSettings::default()),
    )));
    let value = lookup
        .get_secret(&BTreeMap::new(), "db-password", None)
        .await
        .expect("a missing fallback is not an error");
    assert!(value.is_none());
}

#[tokio::test]
async fn manager_none_result_does_not_fall_back_to_the_environment() {
    let mut state = manager_state(
        aws_secrets_client(None),
        Some(SecretManagerSettings::default()),
    );
    state.system = Some(KeyManagementSystem::AwsSecretManager);
    let lookup = base_lookup();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(state));
    let environment = environment(&[("db-password", "env-value")]);
    let value = lookup
        .get_secret(&environment, "db-password", None)
        .await
        .expect("a None dispatch result is not an error");
    assert!(value.is_none());
}

#[tokio::test]
async fn manager_hosted_keys_excluding_the_name_reads_the_environment_locally() {
    let manager = Arc::new(FakeManager::with(ManagerReply::Text("manager-value")));
    let mut state = manager_state(
        custom_client_with(&manager),
        Some(SecretManagerSettings::default()),
    );
    state.hosted_keys = Some(vec!["other-key".to_owned()]);
    let lookup = base_lookup();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(state));
    let variables = environment(&[("db-password", "true")]);
    let literal = lookup
        .get_secret(&variables, "db-password", None)
        .await
        .expect("the local read should succeed");
    assert_eq!(text_value(literal.as_ref()).as_deref(), Some("true"));
    assert_eq!(manager.reads(), Vec::<String>::new());
    let upper_variables = environment(&[("db-password", "True")]);
    let parsed = lookup
        .get_secret(&upper_variables, "db-password", None)
        .await
        .expect("the local read should succeed");
    assert_eq!(bool_value(parsed.as_ref()), Some(true));
}

#[tokio::test]
async fn manager_hosted_keys_including_the_name_reads_the_manager() {
    let mut state = manager_state(
        custom_client(ManagerReply::Text("manager-value")),
        Some(SecretManagerSettings::default()),
    );
    state.hosted_keys = Some(vec!["db-password".to_owned()]);
    let lookup = base_lookup();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(state));
    let value = lookup
        .get_secret(&BTreeMap::new(), "db-password", None)
        .await
        .expect("the manager read should succeed");
    assert_eq!(text_value(value.as_ref()).as_deref(), Some("manager-value"));
}

#[tokio::test]
async fn manager_hosted_keys_match_the_name_after_the_prefix_is_removed() {
    let mut state = manager_state(
        custom_client(ManagerReply::Text("manager-value")),
        Some(SecretManagerSettings::default()),
    );
    state.hosted_keys = Some(vec!["db-password".to_owned()]);
    let lookup = base_lookup();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(state));
    let value = lookup
        .get_secret(&BTreeMap::new(), "os.environ/db-password", None)
        .await
        .expect("the manager read should succeed");
    assert_eq!(text_value(value.as_ref()).as_deref(), Some("manager-value"));
}

#[tokio::test]
async fn manager_write_only_access_reads_the_environment() {
    let manager = Arc::new(FakeManager::with(ManagerReply::Text("manager-value")));
    let mut state = manager_state(
        custom_client_with(&manager),
        Some(SecretManagerSettings::default()),
    );
    state.access_mode = SecretAccessMode::WriteOnly;
    let lookup = base_lookup();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(state));
    let environment = environment(&[("db-password", "true")]);
    let value = lookup
        .get_secret(&environment, "db-password", None)
        .await
        .expect("the environment branch should succeed");
    assert_eq!(bool_value(value.as_ref()), Some(true));
    assert_eq!(manager.reads(), Vec::<String>::new());
}

#[tokio::test]
async fn manager_oidc_names_bypass_the_configured_manager() {
    let manager = Arc::new(FakeManager::with(ManagerReply::Text("manager-value")));
    let mut state = manager_state(
        custom_client_with(&manager),
        Some(SecretManagerSettings::default()),
    );
    state.hosted_keys = Some(vec!["oidc/env/TOKEN".to_owned()]);
    let lookup = base_lookup();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(state));
    let variables = environment(&[("TOKEN", "env-token")]);
    let value = lookup
        .get_secret(&variables, "oidc/env/TOKEN", None)
        .await
        .expect("the OIDC provider should succeed");
    assert_eq!(text_value(value.as_ref()).as_deref(), Some("env-token"));
    assert_eq!(manager.reads(), Vec::<String>::new());
}

#[tokio::test]
async fn manager_without_settings_reads_the_environment() {
    let lookup = base_lookup();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager_state(
        custom_client(ManagerReply::Failure),
        None,
    )));
    let environment = environment(&[("db-password", "env-value")]);
    let value = lookup
        .get_secret(&environment, "db-password", None)
        .await
        .expect("the environment branch should succeed");
    assert_eq!(text_value(value.as_ref()).as_deref(), Some("env-value"));
}

#[tokio::test]
async fn manager_without_a_system_reads_the_environment_without_a_dispatch_error() {
    let (logs, _guard) = capture_logs();
    let mut state = manager_state(
        custom_client(ManagerReply::Text("manager-value")),
        Some(SecretManagerSettings::default()),
    );
    state.system = None;
    let lookup = base_lookup();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(state));
    let environment = environment(&[("db-password", "env-value")]);
    let value = lookup
        .get_secret(&environment, "db-password", None)
        .await
        .expect("the local read should succeed");
    assert_eq!(text_value(value.as_ref()).as_deref(), Some("env-value"));
    assert!(!logs.text().contains("Defaulting to os.environ value"));
}

#[tokio::test]
async fn snapshot_lookup_resolves_prefixed_oidc_before_manager_dispatch() {
    let manager = Arc::new(FakeManager::with(ManagerReply::Text("managed")));
    let snapshot = manager_state(
        custom_client_with(&manager),
        Some(SecretManagerSettings::default()),
    );
    let variables = environment(&[("TOKEN", "oidc-token")]);
    let value = base_lookup()
        .resolve(SecretRequest {
            source: ManagerSource::Snapshot(Some(&snapshot)),
            env: &variables,
            name: "os.environ/oidc/env/TOKEN",
        })
        .await
        .unwrap();
    assert_eq!(text_value(value.as_ref()).as_deref(), Some("oidc-token"));
    assert!(manager.reads().is_empty());
}

#[tokio::test]
async fn manager_snapshot_resolution_does_not_consult_the_live_cell() {
    let live = Arc::new(FakeManager::with(ManagerReply::Text("live-value")));
    let lookup = base_lookup();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager_state(
        custom_client_with(&live),
        Some(SecretManagerSettings::default()),
    )));
    let variables = environment(&[("KMS", "env-value")]);
    let host = lookup
        .resolve(SecretRequest {
            source: ManagerSource::Snapshot(None),
            env: &variables,
            name: "os.environ/KMS",
        })
        .await
        .expect("the environment branch should succeed");
    assert_eq!(text_value(host.as_ref()).as_deref(), Some("env-value"));
    assert_eq!(live.reads(), Vec::<String>::new());
    let snapshot_manager = Arc::new(FakeManager::with(ManagerReply::Text("snapshot-value")));
    let snapshot = manager_state(
        custom_client_with(&snapshot_manager),
        Some(SecretManagerSettings::default()),
    );
    let managed = lookup
        .resolve(SecretRequest {
            source: ManagerSource::Snapshot(Some(&snapshot)),
            env: &BTreeMap::new(),
            name: "db-password",
        })
        .await
        .expect("the snapshot manager read should succeed");
    assert_eq!(
        text_value(managed.as_ref()).as_deref(),
        Some("snapshot-value")
    );
    assert_eq!(live.reads(), Vec::<String>::new());
    assert_eq!(snapshot_manager.reads(), vec!["db-password".to_owned()]);
}

fn install_aws_secrets(lookup: &SecretLookup, client: &Arc<FakeAwsSecrets>, primary: Option<&str>) {
    let settings = SecretManagerSettings {
        primary_secret_name: primary.map(str::to_owned),
        optional_params: CustomParams::new(),
    };
    let mut state = manager_state(aws_secrets_client_with(client), Some(settings));
    state.system = Some(KeyManagementSystem::AwsSecretManager);
    *lookup.manager.write().unwrap() = Some(Arc::new(state));
}

#[rstest]
#[case::field(
    Some(r#"{"DB_PASSWORD":"from-primary","OTHER":"other"}"#),
    Some("from-primary")
)]
#[case::absent(None, None)]
#[case::empty(Some(""), None)]
#[case::missing_field(Some(r#"{"OTHER":"other"}"#), None)]
#[case::malformed(Some("malformed"), Some("fallback"))]
#[tokio::test]
async fn aws_bootstrap_primary_reads_local_json_without_a_request(
    #[case] document: Option<&str>,
    #[case] expected: Option<&str>,
    #[values(
        "AWS_REGION",
        "AWS_REGION_NAME",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_BEDROCK_RUNTIME_ENDPOINT"
    )]
    primary: &str,
) {
    let lookup = base_lookup();
    let client = Arc::new(FakeAwsSecrets::returning(Some("remote")));
    install_aws_secrets(&lookup, &client, Some(primary));
    let mut variables = environment(&[("DB_PASSWORD", "fallback")]);
    if let Some(text) = document {
        variables.insert(primary.to_owned(), text.to_owned());
    }
    let found = lookup
        .get_secret_str(&variables, "os.environ/DB_PASSWORD", None)
        .await
        .unwrap();
    assert_eq!(found.as_ref().map(ExposeSecret::expose_secret), expected);
    assert!(client.reads().is_empty());
}

#[tokio::test]
async fn aws_bootstrap_field_takes_precedence_over_a_local_primary() {
    let lookup = base_lookup();
    let client = Arc::new(FakeAwsSecrets::returning(Some("remote")));
    install_aws_secrets(&lookup, &client, Some("AWS_REGION"));
    let variables = environment(&[
        ("AWS_REGION", r#"{"AWS_REGION_NAME":"from-primary"}"#),
        ("AWS_REGION_NAME", "local"),
    ]);
    let found = lookup
        .get_secret_str(&variables, "os.environ/AWS_REGION_NAME", None)
        .await
        .unwrap();
    assert_eq!(found.unwrap().expose_secret(), "local");
    assert!(client.reads().is_empty());
}

#[rstest]
#[case::access_key_id("AWS_ACCESS_KEY_ID")]
#[case::secret_access_key("AWS_SECRET_ACCESS_KEY")]
#[case::region_name("AWS_REGION_NAME")]
#[case::region("AWS_REGION")]
#[case::bedrock_endpoint("AWS_BEDROCK_RUNTIME_ENDPOINT")]
#[tokio::test]
async fn aws_bootstrap_references_bypass_direct_and_primary_reads(
    #[case] name: &str,
    #[values(None, Some("primary"))] primary: Option<&str>,
    #[values(Some("local"), Some(""), None)] expected: Option<&str>,
) {
    let client = Arc::new(FakeAwsSecrets::returning(Some("remote")));
    let lookup = base_lookup();
    install_aws_secrets(&lookup, &client, primary);
    let reference = format!("os.environ/{name}");
    let variables = expected.map_or_else(BTreeMap::new, |value| environment(&[(name, value)]));
    let found = lookup
        .get_secret_str(&variables, &reference, None)
        .await
        .unwrap();
    assert_eq!(found.as_ref().map(ExposeSecret::expose_secret), expected);
    assert!(client.reads().is_empty());

    let region = lookup
        .get_secret_str(&BTreeMap::new(), "os.environ/AWS_DEFAULT_REGION", None)
        .await
        .unwrap();
    assert_eq!(region.unwrap().expose_secret(), "remote");
    assert_eq!(client.reads(), ["AWS_DEFAULT_REGION"]);
}

#[tokio::test]
async fn an_aws_secret_manager_reference_reads_the_manager() {
    let (logs, _guard) = capture_logs();
    let variables = environment(&[("DB_PASSWORD", "env-value")]);
    let answering = Arc::new(FakeAwsSecrets::returning(Some("manager-value")));
    let lookup = base_lookup();
    install_aws_secrets(&lookup, &answering, None);
    let managed = lookup
        .get_secret(&variables, "os.environ/DB_PASSWORD", None)
        .await
        .expect("the manager read should succeed");
    assert_eq!(
        text_value(managed.as_ref()).as_deref(),
        Some("manager-value")
    );
    assert_eq!(answering.reads(), vec!["DB_PASSWORD".to_owned()]);
    assert!(!logs.text().contains("Defaulting to os.environ value"));
    let failing = Arc::new(FakeAwsSecrets::failing());
    install_aws_secrets(&lookup, &failing, None);
    let fallback = lookup
        .get_secret(&variables, "os.environ/DB_PASSWORD", None)
        .await
        .expect("the environment fallback should succeed");
    assert_eq!(text_value(fallback.as_ref()).as_deref(), Some("env-value"));
    assert_eq!(failing.reads(), vec!["DB_PASSWORD".to_owned()]);
    assert!(
        logs.text().contains(
            "Defaulting to os.environ value for key=DB_PASSWORD. An exception occurred - "
        )
    );
}

#[tokio::test]
async fn an_aws_kms_reference_decrypts_through_the_client() {
    let kms = Arc::new(FakeAwsKms::default());
    let mut state = manager_state(
        aws_kms_client_with(&kms),
        Some(SecretManagerSettings::default()),
    );
    state.system = Some(KeyManagementSystem::AwsKms);
    let lookup = base_lookup();
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(state));
    let variables = environment(&[("DB_KEY", "Y2lwaGVydGV4dA==")]);
    let value = lookup
        .get_secret(&variables, "os.environ/DB_KEY", None)
        .await
        .expect("the KMS read should succeed");
    assert_eq!(text_value(value.as_ref()).as_deref(), Some("kms-plaintext"));
    assert_eq!(kms.ciphertexts(), vec![b"ciphertext".to_vec()]);
    let missing = lookup
        .get_secret(&BTreeMap::new(), "os.environ/DB_KEY", None)
        .await
        .expect("a missing value is not an error");
    assert!(missing.is_none());
    assert_eq!(kms.ciphertexts().len(), 1);
}
