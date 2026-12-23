#[tokio::test]
async fn log_runs_the_completion_once_for_a_successful_reply() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let target = endpoint(&base, "/json");
    let reply = handler
        .handle(
            &args(&target),
            &request(r#"{"model":"log-model"}"#),
            &auth(),
        )
        .await
        .expect("a reply");
    drop(reply.body);
    assert_eq!(harness.queue.len(), 1);
    assert_eq!(harness.queue.run_all().await, 1);
    let records = harness.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status_code, 200);
    assert_eq!(records[0].url_route, target);
    assert_eq!(records[0].request_method, "POST");
    assert_eq!(records[0].result, "");
    assert!(!records[0].cache_hit);
    assert_eq!(harness.dispatch_count(), 1);
}

#[tokio::test]
async fn log_completion_payload_has_the_parsed_response_body() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/json")),
            &request(r#"{"model":"log-model"}"#),
            &auth(),
        )
        .await
        .expect("a reply");
    drop(reply.body);
    harness.queue.run_all().await;
    let records = harness.records();
    assert_eq!(records.len(), 1);
    let Some(PassThroughResponseBody::Object(map)) = &records[0].response_body else {
        panic!("the response body should be an object");
    };
    assert_eq!(object_json(map), json(r#"{"id":"resp-1","ok":true}"#));
    let request_body = object_json(&records[0].request_body);
    assert_eq!(
        field(&request_body, "model"),
        &Json::Text("log-model".to_owned())
    );
}

#[tokio::test]
async fn log_writes_the_payload_onto_the_logging_object() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/json")), &request("{}"), &auth())
        .await
        .expect("a reply");
    drop(reply.body);
    harness.queue.run_all().await;
    let details = harness.details();
    let payload = details.get(PAYLOAD_KEY).expect("the pass-through payload");
    assert_eq!(
        field(payload, "response_body"),
        &json(r#"{"id":"resp-1","ok":true}"#)
    );
}

#[tokio::test]
async fn log_does_not_enqueue_for_an_error_status() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/error-json")),
            &request("{}"),
            &auth(),
        )
        .await
        .expect("a reply");
    drop(reply.body);
    assert_eq!(harness.queue.len(), 0);
    assert_eq!(harness.binder.calls(), 0);
    assert!(harness.records().is_empty());
}

#[tokio::test]
async fn log_rejected_queue_binds_nothing() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness.queue.reject();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/json")), &request("{}"), &auth())
        .await
        .expect("a reply");
    drop(reply.body);
    assert_eq!(harness.queue.len(), 0);
    assert_eq!(harness.binder.calls(), 0);
}

#[tokio::test]
async fn log_missing_logging_state_skips_the_enqueue() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness.factory.empty_slot();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/json")), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.status, 200);
    drop(reply.body);
    assert_eq!(harness.queue.len(), 0);
    assert_eq!(harness.binder.calls(), 0);
}

#[tokio::test]
async fn log_end_time_is_not_before_start_time() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args(&endpoint(&base, "/json")), &request("{}"), &auth())
        .await
        .expect("a reply");
    drop(reply.body);
    harness.queue.run_all().await;
    let records = harness.records();
    assert_eq!(records.len(), 1);
    assert!(records[0].end_time >= records[0].start_time);
}

#[tokio::test]
async fn log_logging_view_reads_the_model_call_details() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let reply = harness
        .handler(settings())
        .handle(&args(&endpoint(&base, "/json")), &request("{}"), &auth())
        .await
        .expect("a reply");
    drop(reply.body);
    let logging = harness.logging();
    logging.object.edit(&mut |state| {
        state
            .model_call_details
            .insert("marker".to_owned(), Json::Bool(true));
    });
    let view = logging_view(&logging.object);
    assert_eq!(
        view.model_call_details.get("marker"),
        Some(&Json::Bool(true))
    );
}

#[tokio::test]
async fn log_principal_facts_come_from_the_key() {
    let facts = principal_facts(&auth());
    assert_eq!(facts.user_id, Some("user-1".to_owned()));
}
