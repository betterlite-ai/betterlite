use super::provider::media::client::Transport;
use betterlite_config::proxy::bypass::resolve_httpx;
use futures_util::future::join;
use std::future::ready;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;
use tokio::time::timeout;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Challenge {
    Accept,
    Refresh,
    Reject,
    Timeout,
    Connect,
    Expired,
}

struct IdentityExchange {
    exchanges: Mutex<usize>,
    sends: Mutex<Vec<String>>,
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

    fn moderation(&self, headers: &HeaderMap) -> UpstreamResponse {
        let count = headers.get("x-stainless-retry-count").unwrap();
        let retried = self.challenge == Challenge::Expired || *self.exchanges.lock().unwrap() == 3;
        assert_eq!(count, if retried { "1" } else { "0" });
        let auth = headers
            .get_all("authorization")
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect::<Vec<_>>()
            .join(", ");
        let mut sends = self.sends.lock().unwrap();
        let denied = self.challenge == Challenge::Reject
            || (self.challenge != Challenge::Accept
                && sends.is_empty()
                && matches!(auth.as_str(), "Bearer exchanged" | "Basic dTpw"));
        sends.push(auth);
        assert!(sends.len() <= 2);
        UpstreamResponse {
            status: if denied { 401 } else { 200 },
            headers: HeaderMap::new(),
            body: if denied {
                b"{}".to_vec()
            } else {
                MODERATION.as_bytes().to_vec()
            },
        }
    }
}

impl Transport for IdentityExchange {
    fn post(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        assert_eq!(
            request.url.as_str(),
            "https://api.openai.com/v1/moderations"
        );
        ready(Ok(self.moderation(&request.headers)))
    }
}

impl WorkloadIdentityTransport for IdentityExchange {
    fn send_buffered(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        Self::check_exchange(request);
        let mut count = self.exchanges.lock().unwrap();
        *count = count.saturating_add(1);
        if *count == 2 && matches!(self.challenge, Challenge::Timeout | Challenge::Connect) {
            let client = outbound_client(&BTreeMap::new()).unwrap();
            let cause = client.client.get("://").build().unwrap_err();
            return ready(Err(if self.challenge == Challenge::Timeout {
                TransportError::Deadline(cause)
            } else {
                TransportError::Connect(cause)
            }));
        }
        ready(Ok(UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: match *count {
                1 if self.challenge == Challenge::Expired => {
                    br#"{"access_token":"expired","expires_in":0}"#.to_vec()
                }
                1 => br#"{"access_token":"exchanged","expires_in":3600}"#.to_vec(),
                _ => br#"{"access_token":"refreshed","expires_in":3600}"#.to_vec(),
            },
        }))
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
    let client = identity_client(&config, None, Challenge::Accept);
    let deployment = TextSession::build(&config)
        .unwrap()
        .moderation_deployment("omni-moderation-latest", None, base.map(str::to_owned))
        .unwrap();
    let request = ModerationRequest::parse(br#"{"input":"hi"}"#).unwrap();
    let waits = RetryWaits(Mutex::default());
    let run = || get_runtime().block_on(model_free(&client, &deployment, &request, &waits));
    if let Some(value) = expected {
        run().unwrap();
        run().unwrap();
        assert_eq!(
            client.transport.sends.lock().unwrap().as_slice(),
            [value, value]
        );
    } else {
        let Err(error) = run() else {
            panic!("unexpected workload authentication")
        };
        assert_eq!(
            super::NativeErrorPayload::from_sdk_error(&error).status_code,
            Some(401)
        );
    }
    assert_eq!(*client.transport.exchanges.lock().unwrap(), exchanges);
}

fn identity_client(
    config: &str,
    custom: Option<&str>,
    challenge: Challenge,
) -> Client<IdentityExchange> {
    let exchange = IdentityExchange {
        exchanges: Mutex::default(),
        sends: Mutex::default(),
        challenge,
    };
    workload_client(config, custom, Arc::new(exchange))
}

fn workload_client<T>(config: &str, custom: Option<&str>, exchange: Arc<T>) -> Client<T> {
    let mut state = SessionState::build(config, NativeToolCalls::new().unwrap().cache).unwrap();
    if let Some(value) = custom {
        state
            .environment
            .insert("OPENAI_CUSTOM_HEADERS".to_owned(), value.to_owned());
    }
    Client {
        exchange_policy: Arc::new(resolve_httpx(&state.environment)),
        exchange: Arc::clone(&exchange),
        state: Arc::new(state),
        clock: Arc::new(EndpointClock),
        transport: exchange,
        cached: Mutex::default(),
    }
}

#[derive(Default)]
struct ConcurrentExchange {
    exchanges: AtomicUsize,
    sends: AtomicUsize,
    both_sent: Notify,
    refreshing: Notify,
    release: Notify,
}

impl WorkloadIdentityTransport for ConcurrentExchange {
    async fn send_buffered(
        &self,
        request: OutboundRequest,
    ) -> Result<UpstreamResponse, TransportError> {
        IdentityExchange::check_exchange(request);
        let count = self.exchanges.fetch_add(1, Ordering::SeqCst);
        if count == 1 {
            self.refreshing.notify_one();
            self.release.notified().await;
        }
        Ok(UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: format!(r#"{{"access_token":"token-{count}","expires_in":3600}}"#).into_bytes(),
        })
    }
}

impl Transport for ConcurrentExchange {
    async fn post(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        let sent = self.sends.fetch_add(1, Ordering::SeqCst);
        let expected = if sent < 2 {
            "Bearer token-0"
        } else {
            "Bearer token-1"
        };
        assert!(
            request
                .headers
                .get("authorization")
                .is_some_and(|value| value == expected)
        );
        if sent == 0 {
            self.both_sent.notified().await;
        }
        if sent == 1 {
            self.both_sent.notify_one();
            // Return the second 401 while the first caller is awaiting a replacement token.
            self.refreshing.notified().await;
            self.release.notify_one();
        }
        Ok(UpstreamResponse {
            status: if sent < 2 { 401 } else { 200 },
            headers: HeaderMap::new(),
            body: MODERATION.as_bytes().to_vec(),
        })
    }
}

#[test]
fn endpoint_shared_refresh() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("token");
    fs::write(&path, "mounted").unwrap();
    let config = identity_settings(path.to_str().unwrap(), None, 0, &[]);
    let client = workload_client(&config, None, Arc::new(ConcurrentExchange::default()));
    let deployment = TextSession::build(&config)
        .unwrap()
        .moderation_deployment("omni-moderation-latest", None, None)
        .unwrap();
    let request = ModerationRequest::parse(br#"{"input":"hi"}"#).unwrap();
    let waits = RetryWaits(Mutex::default());
    let call = || model_free(&client, &deployment, &request, &waits);
    let (first, second) = get_runtime().block_on(async {
        timeout(Duration::from_secs(5), join(call(), call()))
            .await
            .unwrap()
    });
    first.unwrap();
    second.unwrap();
    assert_eq!(client.transport.exchanges.load(Ordering::SeqCst), 2);
    assert_eq!(client.transport.sends.load(Ordering::SeqCst), 4);
    assert!(waits.0.lock().unwrap().is_empty());
}

#[rstest]
#[case::refresh(None, Challenge::Refresh, None, &["Bearer exchanged", "Bearer refreshed"])]
#[case::exhausted(None, Challenge::Reject, None, &["Bearer exchanged", "Bearer refreshed"])]
#[case::override_header(Some("Authorization: Bearer configured"), Challenge::Refresh, None, &["Bearer configured"])]
#[case::override_rejected(Some("Authorization: Bearer configured"), Challenge::Reject, None, &["Bearer configured"])]
#[case::variant(Some("authorization: Custom"), Challenge::Accept, None, &["Bearer workload-identity-auth, Custom"])]
#[case::basic(None, Challenge::Refresh, Some("https://u:p@api.openai.com/v1"), &["Basic dTpw", "Basic dTpw"])]
#[case::basic_override(Some("Authorization: Custom"), Challenge::Accept, Some("https://u:p@api.openai.com/v1"), &["Basic dTpw"])]
fn endpoint_identity_retry(
    #[case] custom: Option<&str>,
    #[case] challenge: Challenge,
    #[case] base: Option<&str>,
    #[case] expected: &[&str],
) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("token");
    let config = identity_settings(path.to_str().unwrap(), None, 0, &[]);
    if custom.is_none() {
        fs::write(&path, "mounted").unwrap();
    }
    let client = identity_client(&config, custom, challenge);
    let deployment = TextSession::build(&config)
        .unwrap()
        .moderation_deployment("omni-moderation-latest", None, base.map(str::to_owned))
        .unwrap();
    let request = ModerationRequest::parse(br#"{"input":"hi"}"#).unwrap();
    let waits = RetryWaits(Mutex::default());
    let result = get_runtime().block_on(model_free(&client, &deployment, &request, &waits));
    if challenge == Challenge::Reject {
        let Err(error) = result else {
            panic!("expected authentication failure")
        };
        assert_eq!(
            super::NativeErrorPayload::from_sdk_error(&error).status_code,
            Some(401)
        );
    } else {
        result.unwrap();
    }
    assert!(waits.0.lock().unwrap().is_empty());
    let exchange = &client.transport;
    let sends = exchange.sends.lock().unwrap();
    assert_eq!(sends.as_slice(), expected);
    assert_eq!(
        *exchange.exchanges.lock().unwrap(),
        if custom.is_some() { 0 } else { 2 }
    );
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
    let client = identity_client(&config, None, Challenge::Accept);
    let deployment = TextSession::build(&config)
        .unwrap()
        .moderation_deployment("omni-moderation-latest", None, None)
        .unwrap();
    assert!(
        client
            .state
            .client
            .policy
            .route(&deployment.endpoint)
            .is_none()
    );
    let request = ModerationRequest::parse(br#"{"input":"hi"}"#).unwrap();
    let waits = RetryWaits(Mutex::default());
    let result = get_runtime().block_on(model_free(&client, &deployment, &request, &waits));
    if bypass {
        result.unwrap();
    } else {
        let Err(error) = result else {
            panic!("unsupported token exchange proxy was ignored")
        };
        assert!(error.to_string().contains("proxy"));
    }
    let expected = usize::from(bypass);
    assert_eq!(*client.transport.exchanges.lock().unwrap(), expected);
    assert_eq!(client.transport.sends.lock().unwrap().len(), expected);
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
#[case::timeout(Challenge::Timeout, 0, "Timeout", &["Bearer exchanged"])]
#[case::connection(Challenge::Connect, 0, "APIConnectionError", &["Bearer exchanged"])]
#[case::retry(Challenge::Timeout, 1, "", &["Bearer exchanged", "Bearer refreshed"])]
#[case::expired(Challenge::Expired, 0, "APIConnectionError", &[])]
#[case::expired_retry(Challenge::Expired, 1, "", &["Bearer refreshed"])]
fn endpoint_refresh_failure(
    #[case] challenge: Challenge,
    #[case] retries: usize,
    #[case] kind: &str,
    #[case] expected: &[&str],
) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("token");
    fs::write(&path, "mounted").unwrap();
    let config = identity_settings(path.to_str().unwrap(), None, retries, &[]);
    let client = identity_client(&config, None, challenge);
    let deployment = TextSession::build(&config)
        .unwrap()
        .moderation_deployment("omni-moderation-latest", None, None)
        .unwrap();
    let request = ModerationRequest::parse(br#"{"input":"hi"}"#).unwrap();
    let waits = RetryWaits(Mutex::default());
    *client.state.executor.random.lock().unwrap() = StdRng::seed_from_u64(41_u64);
    let result = get_runtime().block_on(model_free(&client, &deployment, &request, &waits));
    let exchanges = *client.exchange.exchanges.lock().unwrap();
    let initial = if challenge == Challenge::Expired {
        1_usize
    } else {
        2_usize
    };
    assert_eq!(exchanges, initial.saturating_add(retries));
    assert_eq!(client.transport.sends.lock().unwrap().as_slice(), expected);
    let delays = waits.0.lock().unwrap();
    assert_eq!(delays.len(), retries);
    if retries == 0 {
        let Err(error) = result else {
            panic!("expected an exchange failure")
        };
        let payload = super::NativeErrorPayload::from_sdk_error(&error);
        assert_eq!(payload.kind, kind);
        assert_eq!(payload.message, "https://api.openai.com/v1/moderations");
        assert!(payload.response_headers.is_none());
    } else {
        result.unwrap();
        let range = Duration::from_millis(375)..Duration::from_millis(500);
        assert!(delays.iter().all(|delay| range.contains(delay)));
    }
}
