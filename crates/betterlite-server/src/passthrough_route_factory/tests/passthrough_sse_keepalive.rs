use betterlite_config::sections::assistant_keepalive::PingSetting;

use super::support;

#[tokio::test]
async fn a_streaming_request_gets_the_configured_interval() {
    let scripted = support::scripted();
    let mut params = support::params(support::TARGET);
    params.is_streaming_request = Some(true);
    let service = support::service(&scripted);
    let endpoint = support::endpoint(
        &scripted,
        service,
        params,
        Some(PingSetting::Seconds(2.5_f64)),
    );
    let mut request = support::request("{}");
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(
        scripted.state().pings,
        vec![Some(PingSetting::Seconds(2.5_f64))]
    );
}

#[tokio::test]
async fn a_stream_body_gets_the_configured_interval() {
    let scripted = support::scripted();
    let service = support::service(&scripted);
    let endpoint = support::endpoint(
        &scripted,
        service,
        support::params(support::TARGET),
        Some(PingSetting::Seconds(1.0_f64)),
    );
    let mut request = support::request(r#"{"stream": true}"#);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(support::first_relay_args(&scripted).stream, Some(true));
    assert_eq!(
        scripted.state().pings,
        vec![Some(PingSetting::Seconds(1.0_f64))]
    );
}

#[tokio::test]
async fn a_non_streaming_request_gets_no_interval() {
    let scripted = support::scripted();
    let service = support::service(&scripted);
    let endpoint = support::endpoint(
        &scripted,
        service,
        support::params(support::TARGET),
        Some(PingSetting::Seconds(1.0_f64)),
    );
    let mut request = support::request("{}");
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    let pings = scripted.state().pings.clone();
    assert_eq!(pings.len(), 1);
    assert!(pings[0].is_none());
}
