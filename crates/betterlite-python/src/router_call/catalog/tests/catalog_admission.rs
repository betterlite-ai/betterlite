use super::{LimitDetails, Python, ROW, decode, fixture, select_async, support};

#[tokio::test(start_paused = true)]
async fn catalog_count_deadline() {
    Python::initialize();
    let error = support::expire_running_job().await;
    assert!(error.to_string().contains("token counter timed out"));
}

#[test]
fn catalog_cost_admission() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let cost = r#"[["routing_strategy","cost-based-routing"]]"#;
        catalog.update_settings(cost).unwrap();
        let queue = &catalog.target.data.live.waiters;
        let held = queue.try_acquire_many(2).unwrap();
        let body = r#"{"model":"red","input":"a request with many words"}"#;
        let error = catalog.available_deployment(py, body).unwrap_err();
        let message = support::rate_limit_message(py, &error);
        let details: LimitDetails = decode(&message).unwrap();
        assert_eq!(details.4, ["a"]);
        let busy = select_async(&catalog, body).unwrap_err();
        assert!(busy.to_string().contains("token counter overloaded"));
        drop(held);
    });
}

#[test]
fn catalog_named_overload() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let blocked = ROW.replace(r#""id":"b""#, r#""id":"b","blocked":true"#);
        catalog.add_deployment(&blocked).unwrap();
        catalog
            .update_settings(r#"[["routing_strategy","usage-based-routing"]]"#)
            .unwrap();
        let queue = &catalog.target.data.live.waiters;
        let held = queue.try_acquire_many(2).unwrap();
        let input = r#"{"model":"a","input":"a request with many words"}"#;
        let result = catalog.available_deployment(py, input).unwrap();
        assert_eq!(result, catalog.deployment(r#""a""#).unwrap());
        let denied = select_async(&catalog, r#"{"model":"b","input":"many words"}"#).unwrap_err();
        let payload = support::native_failure(py, &denied);
        assert_eq!(
            payload.get("type"),
            Some(&support::parse(r#""ServiceUnavailableError""#))
        );
        assert_eq!(payload.get("status_code"), Some(&support::parse("503")));
        drop(held);
        let latency = r#"[["routing_strategy","latency-based-routing"]]"#;
        catalog.update_settings(latency).unwrap();
        let saturated = catalog
            .target
            .data
            .live
            .waiters
            .try_acquire_many(2)
            .unwrap();
        let pinned = r#"{"model":"red","input":"a request with many words","request_kwargs":{"_encrypted_content_affinity_pinned":true}}"#;
        assert_eq!(select_async(&catalog, pinned).unwrap(), result);
        drop(saturated);
    });
}
