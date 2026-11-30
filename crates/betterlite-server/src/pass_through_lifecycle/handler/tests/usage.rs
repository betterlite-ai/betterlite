#[tokio::test]
async fn usage_marker_is_written_for_a_buffered_response() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/usage")), &request("{}"), &auth())
        .await
        .expect("a reply");
    drop(reply.body);
    assert_eq!(harness.queue.run_all().await, 1);
    let details = harness.details();
    let marker = details
        .get(UPSTREAM_REPORTED_USAGE_KEY)
        .expect("the usage marker");
    match field(marker, "response_cost") {
        Json::Number(cost) => assert_eq!(cost.as_f64(), Some(0.0025_f64)),
        other @ (Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            panic!("response_cost should be a number, got {other:?}");
        }
    }
    match field(marker, "total_tokens") {
        Json::Number(tokens) => assert_eq!(tokens.as_i64(), Some(7_i64)),
        other @ (Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            panic!("total_tokens should be a number, got {other:?}");
        }
    }
    match details.get("response_cost") {
        Some(Json::Number(cost)) => assert_eq!(cost.as_f64(), Some(0.0025_f64)),
        other => panic!("the response cost should be recorded, got {other:?}"),
    }
    let combined = details
        .get("combined_usage_object")
        .expect("combined usage");
    match field(combined, "total_tokens") {
        Json::Number(tokens) => assert_eq!(tokens.as_i64(), Some(7_i64)),
        other @ (Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            panic!("total_tokens should be a number, got {other:?}");
        }
    }
}

#[tokio::test]
async fn usage_marker_is_written_for_a_relayed_response() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/usage-text")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    drop(reply.body);
    assert_eq!(harness.queue.run_all().await, 1);
    let details = harness.details();
    let marker = details
        .get(UPSTREAM_REPORTED_USAGE_KEY)
        .expect("the usage marker");
    match field(marker, "response_cost") {
        Json::Number(cost) => assert_eq!(cost.as_f64(), Some(0.0035_f64)),
        other @ (Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            panic!("response_cost should be a number, got {other:?}");
        }
    }
    match field(marker, "total_tokens") {
        Json::Number(tokens) => assert_eq!(tokens.as_i64(), Some(9_i64)),
        other @ (Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            panic!("total_tokens should be a number, got {other:?}");
        }
    }
}

#[tokio::test]
async fn usage_marker_is_absent_without_the_headers() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/json")), &request("{}"), &auth())
        .await
        .expect("a reply");
    drop(reply.body);
    assert_eq!(harness.queue.run_all().await, 1);
    let details = harness.details();
    assert!(!details.contains_key(UPSTREAM_REPORTED_USAGE_KEY));
    assert!(!details.contains_key("response_cost"));
    assert!(!details.contains_key("combined_usage_object"));
}
