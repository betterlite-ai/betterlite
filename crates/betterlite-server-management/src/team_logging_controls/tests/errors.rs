use super::*;

#[tokio::test]
async fn http_error_passthrough() {
    let mut store = fake_store(Some(team("team-1", METADATA)));
    let probe = HttpFailure {
        status: StatusCode::IM_A_TEAPOT,
        detail: ErrorDetail::Error {
            error: String::from("teapot"),
        },
    };
    store.find_failure = Some(StoreFailure::Http(probe.clone()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (audit, _tasks) = audit_with_writer(Arc::new(RecordingWriter::default()));
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let cipher = cipher();
    let read_error = run_read(
        Some(&store),
        &team_access(false),
        &caller,
        "team-1",
        &cipher,
    )
    .await
    .unwrap_err();
    assert_eq!(
        read_error.failure(),
        TeamLoggingFailure::Detail(probe.clone())
    );
    let detail_failure = read_error.failure();
    assert_eq!(detail_failure.class_name(), "HTTPException");
    assert_eq!(detail_failure.message(), "teapot");
    assert_eq!(detail_failure.status(), Some(418));
    let disable_error = run_disable(
        Some(&store),
        &team_access(false),
        &cache,
        &audit,
        &caller,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap_err();
    assert_eq!(
        disable_error.failure(),
        TeamLoggingFailure::Detail(probe.clone())
    );
    let update_probe = HttpFailure {
        status: StatusCode::CONFLICT,
        detail: ErrorDetail::Text(String::from("conflict")),
    };
    let mut update_store = fake_store(Some(team("team-1", METADATA)));
    update_store.update_failure = Some(StoreFailure::Http(update_probe.clone()));
    let error = run_disable(
        Some(&update_store),
        &team_access(false),
        &cache,
        &audit,
        &caller,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap_err();
    assert_eq!(error.failure(), TeamLoggingFailure::Detail(update_probe));
}

#[tokio::test]
async fn proxy_error_passthrough() {
    let probe = ProxyException::new(ProxyExceptionInit {
        message: String::from("proxy exploded"),
        error_type: String::from("invalid_request_error"),
        param: Some(String::from("model")),
        code: ExceptionCode::Status(422),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let mut store = fake_store(Some(team("team-1", METADATA)));
    store.find_failure = Some(StoreFailure::Proxy(probe.clone()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (audit, _tasks) = audit_with_writer(Arc::new(RecordingWriter::default()));
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let cipher = cipher();
    let read_error = run_read(
        Some(&store),
        &team_access(false),
        &caller,
        "team-1",
        &cipher,
    )
    .await
    .unwrap_err();
    assert_eq!(
        read_error.failure(),
        TeamLoggingFailure::Proxy(probe.clone())
    );
    let raised = read_error.failure();
    assert_eq!(raised.class_name(), "ProxyException");
    assert_eq!(raised.message(), "proxy exploded");
    assert_eq!(raised.status(), Some(422));
    let disable_error = run_disable(
        Some(&store),
        &team_access(false),
        &cache,
        &audit,
        &caller,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap_err();
    assert_eq!(
        disable_error.failure(),
        TeamLoggingFailure::Proxy(probe.clone())
    );
    let mut update_store = fake_store(Some(team("team-1", METADATA)));
    update_store.update_failure = Some(StoreFailure::Proxy(probe.clone()));
    let error = run_disable(
        Some(&update_store),
        &team_access(false),
        &cache,
        &audit,
        &caller,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap_err();
    assert_eq!(error.failure(), TeamLoggingFailure::Proxy(probe));
}

#[tokio::test]
async fn generic_error_500() {
    let mut store = fake_store(Some(team("team-1", METADATA)));
    store.find_failure = Some(StoreFailure::Failed(String::from("boom")));
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache = RecordingCache::new(Arc::clone(&events));
    let (audit, _tasks) = audit_with_writer(Arc::new(RecordingWriter::default()));
    let caller = caller(Some(UserRole::ProxyAdmin), Some("admin"));
    let cipher = cipher();
    let read_error = run_read(
        Some(&store),
        &team_access(false),
        &caller,
        "team-1",
        &cipher,
    )
    .await
    .unwrap_err();
    assert_eq!(
        read_error.failure(),
        proxy_failure("Internal Server Error, boom")
    );
    let mut update_store = fake_store(Some(team("team-1", METADATA)));
    update_store.update_failure = Some(StoreFailure::Failed(String::from("boom")));
    let disable_error = run_disable(
        Some(&update_store),
        &team_access(false),
        &cache,
        &audit,
        &caller,
        None,
        "team-1",
        &cipher,
    )
    .await
    .unwrap_err();
    let TeamLoggingFailure::Proxy(exception) = disable_error.failure() else {
        panic!("a generic failure becomes a ProxyException");
    };
    assert_eq!(exception.message, "Internal Server Error, boom");
    assert_eq!(exception.error_type, "internal_server_error");
    assert_eq!(exception.param.as_deref(), Some("None"));
    assert_eq!(exception.code, "500");
}

#[tokio::test]
async fn caller_from_auth() {
    let mut input: BTreeMap<String, JsonData> = BTreeMap::new();
    input.insert(
        String::from("team_id"),
        JsonData::String(String::from("team-1")),
    );
    input.insert(
        String::from("metadata"),
        JsonData::Object(BTreeMap::from([(
            String::from("service_account_id"),
            JsonData::String(String::from("sa")),
        )])),
    );
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(input)).unwrap();
    let caller = LoggingCaller::from_auth(&auth).unwrap();
    assert_eq!(caller.team_id.as_deref(), Some("team-1"));
    assert!(caller.team_service_account);
    assert_eq!(caller.team_caller().team_id.as_deref(), Some("team-1"));
    assert!(caller.identity().user_id.is_none());
}

#[tokio::test]
async fn access_error_keeps_its_status() {
    let error = TeamLoggingError::Access(TeamAccessError::Denied);
    assert_eq!(
        error.failure(),
        TeamLoggingFailure::Detail(HttpFailure {
            status: StatusCode::FORBIDDEN,
            detail: ErrorDetail::Text(String::from("You do not have access to this team")),
        })
    );
}

#[tokio::test]
async fn disable_rejects_non_object_metadata() {
    let error = disable_callbacks(&Json::Null, &cipher()).unwrap_err();
    assert_eq!(
        error.failure(),
        TeamLoggingFailure::Proxy(ProxyException::new(ProxyExceptionInit {
            message: format!("Internal Server Error, {error}"),
            error_type: String::from("internal_server_error"),
            param: Some(String::from("None")),
            code: ExceptionCode::Status(500),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }))
    );
}

#[tokio::test]
async fn disable_rejects_invalid_settings() {
    let metadata = json(r#"{"callback_settings": {"success_callback": "langsmith"}}"#);
    let error = disable_callbacks(&metadata, &cipher()).unwrap_err();
    assert_eq!(
        error.failure(),
        TeamLoggingFailure::Proxy(ProxyException::new(ProxyExceptionInit {
            message: format!("Internal Server Error, {error}"),
            error_type: String::from("internal_server_error"),
            param: Some(String::from("None")),
            code: ExceptionCode::Status(500),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }))
    );
}
