#[tokio::test]
async fn secret_lookup_clone_keeps_the_manager_and_the_tokens() {
    let clock = Arc::new(ManualClock::at(1_700_000_000));
    let replies = vec![
        answer("first-token"),
        answer("second-token"),
        answer("third-token"),
    ];
    let (lookup, http) = scripted_lookup(replies, &clock);
    let manager = Arc::new(FakeManager::with(ManagerReply::Text("manager-value")));
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager_state(
        custom_client_with(&manager),
        Some(SecretManagerSettings::default()),
    )));
    let fetched = lookup
        .get_secret(&BTreeMap::new(), "oidc/google/first", None)
        .await
        .expect("the first token read should succeed");
    assert_eq!(text_value(fetched.as_ref()).as_deref(), Some("first-token"));
    let mirror = lookup.clone();
    let read = mirror
        .get_secret(&BTreeMap::new(), "db-password", None)
        .await
        .expect("the clone reads through the same manager");
    assert_eq!(text_value(read.as_ref()).as_deref(), Some("manager-value"));
    assert_eq!(manager.reads(), vec!["db-password".to_owned()]);
    let carried = mirror
        .get_secret(&BTreeMap::new(), "oidc/google/first", None)
        .await
        .expect("the clone carries the token fetched before it");
    assert_eq!(text_value(carried.as_ref()).as_deref(), Some("first-token"));
    assert_eq!(http.requests().len(), 1);
    let later = mirror
        .get_secret(&BTreeMap::new(), "oidc/google/second", None)
        .await
        .expect("the clone fetches a token of its own");
    assert_eq!(text_value(later.as_ref()).as_deref(), Some("second-token"));
    let origin = lookup
        .get_secret(&BTreeMap::new(), "oidc/google/second", None)
        .await
        .expect("the original does not see the clone's new token");
    assert_eq!(text_value(origin.as_ref()).as_deref(), Some("third-token"));
    assert_eq!(http.requests().len(), 3);
}

#[tokio::test]
async fn shared_lookup_publishes_new_tokens_without_copying_the_cache() {
    let clock = Arc::new(ManualClock::at(1_700_000_000));
    let (lookup, http) = scripted_lookup(vec![answer("new-token")], &clock);
    let reload = lookup.with_tokens(TokenScope::Shared);
    assert!(Arc::ptr_eq(&lookup.manager, &reload.manager));
    assert!(Arc::ptr_eq(&lookup.oidc_cache, &reload.oidc_cache));
    let variables = BTreeMap::new();
    let reference = "os.environ/oidc/google/app";
    let fetched = reload
        .get_secret(&variables, reference, None)
        .await
        .unwrap();
    assert_eq!(text_value(fetched.as_ref()).as_deref(), Some("new-token"));
    let reused = lookup
        .get_secret(&variables, reference, None)
        .await
        .unwrap();
    assert_eq!(text_value(reused.as_ref()).as_deref(), Some("new-token"));
    assert_eq!(http.requests().len(), 1);
}

#[tokio::test]
async fn a_clone_reads_a_manager_installed_after_it() {
    let original = base_lookup();
    let mirror = original.clone();
    let manager = Arc::new(FakeManager::with(ManagerReply::Text("manager-value")));
    *original
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager_state(
        custom_client_with(&manager),
        Some(SecretManagerSettings::default()),
    )));
    let resolved = mirror
        .get_secret(&BTreeMap::new(), "db-password", None)
        .await
        .expect("the clone reads the manager installed after it was made");
    assert_eq!(
        text_value(resolved.as_ref()).as_deref(),
        Some("manager-value")
    );
    assert_eq!(manager.reads(), vec!["db-password".to_owned()]);
    *mirror
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = None;
    let variables = environment(&[("db-password", "env-value")]);
    let local = original
        .get_secret(&variables, "db-password", None)
        .await
        .expect("the original reads the environment once the manager is cleared");
    assert_eq!(text_value(local.as_ref()).as_deref(), Some("env-value"));
}

struct ClearingManager {
    cell: SharedManager,
}

impl CustomSecretManager for ClearingManager {
    fn secret_manager_name(&self) -> &'static str {
        "clearing"
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        let result = self.sync_read_secret(secret_name, optional_params);
        Box::pin(async move { result })
    }

    fn sync_read_secret(
        &self,
        _secret_name: &str,
        _optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        let mut current = match self.cell.try_write() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return Err(CustomSecretError::Operation(CustomOperationFailure {
                    operation: CustomSecretOperation::ReadSynchronously,
                    exception_type: "RuntimeError".to_owned(),
                    message: "the manager read holds no selection lock".to_owned(),
                }));
            }
        };
        *current = None;
        drop(current);
        Ok(Some(SecretString::from("manager-value")))
    }
}

struct SnapshotWatchingHttp {
    observed: Arc<Mutex<usize>>,
    manager: Weak<ManagerState>,
}

impl OidcHttp for SnapshotWatchingHttp {
    fn get(&self, _request: OidcRequest) -> SecretFuture<'_, OidcResponse, OidcHttpError> {
        *self.observed.lock().unwrap_or_else(PoisonError::into_inner) = self.manager.strong_count();
        Box::pin(ready(Ok(OidcResponse {
            status: 200,
            body: b"google-token".to_vec(),
        })))
    }
}

#[tokio::test]
async fn oidc_read_does_not_clone_the_installed_manager() {
    let mut lookup = base_lookup();
    let state = Arc::new(manager_state(
        custom_client(ManagerReply::Text("manager-value")),
        Some(SecretManagerSettings::default()),
    ));
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&state));
    let observed = Arc::new(Mutex::new(0_usize));
    lookup.oidc_http = Arc::new(SnapshotWatchingHttp {
        observed: Arc::clone(&observed),
        manager: Arc::downgrade(&state),
    });
    drop(state);
    let value = lookup
        .get_secret(&BTreeMap::new(), "oidc/google/audience", None)
        .await
        .expect("the OIDC read succeeds");
    assert_eq!(text_value(value.as_ref()).as_deref(), Some("google-token"));
    assert_eq!(
        *observed.lock().unwrap_or_else(PoisonError::into_inner),
        1_usize
    );
}

#[tokio::test]
async fn a_manager_read_holds_no_selection_lock() {
    let lookup = base_lookup();
    let clearing = Arc::new(ClearingManager {
        cell: Arc::clone(&lookup.manager),
    });
    let client: Arc<dyn CustomSecretManager> = clearing;
    *lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(manager_state(
        SecretManagerClient::Custom(client),
        Some(SecretManagerSettings::default()),
    )));
    let managed = lookup
        .get_secret(&BTreeMap::new(), "db-password", None)
        .await
        .expect("the manager read succeeds");
    assert_eq!(
        text_value(managed.as_ref()).as_deref(),
        Some("manager-value")
    );
    let variables = environment(&[("db-password", "env-value")]);
    let local = lookup
        .get_secret(&variables, "db-password", None)
        .await
        .expect("the next read answers the environment");
    assert_eq!(text_value(local.as_ref()).as_deref(), Some("env-value"));
}
