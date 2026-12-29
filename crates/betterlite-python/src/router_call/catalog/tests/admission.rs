use super::{Python, ROW, fixture, select_async, support};

#[tokio::test(start_paused = true)]
async fn catalog_count_deadline() {
    Python::initialize();
    let error = support::expire_running_job().await;
    assert!(error.to_string().contains("token counter timed out"));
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
        let held = catalog
            .target
            .data
            .live
            .waiters
            .try_acquire_many(2)
            .unwrap();
        let input = r#"{"model":"a","input":"a request with many words"}"#;
        let result = catalog.available_deployment(py, input).unwrap();
        assert_eq!(result, catalog.deployment(r#""a""#).unwrap());
        let denied = select_async(&catalog, r#"{"model":"b","input":"many words"}"#).unwrap_err();
        assert!(denied.to_string().contains("ServiceUnavailableError"));
        drop(held);
    });
}
