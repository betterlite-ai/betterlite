#![cfg(test)]

use super::support::{
    admit, auth, exception, fixture, fixture_with_set_verbose, flush_tasks, hashed_key, key_for,
    minute_counter, read_counter, request, system_fixture,
};

#[tokio::test]
async fn legacy_verbose_console_prints_only_when_enabled() {
    let quiet = fixture_with_set_verbose(false);
    let loud = fixture_with_set_verbose(true);
    let auth = auth(r#"{"api_key":"key-1"}"#);
    let mut quiet_data = request(r#"{"model":"gpt-test"}"#);
    admit(&quiet.limiter, &auth, &mut quiet_data)
        .await
        .expect("the quiet call admits");
    let mut loud_data = request(r#"{"model":"gpt-test"}"#);
    admit(&loud.limiter, &auth, &mut loud_data)
        .await
        .expect("the loud call admits");
    flush_tasks(&quiet.tasks).await;
    flush_tasks(&loud.tasks).await;
    assert!(quiet.console.lines().is_empty());
    let printed = loud.console.lines();
    assert!(printed.contains(&String::from("Inside Max Parallel Request Pre-Call Hook")));
}

#[tokio::test]
async fn legacy_fixed_clock_keys_counters_and_retry_after() {
    let fixture = fixture();
    let handler = &fixture.limiter.handler.admission.handler;
    assert_eq!(handler.precise_minute(), "2026-01-02-03-04");
    assert_eq!(handler.time_to_next_minute().to_bits(), 54.5_f64.to_bits());
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let mut data = request(r#"{"model":"gpt-test"}"#);
    admit(&fixture.limiter, &auth, &mut data)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
    let key = format!("{hash}::2026-01-02-03-04::request_count");
    assert_eq!(
        read_counter(&fixture.limiter, &key).await,
        Some(minute_counter(1, 0, 1))
    );
    let refused = admit(&fixture.limiter, &auth, &mut data)
        .await
        .expect_err("the second call is refused");
    let exception = exception(refused);
    assert_eq!(
        exception
            .headers
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("54.5")
    );
}

#[tokio::test]
async fn legacy_production_builder_uses_system_ports() {
    let fixture = system_fixture(false);
    let auth = auth(r#"{"api_key":"key-1"}"#);
    let mut data = request(r#"{"model":"gpt-test"}"#);
    admit(&fixture.limiter, &auth, &mut data)
        .await
        .expect("the system port limiter admits");
    flush_tasks(&fixture.tasks).await;
    let key = key_for(&fixture.limiter, &hashed_key(&auth));
    assert_eq!(
        read_counter(&fixture.limiter, &key).await,
        Some(minute_counter(1, 0, 1))
    );
}
