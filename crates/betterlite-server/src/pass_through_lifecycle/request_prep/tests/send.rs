use betterlite_test_ports::refused_port::RefusedPort;

#[tokio::test]
async fn send_stream_posts_the_stripped_json_body_and_the_requested_query() {
    let (url, seen, _server) = support::upstream().await;
    let mut args = target_args(&url);
    args.query_params = Some(support::pairs("page=2"));
    args.forward_headers = Some(true);
    let mut req = support::request(r#"{"model":"m","stream":true,"litellm_call_id":"client"}"#);
    req.headers = support::headers(&[("x-request", "request")]);
    let prepared = Harness::new().ok(&args, &req);
    let response = send(&prepared, &req).await.unwrap();
    assert_eq!(buffered(response).await.status, 200);
    let captured = support::captured(&seen);
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].method, Method::POST);
    assert_eq!(captured[0].uri, "/capture?page=2");
    assert_eq!(
        support::header_text(&captured[0].headers, "content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(
        support::header_text(&captured[0].headers, "x-request").as_deref(),
        Some("request")
    );
    let sent: JsonMap = serde_json::from_slice(&captured[0].body).unwrap();
    assert_eq!(sent, support::json_map(r#"{"model":"m","stream":true}"#));
    assert!(!sent.contains_key("litellm_call_id"));
}

#[tokio::test]
async fn send_stream_uses_the_signed_raw_body_byte_for_byte() {
    let (url, seen, _server) = support::upstream().await;
    let mut args = target_args(&url);
    args.stream = Some(true);
    let mut req = support::request(r#"{"model":"m"}"#);
    req.signed_raw_body = Some(Bytes::from_static(b"signed\x00bytes"));
    let prepared = Harness::new().ok(&args, &req);
    let response = send(&prepared, &req).await.unwrap();
    assert_eq!(buffered(response).await.status, 200);
    let captured = support::captured(&seen);
    let expected: &[u8] = b"signed\x00bytes";
    assert_eq!(captured[0].body, expected);
    assert_eq!(
        support::header_text(&captured[0].headers, "content-type").as_deref(),
        Some("application/octet-stream")
    );
}

#[tokio::test]
async fn send_stream_multipart_rebuilds_the_form() {
    let (url, seen, _server) = support::upstream().await;
    let mut args = target_args(&url);
    args.stream = Some(true);
    let mut req = support::request("");
    req.headers = support::headers(&[("content-type", "multipart/form-data; boundary=caller")]);
    req.body.form = Some(support::form(&[("meta", "v1")]));
    let prepared = Harness::new().ok(&args, &req);
    assert!(prepared.is_multipart);
    assert!(prepared.body.is_empty());
    let response = send(&prepared, &req).await.unwrap();
    assert_eq!(buffered(response).await.status, 200);
    let captured = support::captured(&seen);
    let content_type = support::header_text(&captured[0].headers, "content-type").unwrap();
    let boundary = content_type
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    assert!(!content_type.contains("caller"));
    let body = String::from_utf8(captured[0].body.clone()).unwrap();
    assert!(body.starts_with(&format!("--{boundary}\r\n")));
    assert!(body.contains("name=\"meta\""));
    assert!(body.contains("\r\n\r\nv1\r\n"));
}

#[tokio::test]
async fn send_stream_multipart_without_its_form_is_a_body_error() {
    let (url, seen, _server) = support::upstream().await;
    let mut args = target_args(&url);
    args.stream = Some(true);
    let mut req = support::request("");
    req.headers = support::headers(&[("content-type", "multipart/form-data; boundary=caller")]);
    let prepared = Harness::new().ok(&args, &req);
    match send(&prepared, &req).await {
        Err(PassThroughError::Body {
            source: BodyFailure::MissingForm,
        }) => {}
        Err(other) => panic!("unexpected error: {other}"),
        Ok(_) => panic!("a multipart request without its form must not be sent"),
    }
    assert!(support::captured(&seen).is_empty());
}

#[tokio::test]
async fn send_non_stream_get_sends_no_body() {
    let (url, seen, _server) = support::upstream().await;
    let args = target_args(&url);
    let mut req = support::request("{}");
    req.method = Method::GET;
    let prepared = Harness::new().ok(&args, &req);
    let response = send(&prepared, &req).await.unwrap();
    assert_eq!(buffered(response).await.status, 200);
    let captured = support::captured(&seen);
    assert_eq!(captured[0].method, Method::GET);
    assert_eq!(captured[0].uri, "/capture");
    assert!(captured[0].body.is_empty());
    assert_eq!(
        support::header_text(&captured[0].headers, "content-type"),
        None
    );
}

#[tokio::test]
async fn send_non_stream_multipart_uses_the_decoded_form() {
    let (url, seen, _server) = support::upstream().await;
    let args = target_args(&url);
    let mut req = support::request("");
    req.headers = support::headers(&[("content-type", "multipart/form-data; boundary=caller")]);
    req.body.form = Some(support::form(&[("meta", "v1")]));
    let prepared = Harness::new().ok(&args, &req);
    assert!(prepared.is_multipart);
    let response = send(&prepared, &req).await.unwrap();
    assert_eq!(buffered(response).await.status, 200);
    let captured = support::captured(&seen);
    let content_type = support::header_text(&captured[0].headers, "content-type").unwrap();
    let boundary = content_type
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    let body = String::from_utf8(captured[0].body.clone()).unwrap();
    assert!(body.starts_with(&format!("--{boundary}\r\n")));
    assert!(body.contains("name=\"meta\""));
}

#[tokio::test]
async fn send_a_signed_raw_body_beats_multipart() {
    let (url, seen, _server) = support::upstream().await;
    let args = target_args(&url);
    let mut req = support::request("");
    req.headers = support::headers(&[("content-type", "multipart/form-data; boundary=caller")]);
    req.body.form = Some(support::form(&[("meta", "v1")]));
    req.signed_raw_body = Some(Bytes::from_static(b"raw-signed"));
    let prepared = Harness::new().ok(&args, &req);
    assert!(prepared.is_multipart);
    let response = send(&prepared, &req).await.unwrap();
    assert_eq!(buffered(response).await.status, 200);
    let captured = support::captured(&seen);
    let expected: &[u8] = b"raw-signed";
    assert_eq!(captured[0].body, expected);
    assert_eq!(
        support::header_text(&captured[0].headers, "content-type").as_deref(),
        Some("application/octet-stream")
    );
}

#[tokio::test]
async fn send_non_stream_json_goes_through_the_handler() {
    let (url, seen, _server) = support::upstream().await;
    let args = target_args(&url);
    let req = support::request(r#"{"model":"m"}"#);
    let prepared = Harness::new().ok(&args, &req);
    let response = send(&prepared, &req).await.unwrap();
    assert_eq!(buffered(response).await.status, 200);
    let captured = support::captured(&seen);
    assert_eq!(captured[0].method, Method::POST);
    assert_eq!(
        support::header_text(&captured[0].headers, "content-type").as_deref(),
        Some("application/json")
    );
    let sent: JsonMap = serde_json::from_slice(&captured[0].body).unwrap();
    assert_eq!(sent, support::json_map(r#"{"model":"m"}"#));
}

#[tokio::test]
async fn send_returns_the_live_upstream_response() {
    let (url, _seen, _server) = support::upstream().await;
    let teapot = url.join("/teapot").unwrap();
    let mut args = target_args(&teapot);
    args.stream = Some(true);
    let req = support::request(r#"{"stream":true}"#);
    let prepared = Harness::new().ok(&args, &req);
    let response = buffered(send(&prepared, &req).await.unwrap()).await;
    assert_eq!(response.status, 418);
    assert_eq!(
        support::header_text(&response.headers, "x-upstream").as_deref(),
        Some("teapot")
    );
}

#[tokio::test]
async fn send_a_transport_failure_is_an_upstream_error() {
    let dead = RefusedPort::bind().unwrap();
    let url = Url::parse(&format!("http://{}/gone", dead.address)).unwrap();
    let mut args = target_args(&url);
    args.stream = Some(true);
    let req = support::request(r#"{"stream":true}"#);
    let prepared = Harness::new().ok(&args, &req);
    match send(&prepared, &req).await {
        Err(PassThroughError::Upstream {
            source: UpstreamFailure::Transport { .. },
        }) => {}
        Err(other) => panic!("unexpected error: {other}"),
        Ok(_) => panic!("a dead upstream must not answer"),
    }
}

#[tokio::test]
async fn send_repeated_requested_query_values_are_sent_as_repeated_pairs() {
    let (url, seen, _server) = support::upstream().await;
    let args = target_args(&url);
    let req = support::request(r#"{"model":"m"}"#);
    let mut prepared = Harness::new().ok(&args, &req);
    let mut requested = support::requested("");
    requested.insert(
        "a".to_owned(),
        QueryValue::Multiple(vec!["1".to_owned(), "2".to_owned()]),
    );
    prepared.requested_query = Some(requested);
    let response = send(&prepared, &req).await.unwrap();
    assert_eq!(buffered(response).await.status, 200);
    let captured = support::captured(&seen);
    assert_eq!(captured[0].uri, "/capture?a=1&a=2");
}
