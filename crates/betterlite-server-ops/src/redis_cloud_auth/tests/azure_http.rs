use std::collections::VecDeque;
use std::future::{Ready, ready};
use std::mem;

use betterlite_azure::azure_username_password::UsernamePasswordError;
use betterlite_azure::azure_username_password::token::PasswordTokenError;
use betterlite_azure::azure_username_password::transport::{
    GrantReply, ReplyError, retry_delay, retry_post,
};
use betterlite_http::proxy::UpstreamResponse;
use rstest::rstest;

use super::azure_http::retry_date;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SeenHttp {
    method: String,
    uri: String,
    headers: Vec<(String, String)>,
    body: String,
}

#[derive(Clone)]
struct HttpState {
    seen: Arc<Mutex<Vec<SeenHttp>>>,
    replies: Arc<Mutex<VecDeque<Response>>>,
}

struct HttpServer {
    base: String,
    seen: Arc<Mutex<Vec<SeenHttp>>>,
    _tasks: JoinSet<()>,
}

async fn record_http(
    State(state): State<HttpState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: String,
) -> Response {
    let mut recorded = Vec::with_capacity(headers.len());
    for (name, value) in &headers {
        recorded.push((name.as_str().to_owned(), value.to_str().unwrap().to_owned()));
    }
    state.seen.lock().unwrap().push(SeenHttp {
        method: method.as_str().to_owned(),
        uri: uri.to_string(),
        headers: recorded,
        body,
    });
    state.replies.lock().unwrap().pop_front().unwrap()
}

fn http_response(status: u16, body: &'static str, media: Option<&'static str>) -> Response {
    let code = StatusCode::from_u16(status).unwrap();
    let mut response = (code, body).into_response();
    if let Some(content_type) = media {
        response.headers_mut().insert(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static(content_type),
        );
    } else {
        response.headers_mut().remove("content-type");
    }
    response.headers_mut().insert(
        HeaderName::from_static("x-ms-error-code"),
        HeaderValue::from_static("denied"),
    );
    response
}

async fn http_server(
    status: u16,
    body: &'static str,
    content_type: Option<&'static str>,
) -> HttpServer {
    serve_replies(vec![http_response(status, body, content_type)]).await
}

async fn serve_replies(replies: Vec<Response>) -> HttpServer {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let state = HttpState {
        seen: Arc::clone(&seen),
        replies: Arc::new(Mutex::new(VecDeque::from(replies))),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let application = Router::new()
        .route("/{*path}", any(record_http))
        .with_state(state);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, application).await.unwrap();
    });
    HttpServer {
        base,
        seen,
        _tasks: tasks,
    }
}

fn http_transport() -> AzureHttp {
    AzureHttp {
        runtime: Handle::current(),
        client: proxied_client(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http_the_client_secret_transport_posts_the_form() {
    let server = http_server(200, r#"{"access_token":"wire-token"}"#, None).await;
    let transport = http_transport();
    let url = format!("{}/tenant/oauth2/v2.0/token", server.base);
    let reply = run_blocking(move || {
        ClientSecretTransport::send(
            &transport,
            &HttpRequest {
                method: HttpMethod::Post,
                url,
                query: vec![("client_info".to_owned(), "1".to_owned())],
                headers: vec![("x-client-request-id".to_owned(), "request-1".to_owned())],
                form: vec![("grant_type".to_owned(), "client_credentials".to_owned())],
            },
        )
    })
    .await
    .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(
        reply.body.expose_secret(),
        r#"{"access_token":"wire-token"}"#
    );
    let seen = server.seen.lock().unwrap().clone();
    let request = &seen[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.uri, "/tenant/oauth2/v2.0/token?client_info=1");
    assert!(request.body.contains("grant_type=client_credentials"));
    assert!(
        request
            .headers
            .contains(&("x-client-request-id".to_owned(), "request-1".to_owned()))
    );
    assert!(request.headers.contains(&(
        "content-type".to_owned(),
        "application/x-www-form-urlencoded".to_owned()
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http_authority_discovery_sends_no_body() {
    let server = http_server(200, "{}", None).await;
    let transport = http_transport();
    let url = format!(
        "{}/tenant/v2.0/.well-known/openid-configuration",
        server.base
    );
    let reply = run_blocking(move || {
        ClientSecretTransport::send(
            &transport,
            &HttpRequest {
                method: HttpMethod::Get,
                url,
                query: Vec::new(),
                headers: Vec::new(),
                form: Vec::new(),
            },
        )
    })
    .await
    .unwrap();
    assert_eq!(reply.status, 200);
    let seen = server.seen.lock().unwrap().clone();
    assert_eq!(seen[0].method, "GET");
    assert!(seen[0].body.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http_the_password_transport_posts_the_form() {
    let server = http_server(200, "{}", None).await;
    let transport = http_transport();
    let url = format!("{}/tenant/oauth2/v2.0/token", server.base);
    let reply = run_blocking(move || {
        PasswordTransport::send(
            &transport,
            &PasswordRequest {
                method: HttpMethod::Post,
                url,
                query: Vec::new(),
                headers: Vec::new(),
                form: vec![("username".to_owned(), "user@example.com".to_owned())],
            },
        )
    })
    .await
    .unwrap();
    assert_eq!(reply.status, 200);
    let seen = server.seen.lock().unwrap().clone();
    assert_eq!(seen[0].method, "POST");
    assert!(seen[0].body.contains("username=user%40example.com"));
}

const GRANT: &str = r#"{"access_token":"access","expires_in":900,"id_token_claims":{"aud":"client","sub":"subject","upn":"user","iss":"https://issuer/t"}}"#;

struct GrantClock;

impl TokenClock for GrantClock {
    fn now_unix_seconds(&self) -> i64 {
        1_700_000_000
    }
}

async fn post_password(server: &HttpServer) -> Result<GrantReply, UsernamePasswordError> {
    let transport = http_transport();
    let request = PasswordRequest {
        method: HttpMethod::Post,
        url: format!("{}/token", server.base),
        query: vec![("client_info".to_owned(), "1".to_owned())],
        headers: vec![("Accept".to_owned(), "application/json".to_owned())],
        form: vec![("grant_type".to_owned(), "password".to_owned())],
    };
    run_blocking(move || transport.send_grant(&request, &GrantClock)).await
}

async fn conflicting_content_types(first: &'static str) {
    let mut response = http_response(200, GRANT, Some(first));
    response.headers_mut().append(
        "content-type",
        HeaderValue::from_static("application/octet-stream"),
    );
    let server = serve_replies(vec![response]).await;
    let reply = post_password(&server).await.unwrap();
    let media = reply.content_type.as_deref();
    let combined = format!("{first}, application/octet-stream");
    assert_eq!(media, Some(combined.as_str()));
    let result = reply.decode("client", 0);
    assert!(matches!(
        result,
        Err(UsernamePasswordError::Authentication {
            status: 200,
            sdk_status: None,
            source: PasswordTokenError::RejectedReply {
                media_type,
                source: ReplyError::UnsupportedMediaType,
            },
        }) if media_type.as_deref() == media
    ));
}

async fn throttled_then_successful(delay: Option<&'static str>) {
    let mut throttled = http_response(429, "{}", Some("application/json"));
    if let Some(value) = delay {
        throttled
            .headers_mut()
            .insert("retry-after", HeaderValue::from_static(value));
    }
    let minimum = retry_delay(
        429,
        throttled.headers(),
        GrantClock.now_unix(),
        Duration::ZERO,
        retry_date,
    )
    .unwrap()
    .unwrap();
    let server = serve_replies(vec![
        throttled,
        http_response(200, GRANT, Some("application/json")),
    ])
    .await;
    let start = Instant::now();
    let reply = post_password(&server).await.unwrap();
    assert!(start.elapsed() >= minimum);
    assert_eq!(reply.status, 200);
    let token = reply.decode("client", 0).unwrap();
    assert_eq!(token.access_token.expose_secret(), "access");
    let seen = server.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].body, seen[1].body);
    assert_eq!(seen[1].method, "POST");
}

async fn retry_stops_on_oauth_rejection() {
    let server = serve_replies(vec![
        http_response(503, "unavailable", Some("text/plain")),
        http_response(
            403,
            r#"{"error":"invalid_grant"}"#,
            Some("application/json"),
        ),
    ])
    .await;
    let reply = post_password(&server).await.unwrap();
    let error = reply.decode("client", 0).unwrap_err();
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 403,
            sdk_status: Some(403),
            source: PasswordTokenError::OAuth { code: Some(code), .. },
        } if code == "invalid_grant"
    ));
    let seen = server.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].uri, seen[0].uri);
    assert_eq!(seen[1].body, seen[0].body);
}

async fn retry_exhaustion_preserves_last_reply() {
    let replies = [408, 500, 503, 504].map(|status| {
        let mut response = http_response(status, "unavailable", Some("text/plain"));
        response
            .headers_mut()
            .insert("x-ms-retry-after-ms", HeaderValue::from_static("1"));
        response
    });
    let server = serve_replies(Vec::from(replies)).await;
    let reply = post_password(&server).await.unwrap();
    assert_eq!(server.seen.lock().unwrap().len(), 4);
    assert_eq!(reply.status, 504);
    assert_eq!(reply.content_type.as_deref(), Some("text/plain"));
    assert_eq!(reply.body.expose_secret(), b"unavailable");
    assert!(matches!(
        reply.decode("client", 0),
        Err(UsernamePasswordError::Authentication {
            status: 504,
            sdk_status: None,
            source: PasswordTokenError::RejectedReply {
                media_type: Some(media),
                source: ReplyError::NonJson,
            },
        }) if media == "text/plain"
    ));
}

async fn retry_respects_deadline(delay: &'static str) {
    let mut response = http_response(403, "{}", None);
    response
        .headers_mut()
        .insert("retry-after", HeaderValue::from_static(delay));
    let server = serve_replies(vec![response]).await;
    let error = post_password(&server).await.unwrap_err();
    assert!(matches!(error, UsernamePasswordError::Transport { source }
        if source.kind() == io::ErrorKind::TimedOut));
    assert_eq!(server.seen.lock().unwrap().len(), 1);
}

async fn malformed_delay_stops_post(
    name: &'static str,
    first: &'static str,
    second: Option<&'static str>,
) {
    let mut response = http_response(429, "{}", Some("application/json"));
    response
        .headers_mut()
        .append(name, HeaderValue::from_static(first));
    if let Some(value) = second {
        response
            .headers_mut()
            .append(name, HeaderValue::from_static(value));
    }
    let server = serve_replies(vec![response, http_response(200, GRANT, None)]).await;
    let error = post_password(&server).await.unwrap_err();
    assert!(matches!(
        error,
        UsernamePasswordError::Authentication {
            status: 429,
            sdk_status: None,
            source: PasswordTokenError::RejectedReply {
                media_type: Some(media),
                source: ReplyError::RetryAfter,
            },
        } if media == "application/json"
    ));
    assert_eq!(server.seen.lock().unwrap().len(), 1);
}

async fn password_grant_reply(status: u16, media: Option<&'static str>) {
    let body = r#"{"error":"invalid_grant"}"#;
    let server = http_server(status, body, media).await;
    let reply = post_password(&server).await.unwrap();
    assert_eq!(reply.status, status);
    assert_eq!(reply.content_type.as_deref(), media);
    assert_eq!(reply.body.expose_secret(), body.as_bytes());
    assert!(!format!("{reply:?}").contains("invalid_grant"));
    let seen = server.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].uri, "/token?client_info=1");
    assert!(
        seen[0]
            .headers
            .contains(&("accept".to_owned(), "application/json".to_owned()))
    );
    assert_eq!(seen[0].body, "grant_type=password");
}

fn assert_retry_delay(raw: &[u8], expected: Option<Duration>) {
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", HeaderValue::from_bytes(raw).unwrap());
    let result = retry_delay(
        429,
        &headers,
        GrantClock.now_unix(),
        Duration::from_millis(1600),
        retry_date,
    );
    if let Some(delay) = expected {
        assert_eq!(result.unwrap(), Some(delay));
    } else {
        assert!(matches!(
            result,
            Err(UsernamePasswordError::Authentication {
                status: 429,
                sdk_status: None,
                source: PasswordTokenError::RejectedReply {
                    media_type: None,
                    source: ReplyError::RetryAfter,
                },
            })
        ));
    }
}

fn replays_grant_retry_corpus() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/azure_grant_retry");
    let mut replayed = 0_usize;
    fs::read_dir(root)
        .unwrap()
        .try_for_each(|entry| {
            let path = entry?.path();
            let name = path.file_name().unwrap().to_str().unwrap();
            let expected = match name {
                "date" | "eastern" => Some(Duration::from_secs(3)),
                "decimal" | "signed" => Some(Duration::from_millis(1250)),
                "fraction" => Some(Duration::from_millis(500)),
                "exponent" => Some(Duration::from_millis(100)),
                "precise" => Some(Duration::from_nanos(0x0020_0000_0000_0003)),
                "subnormal" => Some(Duration::ZERO),
                "underflow" | "negative_infinity" | "nan" => Some(Duration::from_millis(1600)),
                "maximum" | "overflow" | "infinity" | "huge_power" => Some(Duration::MAX),
                "joined" | "invalid" | "trailing_separator" | "double_separator"
                | "exponent_signs" | "leap_second" => None,
                other => panic!("unexpected retry header {other}"),
            };
            assert_retry_delay(&fs::read(path)?, expected);
            replayed = replayed.checked_add(1).unwrap();
            Ok::<(), io::Error>(())
        })
        .unwrap();
    assert!(replayed > 0_usize);
}

fn date_delay(raw: &str, seconds: Option<u64>) -> Ready<()> {
    assert_retry_delay(raw.as_bytes(), seconds.map(Duration::from_secs));
    ready(())
}

struct FractionalGrantClock;

impl TokenClock for FractionalGrantClock {
    fn now_unix_seconds(&self) -> i64 {
        1_700_000_000
    }

    fn now_unix(&self) -> Duration {
        Duration::from_millis(1_700_000_000_750)
    }
}

fn absolute_retry_before_deadline() -> Ready<()> {
    let mut headers = HeaderMap::new();
    headers.insert(
        "retry-after",
        HeaderValue::from_static("Tue, 14 Nov 2023 22:13:50 GMT"),
    );
    let waits = Mutex::new(Vec::new());
    let mut posts = 0_usize;
    let reply = retry_post(
        &FractionalGrantClock,
        retry_date,
        Duration::from_secs(30),
        &mut |_| {
            posts = posts.checked_add(1).unwrap();
            Ok(UpstreamResponse {
                status: if posts == 1 { 429 } else { 200 },
                headers: mem::take(&mut headers),
                body: GRANT.as_bytes().to_vec(),
            })
        },
        &|wait| waits.lock().unwrap().push(wait),
    )
    .unwrap();
    assert_eq!(posts, 2);
    assert_eq!(waits.into_inner().unwrap(), [Duration::from_millis(29_250)]);
    assert_eq!(reply.status, 200);
    ready(())
}

fn production_grant_clock() -> Ready<()> {
    let before = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    let now = ProductionClock.now_unix();
    let after = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    assert!((before..=after).contains(&now));
    assert!(TokenClock::now_unix_seconds(&ProductionClock) >= WALL_CLOCK_FLOOR);
    ready(())
}

#[rstest]
#[case::conflicting_content_types(conflicting_content_types("application/json"))]
#[case::throttled_then_successful(throttled_then_successful(None))]
#[case::retry_stops_on_oauth_rejection(retry_stops_on_oauth_rejection())]
#[case::retry_exhaustion_preserves_last_reply(retry_exhaustion_preserves_last_reply())]
#[case::deadline_seconds(retry_respects_deadline("31"))]
#[case::infinity(retry_respects_deadline("inf"))]
#[case::deadline_absolute(retry_respects_deadline("Tue, 14 Nov 2023 22:13:51 GMT"))]
#[case::invalid(malformed_delay_stops_post("retry-after", "abc", None))]
#[case::negative(throttled_then_successful(Some("-2")))]
#[case::nan(throttled_then_successful(Some("nan")))]
#[case::trailing_underscore(malformed_delay_stops_post("retry-after", "1_", None))]
#[case::double_underscore(malformed_delay_stops_post("retry-after", "0__1", None))]
#[case::mixed_signs(malformed_delay_stops_post("retry-after", "1e-+1", None))]
#[case::exponent(throttled_then_successful(Some("1e-1")))]
#[case::missing_integer(throttled_then_successful(Some(".5")))]
#[case::missing_fraction(throttled_then_successful(Some("1.")))]
#[case::extra_point(malformed_delay_stops_post("retry-after", "1.2.3", None))]
#[case::leap_second(malformed_delay_stops_post(
    "retry-after",
    "Sat, 31 Dec 2016 23:59:60 GMT",
    None
))]
#[case::numeric_zone(throttled_then_successful(Some("Sat, 31 Dec 2016 23:59:59 +0000")))]
#[case::seconds(malformed_delay_stops_post("retry-after", "1", Some("2")))]
#[case::milliseconds(malformed_delay_stops_post("retry-after-ms", "1", Some("2")))]
#[case::azure(malformed_delay_stops_post("x-ms-retry-after-ms", "1", Some("2")))]
#[case::binary(password_grant_reply(200, Some("application/octet-stream")))]
#[case::text(password_grant_reply(403, Some("text/plain; charset=utf-8")))]
#[case::json(password_grant_reply(400, Some("Application/Problem+Json")))]
#[case::absent(password_grant_reply(401, None))]
#[case::repeated_after_parameter(conflicting_content_types(
    r#"application/json; charset="utf-8""#
))]
#[case::signed_fraction(throttled_then_successful(Some("+1_0e-3")))]
#[case::tiny(throttled_then_successful(Some("1e-29")))]
#[case::leap_asctime(date_delay("Tue Nov 14 22:12:60 2023", None))]
#[case::invalid_day(date_delay("31 Feb 2024 22:13:23 GMT", None))]
#[case::invalid_zone(date_delay("14 Nov 2023 22:13:23 +2400", None))]
#[case::imf_fixdate(date_delay("Tue, 14 Nov 2023 22:13:23 GMT", Some(3)))]
#[case::offset(date_delay("14 Nov 2023 23:13:23 +0100", Some(3)))]
#[case::rfc850(date_delay("Tuesday, 14-Nov-23 22:13:23 GMT", Some(3)))]
#[case::asctime(date_delay("Tue Nov 14 22:13:23 2023", Some(3)))]
#[case::rfc850_offset(date_delay("Tuesday, 14-Nov-23 22:13:23 +0000", Some(3)))]
#[case::eastern(date_delay("Tuesday, 14-Nov-23 17:13:23 EST", Some(3)))]
#[case::colon_offset(date_delay("Tuesday, 14-Nov-23 23:13:23 +01:00", Some(3603)))]
#[case::last_offset(date_delay("14 Nov 2023 22:13:23 -2359", Some(86343)))]
#[case::replays_the_retry_corpus(async { replays_grant_retry_corpus() })]
#[case::invalid_year(date_delay("14 Nov 10000 22:13:23 GMT", None))]
#[case::hour_rollover(date_delay("14 Nov 2023 24:00:00 GMT", None))]
#[case::negative_offset_limit(date_delay("14 Nov 2023 22:13:23 -2400", None))]
#[case::underflow(throttled_then_successful(Some("1e-999")))]
#[case::overflow(retry_respects_deadline("1e999"))]
#[case::fractional_clock(absolute_retry_before_deadline())]
#[case::production_clock(production_grant_clock())]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http<Scenario>(#[case] scenario: Scenario)
where
    Scenario: Future<Output = ()> + Send,
{
    scenario.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http_the_imds_transport_returns_the_status_and_headers() {
    let server = http_server(403, r#"{"error":"denied"}"#, None).await;
    let transport = http_transport();
    let url = format!("{}/metadata/identity/oauth2/token", server.base);
    let reply = run_blocking(move || {
        ImdsTransport::get(
            &transport,
            &MetadataRequest {
                url,
                query: vec![("resource".to_owned(), "https://redis.azure.com/".to_owned())],
                headers: vec![("Metadata".to_owned(), SecretString::from("true"))],
                timeout: Duration::from_secs(2),
            },
        )
    })
    .await
    .unwrap();
    assert_eq!(reply.status, 403);
    assert_eq!(reply.body.expose_secret(), r#"{"error":"denied"}"#);
    assert!(
        reply
            .headers
            .contains(&("x-ms-error-code".to_owned(), "denied".to_owned()))
    );
    let seen = server.seen.lock().unwrap().clone();
    assert!(
        seen[0]
            .headers
            .contains(&("metadata".to_owned(), "true".to_owned()))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http_the_arc_transport_carries_its_secret_header() {
    let server = http_server(200, r#"{"access_token":"arc-token"}"#, None).await;
    let transport = http_transport();
    let url = format!("{}/metadata/identity/oauth2/token", server.base);
    let reply = run_blocking(move || {
        ArcTransport::get(
            &transport,
            &MetadataRequest {
                url,
                query: vec![
                    ("api-version".to_owned(), "2020-06-01".to_owned()),
                    ("resource".to_owned(), "r".to_owned()),
                ],
                headers: vec![(
                    "Authorization".to_owned(),
                    SecretString::from("Basic secret".to_owned()),
                )],
                timeout: Duration::from_secs(5),
            },
        )
    })
    .await
    .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(
        reply.body.expose_secret(),
        r#"{"access_token":"arc-token"}"#
    );
    let seen = server.seen.lock().unwrap().clone();
    assert_eq!(
        seen[0].uri,
        "/metadata/identity/oauth2/token?api-version=2020-06-01&resource=r"
    );
    assert!(
        seen[0]
            .headers
            .contains(&("authorization".to_owned(), "Basic secret".to_owned()))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http_the_hosted_transport_returns_the_content_type() {
    let server = http_server(
        200,
        r#"{"access_token":"hosted"}"#,
        Some("application/json"),
    )
    .await;
    let transport = http_transport();
    let url = format!("{}/msi/token", server.base);
    let reply = run_blocking(move || {
        HostedTransport::send(
            &transport,
            &HostedRequest {
                method: HttpMethod::Get,
                url,
                query: vec![("api-version".to_owned(), "2019-08-01".to_owned())],
                headers: vec![("secret", SecretString::from("value".to_owned()))],
                form: Vec::new(),
            },
        )
    })
    .await
    .unwrap();
    assert_eq!(reply.content_type.as_deref(), Some("application/json"));
    assert_eq!(reply.body.expose_secret(), r#"{"access_token":"hosted"}"#);
    let seen = server.seen.lock().unwrap().clone();
    assert!(
        seen[0]
            .headers
            .contains(&("secret".to_owned(), "value".to_owned()))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http_the_hosted_transport_rejects_a_non_success_status() {
    let server = http_server(500, "failure", None).await;
    let transport = http_transport();
    let url = format!("{}/msi/token", server.base);
    let error = run_blocking(move || {
        HostedTransport::send(
            &transport,
            &HostedRequest {
                method: HttpMethod::Get,
                url,
                query: Vec::new(),
                headers: Vec::new(),
                form: Vec::new(),
            },
        )
    })
    .await
    .unwrap_err();
    assert!(error.to_string().contains("500"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http_the_oidc_transport_posts_the_form() {
    let server = http_server(200, r#"{"access_token":"oidc"}"#, None).await;
    let transport = http_transport();
    let url = format!("{}/tenant/oauth2/v2.0/token", server.base);
    let reply = run_blocking(move || {
        OidcTransport::post_form(
            &transport,
            &url,
            &[(
                "client_assertion".to_owned(),
                SecretString::from("assertion".to_owned()),
            )],
        )
    })
    .await
    .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body.expose_secret(), r#"{"access_token":"oidc"}"#);
    let seen = server.seen.lock().unwrap().clone();
    assert!(seen[0].body.contains("client_assertion=assertion"));
}

async fn latin_one_header(State(name): State<HeaderName>) -> Response {
    let mut response = StatusCode::OK.into_response();
    response
        .headers_mut()
        .insert(name, HeaderValue::from_bytes(b"\xe9").unwrap());
    response
}

async fn latin_one_server(header: &'static str) -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let application = Router::new()
        .route("/{*path}", any(latin_one_header))
        .with_state(HeaderName::from_static(header));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, application).await.unwrap();
    });
    (base, tasks)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http_a_repeated_request_header_keeps_every_value() {
    let server = http_server(200, "{}", None).await;
    let transport = http_transport();
    let url = format!("{}/metadata/identity/oauth2/token", server.base);
    run_blocking(move || {
        ImdsTransport::get(
            &transport,
            &MetadataRequest {
                url,
                query: Vec::new(),
                headers: vec![
                    ("x-forwarded".to_owned(), SecretString::from("first")),
                    ("x-forwarded".to_owned(), SecretString::from("second")),
                ],
                timeout: Duration::from_secs(2),
            },
        )
    })
    .await
    .unwrap();
    let seen = server.seen.lock().unwrap().clone();
    assert!(
        seen[0]
            .headers
            .contains(&("x-forwarded".to_owned(), "first".to_owned()))
    );
    assert!(
        seen[0]
            .headers
            .contains(&("x-forwarded".to_owned(), "second".to_owned()))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http_a_response_header_outside_ascii_is_read_as_latin_1() {
    let (base, _tasks) = latin_one_server("x-note").await;
    let transport = http_transport();
    let url = format!("{base}/metadata/identity/oauth2/token");
    let reply = run_blocking(move || {
        ImdsTransport::get(
            &transport,
            &MetadataRequest {
                url,
                query: Vec::new(),
                headers: Vec::new(),
                timeout: Duration::from_secs(2),
            },
        )
    })
    .await
    .unwrap();
    assert!(
        reply
            .headers
            .contains(&("x-note".to_owned(), "\u{e9}".to_owned()))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http_a_content_type_outside_ascii_is_read_as_latin_1() {
    let (base, _tasks) = latin_one_server("content-type").await;
    let transport = http_transport();
    let url = format!("{base}/msi/token");
    let reply = run_blocking(move || {
        HostedTransport::send(
            &transport,
            &HostedRequest {
                method: HttpMethod::Get,
                url,
                query: Vec::new(),
                headers: Vec::new(),
                form: Vec::new(),
            },
        )
    })
    .await
    .unwrap();
    assert_eq!(reply.content_type.as_deref(), Some("\u{e9}"));
}
