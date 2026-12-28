use std::collections::VecDeque;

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

fn azure_http() -> AzureHttp {
    AzureHttp {
        runtime: Handle::current(),
        client: proxied_client(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http_the_client_secret_transport_posts_the_form() {
    let server = http_server(200, r#"{"access_token":"wire-token"}"#, None).await;
    let transport = azure_http();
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
    let transport = azure_http();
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
    let transport = azure_http();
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

mod azure_http {
    use betterlite_azure::azure_client_secret::transport::Clock;
    use betterlite_azure::azure_username_password::UsernamePasswordError;
    use betterlite_azure::azure_username_password::token::PasswordTokenError;
    use betterlite_azure::azure_username_password::transport::GrantReply;
    use rstest::rstest;
    use secrecy::ExposeSecret as _;
    use std::io;

    use super::{
        HeaderValue, HttpMethod, HttpServer, PasswordRequest, PasswordTransport as _, azure_http,
        http_response, http_server, run_blocking, serve_replies,
    };

    const GRANT: &str = r#"{"access_token":"access","expires_in":900,"id_token_claims":{"aud":"client","sub":"subject","upn":"user","iss":"https://issuer/t"}}"#;

    struct GrantClock;

    impl Clock for GrantClock {
        fn now_unix_seconds(&self) -> i64 {
            1_700_000_000
        }
    }

    async fn post_password(server: &HttpServer) -> io::Result<GrantReply> {
        let transport = azure_http();
        let request = PasswordRequest {
            method: HttpMethod::Post,
            url: format!("{}/token", server.base),
            query: vec![("client_info".to_owned(), "1".to_owned())],
            headers: vec![("Accept".to_owned(), "application/json".to_owned())],
            form: vec![("grant_type".to_owned(), "password".to_owned())],
        };
        run_blocking(move || transport.send_grant(&request, &GrantClock)).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflicting_content_types() {
        let mut response = http_response(200, GRANT, Some("application/json"));
        response.headers_mut().append(
            "content-type",
            HeaderValue::from_static("application/octet-stream"),
        );
        let server = serve_replies(vec![response]).await;
        let reply = post_password(&server).await.unwrap();
        let media = reply.content_type.as_deref();
        assert_eq!(media, Some("application/json, application/octet-stream"));
        let result = reply.decode("client", 0);
        assert!(matches!(
            result,
            Err(UsernamePasswordError::Authentication {
                status: 200,
                sdk_status: None,
                source: PasswordTokenError::UnsupportedMediaType
            })
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn throttled_then_successful() {
        let server = serve_replies(vec![
            http_response(429, "{}", Some("application/json")),
            http_response(200, GRANT, Some("application/json")),
        ])
        .await;
        let reply = post_password(&server).await.unwrap();
        assert_eq!(reply.status, 200);
        let token = reply.decode("client", 0).unwrap();
        assert_eq!(token.access_token.expose_secret(), "access");
        let seen = server.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].body, seen[1].body);
        assert_eq!(seen[1].method, "POST");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
    }

    #[rstest]
    #[case::seconds("31")]
    #[case::absolute("Tue, 14 Nov 2023 22:13:51 GMT")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retry_respects_deadline(#[case] delay: &'static str) {
        let mut response = http_response(403, "{}", None);
        response
            .headers_mut()
            .insert("retry-after", HeaderValue::from_static(delay));
        let server = serve_replies(vec![response]).await;
        let error = post_password(&server).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(server.seen.lock().unwrap().len(), 1);
    }

    #[rstest]
    #[case::invalid("retry-after", "abc", None)]
    #[case::trailing("retry-after", "1_", None)]
    #[case::leading("retry-after", "_1", None)]
    #[case::repeated("retry-after", "0__1", None)]
    #[case::by_decimal("retry-after", "0_.1", None)]
    #[case::after_decimal("retry-after-ms", "1._5", None)]
    #[case::seconds("retry-after", "1", Some("2"))]
    #[case::milliseconds("retry-after-ms", "1", Some("2"))]
    #[case::azure("x-ms-retry-after-ms", "1", Some("2"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn malformed_delay_stops_post(
        #[case] name: &'static str,
        #[case] first: &'static str,
        #[case] second: Option<&'static str>,
    ) {
        let mut response = http_response(429, "{}", None);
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
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(server.seen.lock().unwrap().len(), 1);
    }

    #[rstest]
    #[case::binary(200, Some("application/octet-stream"))]
    #[case::text(403, Some("text/plain; charset=utf-8"))]
    #[case::json(400, Some("Application/Problem+Json"))]
    #[case::absent(401, None)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn password_grant_reply(#[case] status: u16, #[case] media: Option<&'static str>) {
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
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_http_the_imds_transport_returns_the_status_and_headers() {
    let server = http_server(403, r#"{"error":"denied"}"#, None).await;
    let transport = azure_http();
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
    let transport = azure_http();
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
    let transport = azure_http();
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
    let transport = azure_http();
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
    let transport = azure_http();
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
    let transport = azure_http();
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
    let transport = azure_http();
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
    let transport = azure_http();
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
