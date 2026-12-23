#[tokio::test]
async fn stream_route_stream_flag_returns_a_stream() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.stream = Some(true);
    let reply = handler
        .handle(&pass_args, &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.status, 200);
    assert!(is_stream(&reply.body));
}

#[tokio::test]
async fn stream_body_flag_returns_a_stream() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/json")),
            &request(r#"{"stream":true}"#),
            &auth(),
        )
        .await
        .expect("a reply");
    assert_eq!(reply.status, 200);
    assert!(is_stream(&reply.body));
}

#[tokio::test]
async fn stream_body_flag_beats_a_false_route_flag() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.stream = Some(false);
    let reply = handler
        .handle(&pass_args, &request(r#"{"stream":true}"#), &auth())
        .await
        .expect("a reply");
    assert!(is_stream(&reply.body));
}

#[tokio::test]
async fn stream_false_route_flag_keeps_the_buffered_reply() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.stream = Some(false);
    let reply = handler
        .handle(&pass_args, &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.status, 200);
    assert!(is_bytes(&reply.body));
}

#[tokio::test]
async fn stream_route_stream_flag_sets_the_logging_state() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.stream = Some(true);
    let reply = handler
        .handle(&pass_args, &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(harness.stream_flag(), Some(true));
    assert_eq!(harness.details().get("stream"), Some(&Json::Bool(true)));
    drop(reply.body);
}

#[tokio::test]
async fn stream_explicit_reply_is_relayed_to_the_client() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.stream = Some(true);
    let reply = handler
        .handle(&pass_args, &request("{}"), &auth())
        .await
        .expect("a reply");
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), r#"{"id":"resp-1","ok":true}"#);
}
