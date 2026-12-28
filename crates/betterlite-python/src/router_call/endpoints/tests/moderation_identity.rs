use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::moderation_response::ModerationResponse;
use futures_util::future::join;
use std::future::ready;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::timeout;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Challenge {
    Accept,
    Timeout,
    RefreshTimeout,
    Connect,
    Expired,
}

struct IdentityExchange {
    exchanges: AtomicUsize,
    challenge: Challenge,
}

impl IdentityExchange {
    fn check_exchange(request: OutboundRequest) {
        assert_eq!(request.url.as_str(), "https://auth.openai.com/oauth/token");
        assert_eq!(request.deadline, Duration::from_secs(10));
        let RequestBody::Json(body) = request.body else {
            panic!("expected the token exchange JSON");
        };
        let fields = arguments(&String::from_utf8(body).unwrap());
        assert_eq!(
            fields.get("subject_token"),
            Some(&Json::Text("mounted".to_owned()))
        );
        assert_eq!(
            fields.get("identity_provider_id"),
            Some(&Json::Text("provider".to_owned()))
        );
        assert_eq!(
            fields.get("service_account_id"),
            Some(&Json::Text("account".to_owned()))
        );
    }
}
impl WorkloadIdentityTransport for IdentityExchange {
    fn send_buffered(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        Self::check_exchange(request);
        let count = self.exchanges.fetch_add(1, Ordering::SeqCst);
        if matches!(
            (count, self.challenge),
            (0, Challenge::Timeout | Challenge::Connect) | (1, Challenge::RefreshTimeout)
        ) {
            let client = outbound_client(&BTreeMap::new()).unwrap();
            let cause = client.client.get("://").build().unwrap_err();
            return ready(Err(if self.challenge == Challenge::Connect {
                TransportError::Connect(cause)
            } else {
                TransportError::Deadline(cause)
            }));
        }
        ready(Ok(UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: match count {
                0 if self.challenge == Challenge::Expired => {
                    br#"{"access_token":"expired","expires_in":0}"#.to_vec()
                }
                0 => br#"{"access_token":"exchanged","expires_in":3600}"#.to_vec(),
                _ => br#"{"access_token":"refreshed","expires_in":3600}"#.to_vec(),
            },
        }))
    }
}

struct IdentityCase {
    calls: Calls<IdentityExchange>,
    exchange: Arc<IdentityExchange>,
    deployment: ChatDeployment,
    request: ModerationRequest,
    waits: RetryWaits,
    server: Serving<Vec<SentRequest>>,
}
impl IdentityCase {
    fn new(config: &str, challenge: Challenge, base: Option<&str>, answers: Vec<Vec<u8>>) -> Self {
        let exchange = Arc::new(IdentityExchange {
            exchanges: AtomicUsize::new(0),
            challenge,
        });
        let tools = NativeToolCalls::new().unwrap();
        let state = SessionState::build(config, tools.cache).unwrap();
        let deployment = TextSession::build(config)
            .unwrap()
            .moderation_deployment("omni-moderation-latest", None, base.map(str::to_owned))
            .unwrap();
        Self {
            calls: Calls(
                Arc::new(state),
                Arc::new(EndpointClock),
                Arc::clone(&exchange),
                Mutex::default(),
            ),
            exchange,
            deployment,
            request: ModerationRequest::parse(br#"{"input":"hi"}"#).unwrap(),
            waits: RetryWaits(Mutex::default()),
            server: serve_each(answers).unwrap(),
        }
    }

    async fn send(&self) -> Result<ModerationResponse, GenericError> {
        let auth = self
            .calls
            .identity(&self.deployment)
            .map_err(|error| plain_error(&error.to_string()))?;
        // Resolve credentials against the configured host before sending fake credentials to the fixture.
        let mut local = self.deployment.clone();
        local.api_base = format!("http://{}/v1", self.server.address);
        model_free(
            &self.calls,
            &local,
            &self.request,
            &self.waits,
            auth.as_ref(),
        )
        .await
    }
}

fn identity_settings(
    path: &str,
    key: Option<&str>,
    retries: usize,
    settings: &[(&str, &str)],
) -> String {
    let budget = retries.to_string();
    let mut env = BTreeMap::from([
        ("DEFAULT_MAX_RETRIES", budget.as_str()),
        ("OPENAI_IDENTITY_PROVIDER_ID", "provider"),
        ("OPENAI_SERVICE_ACCOUNT_ID", "account"),
        ("OPENAI_IDENTITY_TOKEN_FILE", path),
    ]);
    env.extend(settings.iter().copied());
    if let Some(value) = key {
        env.insert("OPENAI_API_KEY", value);
    }
    serde_json::to_string(&BTreeMap::from([("environment", env)])).unwrap()
}

#[rstest]
#[case::identity(None, None, Some("Bearer exchanged"), 1)]
#[case::whitespace_key(Some("   "), None, Some("Bearer exchanged"), 1)]
#[case::static_key(Some("sk-test"), None, Some("Bearer sk-test"), 0)]
#[case::untrusted(None, Some("https://openai.example/v1"), None, 0)]
#[case::insecure(None, Some("http://api.openai.com/v1"), None, 0)]
fn endpoint_moderation_identity(
    #[case] key: Option<&str>,
    #[case] base: Option<&str>,
    #[case] expected: Option<&str>,
    #[case] exchanges: usize,
) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("token");
    fs::write(&path, "mounted\n").unwrap();
    let config = identity_settings(path.to_str().unwrap(), key, 0, &[]);
    let count = if expected.is_some() { 2_usize } else { 0_usize };
    let answers = vec![reply("200 OK", &[], MODERATION); count];
    let case = IdentityCase::new(&config, Challenge::Accept, base, answers);
    if let Some(value) = expected {
        get_runtime().block_on(case.send()).unwrap();
        get_runtime().block_on(case.send()).unwrap();
        let requests = case.server.finish().unwrap();
        assert_eq!(requests.len(), 2);
        let auth = format!("authorization: {value}");
        assert!(requests.iter().all(|sent| sent.head.contains(&auth)));
    } else {
        let Err(error) = get_runtime().block_on(case.send()) else {
            panic!("unexpected workload authentication")
        };
        let payload = super::NativeErrorPayload::from_sdk_error(&error);
        assert_eq!(payload.status_code, Some(401));
        assert!(case.server.finish().unwrap().is_empty());
    }
    assert_eq!(case.exchange.exchanges.load(Ordering::SeqCst), exchanges);
}

#[test]
fn endpoint_shared_refresh() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("token");
    fs::write(&path, "mounted").unwrap();
    let config = identity_settings(path.to_str().unwrap(), None, 0, &[]);
    let answers = vec![reply("200 OK", &[], MODERATION); 2];
    let case = IdentityCase::new(&config, Challenge::Expired, None, answers);
    let identity = case.calls.identity(&case.deployment).unwrap().unwrap();
    let first = case.calls.auth(&identity, None);
    let second = case.calls.auth(&identity, None);
    assert!(Arc::ptr_eq(&first, &second));
    assert!(matches!(
        get_runtime().block_on(first.get_token()),
        Err(IdentityError::TokenUnusable)
    ));
    let replacement = case.calls.auth(&identity, Some(&first));
    let concurrent = case.calls.auth(&identity, Some(&second));
    assert!(!Arc::ptr_eq(&first, &replacement));
    assert!(Arc::ptr_eq(&replacement, &concurrent));
    let (left, right) = get_runtime().block_on(async {
        timeout(Duration::from_secs(5), join(case.send(), case.send()))
            .await
            .unwrap()
    });
    left.unwrap();
    right.unwrap();
    let requests = case.server.finish().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|sent| sent.head.contains("authorization: Bearer refreshed"))
    );
    assert_eq!(case.exchange.exchanges.load(Ordering::SeqCst), 2);
    assert!(case.waits.0.lock().unwrap().is_empty());
}

#[rstest]
#[case::workload(None, None, &["Bearer exchanged"])]
#[case::override_header(Some("Authorization: Bearer configured"), None, &["Bearer configured"])]
#[case::variant(Some("authorization: Custom"), None, &["Bearer workload-identity-auth", "Custom"])]
#[case::basic(None, Some("https://u:p@api.openai.com/v1"), &["Basic dTpw"])]
#[case::basic_override(Some("Authorization: Custom"), Some("https://u:p@api.openai.com/v1"), &["Basic dTpw"])]
fn endpoint_identity_retry(
    #[case] custom: Option<&str>,
    #[case] base: Option<&str>,
    #[case] expected: &[&str],
) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("token");
    if custom.is_none() {
        fs::write(&path, "mounted").unwrap();
    }
    let settings = [("OPENAI_CUSTOM_HEADERS", custom.unwrap_or_default())];
    let config = identity_settings(path.to_str().unwrap(), None, 1, &settings);
    let mut answers = vec![
        reply("429 Rate Limited", &[("retry-after-ms", "1")], "{}"),
        reply("401 Unauthorized", &[], "{}"),
    ];
    if custom.is_none() {
        answers.push(reply("401 Unauthorized", &[], "{}"));
    }
    let case = IdentityCase::new(&config, Challenge::Accept, base, answers);
    let Err(error) = get_runtime().block_on(case.send()) else {
        panic!("expected authentication failure")
    };
    assert_eq!(
        super::NativeErrorPayload::from_sdk_error(&error).status_code,
        Some(401)
    );
    let requests = case.server.finish().unwrap();
    let (initial, replay) = requests.split_at(2);
    assert!(initial.iter().all(|sent| {
        sent.head
            .lines()
            .filter_map(|line| line.strip_prefix("authorization: "))
            .eq(expected.iter().copied())
    }));
    let exchanges = case.exchange.exchanges.load(Ordering::SeqCst);
    assert_replay(replay, custom, base, exchanges);
}

fn assert_replay(
    replay: &[SentRequest],
    custom: Option<&str>,
    base: Option<&str>,
    exchanges: usize,
) {
    if custom.is_none() {
        let [last] = replay else {
            panic!("expected exactly one authentication replay")
        };
        let value = if base.is_some() {
            "Basic dTpw"
        } else {
            "Bearer refreshed"
        };
        assert!(last.head.contains(&format!("authorization: {value}")));
        assert!(last.head.contains("x-stainless-retry-count: 1"));
        assert_eq!(exchanges, 2);
    } else {
        assert!(replay.is_empty());
        assert_eq!(exchanges, 0);
    }
}

#[test]
fn endpoint_identity_replay() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("token");
    fs::write(&path, "mounted").unwrap();
    let custom = [("OPENAI_CUSTOM_HEADERS", "Content-Type: multipart/form-data")];
    let config = identity_settings(path.to_str().unwrap(), None, 0, &custom);
    let answers = vec![
        reply("401 Unauthorized", &[("x-should-retry", "false")], "{}"),
        reply("200 OK", &[], MODERATION),
        reply("200 OK", &[], MODERATION),
    ];
    let case = IdentityCase::new(&config, Challenge::Accept, None, answers);
    get_runtime().block_on(case.send()).unwrap();
    get_runtime().block_on(case.send()).unwrap();
    let requests = case.server.finish().unwrap();
    let [first, replay, later] = requests.as_slice() else {
        panic!("expected one replay and one subsequent call")
    };
    assert!(first.head.contains("authorization: Bearer exchanged"));
    assert!(replay.head.contains("authorization: Bearer refreshed"));
    assert!(later.head.contains("authorization: Bearer refreshed"));
    assert_multipart_replay(first, replay, later);
    assert!(
        requests
            .iter()
            .all(|sent| sent.head.contains("x-stainless-retry-count: 0"))
    );
    assert_eq!(case.exchange.exchanges.load(Ordering::SeqCst), 2);
    assert!(case.waits.0.lock().unwrap().is_empty());
}

fn assert_multipart_replay(first: &SentRequest, replay: &SentRequest, later: &SentRequest) {
    assert_eq!(replay.body, first.body);
    let prefix = "content-type: multipart/form-data; boundary=";
    let boundary = first
        .head
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap();
    assert!(!boundary.is_empty());
    assert!(
        replay
            .head
            .lines()
            .any(|line| line == format!("{prefix}{boundary}"))
    );
    assert!(first.body.ends_with(&format!("\r\n--{boundary}--\r\n")));
    assert!(later.head.lines().any(|line| {
        line.strip_prefix(prefix)
            .is_some_and(|next| !next.is_empty() && next != boundary)
    }));
}

#[rstest]
#[case::provider_only("api.openai.com", false)]
#[case::subdomains_only("api.openai.com,.auth.openai.com", false)]
#[case::exact_host("api.openai.com,auth.openai.com", true)]
fn endpoint_exchange_proxy(#[case] exclusions: &str, #[case] bypass: bool) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("token");
    fs::write(&path, "mounted").unwrap();
    let proxy = [
        ("NO_PROXY", exclusions),
        ("HTTPS_PROXY", "socks5://127.0.0.1:1"),
    ];
    let config = identity_settings(path.to_str().unwrap(), None, 0, &proxy);
    let expected = usize::from(bypass);
    let answers = vec![reply("200 OK", &[], MODERATION); expected];
    let case = IdentityCase::new(&config, Challenge::Accept, None, answers);
    assert!(
        case.calls
            .0
            .client
            .policy
            .route(&case.deployment.endpoint)
            .is_none()
    );
    let result = get_runtime().block_on(case.send());
    if bypass {
        result.unwrap();
    } else {
        let Err(error) = result else {
            panic!("unsupported token exchange proxy was ignored")
        };
        assert!(error.to_string().contains("proxy"));
    }
    assert_eq!(case.exchange.exchanges.load(Ordering::SeqCst), expected);
    assert_eq!(case.server.finish().unwrap().len(), expected);
}

#[test]
fn endpoint_exchange_tunnel() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("token");
    fs::write(&path, "mounted").unwrap();
    let proxy = serve(reply("403 Forbidden", &[], ""), Duration::ZERO).unwrap();
    let address = format!("http://{}", proxy.address);
    let settings = [
        ("OPENAI_BASE_URL", "https://api.openai.com/v1"),
        ("OPENAI_API_KEY", "   "),
        ("OPENAI_IDENTITY_PROVIDER_ID", "provider"),
        ("OPENAI_SERVICE_ACCOUNT_ID", "account"),
        ("OPENAI_IDENTITY_TOKEN_FILE", path.to_str().unwrap()),
        ("DEFAULT_MAX_RETRIES", "0"),
        ("NO_PROXY", "api.openai.com,.auth.openai.com"),
        ("HTTPS_PROXY", address.as_str()),
    ];
    let Err(error) = send_moderation(proxy.address, &settings) else {
        panic!("the exchange proxy rejected the tunnel")
    };
    let tunnel = proxy.finish().unwrap();
    assert_eq!(tunnel.line, "CONNECT auth.openai.com:443 HTTP/1.1");
    assert!(!tunnel.head.contains("mounted"));
    let payload = super::NativeErrorPayload::from_sdk_error(&error);
    assert_eq!(payload.kind, "APIConnectionError");
    assert_eq!(payload.message, "https://api.openai.com/v1/moderations");
}

#[rstest]
#[case::timeout(Challenge::Timeout, 0, "Timeout")]
#[case::connection(Challenge::Connect, 0, "APIConnectionError")]
#[case::retry(Challenge::Timeout, 1, "")]
#[case::expired(Challenge::Expired, 0, "APIConnectionError")]
#[case::expired_retry(Challenge::Expired, 1, "")]
#[case::refresh_timeout(Challenge::RefreshTimeout, 0, "Timeout")]
#[case::refresh_retry(Challenge::RefreshTimeout, 1, "")]
fn endpoint_refresh_failure(
    #[case] challenge: Challenge,
    #[case] retries: usize,
    #[case] kind: &str,
) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("token");
    fs::write(&path, "mounted").unwrap();
    let config = identity_settings(path.to_str().unwrap(), None, retries, &[]);
    let refresh = usize::from(challenge == Challenge::RefreshTimeout);
    let mut answers = vec![reply("401 Unauthorized", &[], "{}"); refresh];
    answers.extend(vec![reply("200 OK", &[], MODERATION); retries]);
    let case = IdentityCase::new(&config, challenge, None, answers);
    *case.calls.0.executor.random.lock().unwrap() = StdRng::seed_from_u64(41_u64);
    let url = format!("http://{}/v1/moderations", case.server.address);
    let result = get_runtime().block_on(case.send());
    assert_eq!(
        case.exchange.exchanges.load(Ordering::SeqCst),
        retries.saturating_add(1).saturating_add(refresh)
    );
    let requests = case.server.finish().unwrap();
    assert_eq!(requests.len(), retries.saturating_add(refresh));
    let delays = case.waits.0.lock().unwrap();
    assert_eq!(delays.len(), retries);
    if retries == 0 {
        let Err(error) = result else {
            panic!("expected an exchange failure")
        };
        let payload = super::NativeErrorPayload::from_sdk_error(&error);
        assert_eq!(payload.kind, kind);
        assert_eq!(payload.message, url);
        assert!(payload.response_headers.is_none());
    } else {
        result.unwrap();
        let sent = requests.last().unwrap();
        assert!(sent.head.contains("authorization: Bearer refreshed"));
        assert!(sent.head.contains("x-stainless-retry-count: 1"));
        let range = Duration::from_millis(375)..Duration::from_millis(500);
        assert!(delays.iter().all(|delay| range.contains(delay)));
    }
}
