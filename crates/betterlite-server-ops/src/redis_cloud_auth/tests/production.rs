fn environment_secrets(environment: &BTreeMap<String, String>) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment.clone())),
    }
}

fn answering(name: &str, value: &str) -> Arc<RecordingReader> {
    let reader = RecordingReader::default();
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(name.to_owned(), value.to_owned());
    Arc::new(reader)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_cloud_redis_auth_returns_none_without_a_provider() {
    let environment = BTreeMap::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("")
    .unwrap();
    let secrets = environment_secrets(&environment);
    let source = production_cloud_redis_auth(&config, &environment, &secrets, proxied_client())
        .await
        .unwrap();
    assert!(source.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_cloud_redis_auth_builds_a_source_for_a_configured_provider() {
    let environment = BTreeMap::from([(
        "REDIS_GCP_SERVICE_ACCOUNT".to_owned(),
        "sa@project.iam.gserviceaccount.com".to_owned(),
    )]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("")
    .unwrap();
    let secrets = environment_secrets(&environment);
    let source = production_cloud_redis_auth(&config, &environment, &secrets, proxied_client())
        .await
        .unwrap();
    assert!(source.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_cloud_redis_auth_reads_the_manager() {
    let environment = BTreeMap::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("")
    .unwrap();
    assert!(config.sections.redis_credentials.provider.is_none());
    let reader = answering(
        "REDIS_GCP_SERVICE_ACCOUNT",
        "sa@project.iam.gserviceaccount.com",
    );
    let shared = Arc::new(AsyncMutex::new(environment.clone()));
    let secrets = live_with_reader(Arc::clone(&reader), None, shared);
    let source = production_cloud_redis_auth(&config, &environment, &secrets, proxied_client())
        .await
        .unwrap();
    assert!(source.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_cloud_redis_auth_asks_no_azure_names_without_azure_ad() {
    let environment = BTreeMap::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("")
    .unwrap();
    let reader = answering("REDIS_AZURE_AD_TOKEN", "false");
    let shared = Arc::new(AsyncMutex::new(environment.clone()));
    let secrets = live_with_reader(Arc::clone(&reader), None, shared);
    let source = production_cloud_redis_auth(&config, &environment, &secrets, proxied_client())
        .await
        .unwrap();
    assert!(source.is_none());
    let reads = reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(reads.iter().any(|name| name == "REDIS_AZURE_AD_TOKEN"));
    assert!(
        !reads.iter().any(|name| matches!(
            name.as_str(),
            "AZURE_CLIENT_ID" | "AZURE_TENANT_ID" | "AZURE_CLIENT_SECRET"
        )),
        "{reads:?}"
    );
}
