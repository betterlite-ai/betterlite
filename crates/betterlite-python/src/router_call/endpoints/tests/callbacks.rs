use async_trait::async_trait;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_router_ports::router_caches::attempts::AttemptLeg;
use betterlite_router_ports::router_caches::scheduler::request_scheduler;
use betterlite_sdk::router_call_contract::GenericCallExecutor;

use super::wiring::factory_leg;
use crate::router_call::assembly::{AssemblyInput, assemble};
use crate::router_call::native::observed_generic;
use crate::router_call::settings::parse_with_environment;

#[rstest]
#[case::video("video_content", AttemptLeg::Sync)]
#[case::async_video("avideo_content", AttemptLeg::Async)]
#[case::vector("vector_store_search", AttemptLeg::Sync)]
#[case::interaction("create_interaction", AttemptLeg::Async)]
fn endpoint_factory_legs(#[case] name: &str, #[case] expected: AttemptLeg) {
    assert_eq!(factory_leg(name), expected);
}

struct Served;

#[async_trait]
impl GenericCallExecutor for Served {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        Ok(GenericOutcome::Json(Json::Text(request.call_type)))
    }
}

#[tokio::test]
async fn endpoint_generic_callbacks() {
    let settings = r#"{"model_list":[{"model_name":"g","litellm_params":{"model":"openai/gpt-4o","tpm":100},"model_info":{"id":"first"}}]}"#;
    let config = parse_with_environment(settings, BTreeMap::new()).unwrap();
    let caches = RouterCaches::new(&config.config, None, Arc::new(|| 0.0_f64)).unwrap();
    let scheduler = request_scheduler(&config.config, None, Arc::new(|| 0.0_f64)).unwrap();
    let mut assembled = assemble(AssemblyInput {
        config,
        client: outbound_client(&BTreeMap::new()).unwrap(),
        caches: caches.clone(),
        tool_calls: Arc::new(NativeToolCalls::new().unwrap()),
        scheduler,
        clock: Arc::new(SystemClock::new()),
        runtime: get_runtime().handle().clone(),
    })
    .unwrap();
    let services = &mut assembled.endpoints;
    services
        .entries
        .push(("probe".to_owned(), Arc::new(Served)));
    let router = observed_generic(services, &caches).unwrap();
    let request = GenericRequest {
        call_type: "probe".to_owned(),
        args: serde_json::from_str(r#"{"model":"g"}"#).unwrap(),
        logging: None,
        caller: None,
    };
    let answer = router.generic_call(request).await.unwrap();
    assert!(matches!(answer, GenericOutcome::Json(Json::Text(name)) if name == "probe"));
    assert_eq!(caches.counters.successes_for_minute("first"), 1);
}

#[test]
fn endpoint_metadata_limit() {
    let limit = TransportLimits::DEFAULT.body_bytes;
    let mut body = r#"{"model":"g","litellm_metadata":{"nested":{"extra":""#.to_owned();
    let end = r#""}}}"#;
    let fill = limit
        .checked_sub(body.len())
        .unwrap()
        .checked_sub(end.len())
        .unwrap();
    body.push_str(&"x".repeat(fill));
    body.push_str(end);
    Request::parse("aresponses", &body).unwrap();
    body.push(' ');
    let error = Request::parse("aresponses", &body).unwrap_err();
    assert!(error.to_string().contains("16 MiB"));
}
