use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use betterlite_core::api::rerank_provider_plan::call::ReturnDocuments;
use betterlite_core::api::rerank_provider_plan::dispatch::SendRequest;
use betterlite_core::api::rerank_provider_plan::selection::SelectedConfig;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_streams::duration::{DURATION_KEY, TIMING_WINDOWS_KEY};
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_provider::api::rerank_contracts::{
    BaseRerankConfig, EnvironmentRequest, Headers, MapCohereRerankParams, Params, ResponseTransform,
};
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater as _};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;
use serde_json::Number;

use super::server;
use crate::api::rerank_routes::operations::{ProxyOperations, RerankContext};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::evals::tests::capture;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::app::inference::route_ports::router_metadata;
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;

struct ConversionClock(AtomicU64);

impl WrapperClock for ConversionClock {
    fn now(&self) -> DateTime<FixedOffset> {
        let millis = i64::try_from(self.0.fetch_add(7, Ordering::Relaxed)).unwrap();
        DateTime::from_timestamp_millis(millis)
            .unwrap()
            .fixed_offset()
    }

    fn monotonic(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::Relaxed))
    }
}

impl BaseRerankConfig for ConversionClock {
    type Error = Infallible;

    fn validate_environment(&self, input: EnvironmentRequest<'_>) -> Result<Headers, Infallible> {
        Ok(input.headers.clone())
    }

    fn transform_rerank_request(
        &self,
        _model: &str,
        params: &Params,
        _headers: &Headers,
        _logging: Option<&Params>,
    ) -> Result<Params, Infallible> {
        self.0.fetch_add(100, Ordering::Relaxed);
        Ok(params.clone())
    }

    fn transform_rerank_response(
        &self,
        response: RerankResponse,
        _input: ResponseTransform<'_>,
    ) -> Result<RerankResponse, Infallible> {
        self.0.fetch_add(200, Ordering::Relaxed);
        Ok(response)
    }

    fn supported_rerank_params(&self, _model: &str) -> Vec<String> {
        Vec::new()
    }

    fn map_cohere_rerank_params(
        &self,
        input: MapCohereRerankParams<'_>,
    ) -> Result<Params, Infallible> {
        Ok(input.non_default_params.clone())
    }
}

fn request<'call>(
    url: &'call str,
    options: &'call Params,
    headers: &'call Headers,
) -> SendRequest<'call> {
    SendRequest {
        config: SelectedConfig::Cohere,
        provider: "cohere",
        model: "rerank-english-v3.0",
        query: "q",
        documents: &[],
        optional_params: options,
        litellm_params: options,
        generic_params: options,
        api_key: None,
        api_base: Some(url),
        headers,
        timeout_seconds: None,
        is_async: true,
        top_n: None,
        rank_fields: None,
        return_documents: ReturnDocuments::Default,
        max_chunks_per_doc: None,
        max_tokens_per_doc: None,
        instruction: None,
    }
}

#[tokio::test]
async fn rerank_provider_time_excludes_both_conversions() {
    let upstream = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let url = format!("http://{}/rerank", upstream.address);
    let state = server();
    let clock = ConversionClock(AtomicU64::default());
    let redactor = &state.executor.redactor;
    let mint = vertex_credential_cache(&state);
    let operations = ProxyOperations::new(RerankContext {
        environment: &state.shared.environment,
        cohere: &state.config.sections.cohere_rerank_settings,
        host: &state.config.sections.jina_infinity_rerank,
        server: &state,
        redactor,
        vertex_mint: &mint,
        clock: &clock,
    });
    let params = Params::new();
    let headers = Headers::new();
    let call = request(&url, &params, &headers);
    let mut log =
        logging_state(redactor, "arerank", call.model, "timed", &RequestMap::new()).unwrap();
    let earlier: RequestMap = serde_json::from_str(
        r#"{"metadata":{"litellm_received_at":0,"llm_api_timing_windows":[[0.01,0.02]]}}"#,
    )
    .unwrap();
    log.litellm_params.clone_from(&earlier);
    log.model_call_details
        .insert("litellm_params".to_owned(), Json::Object(earlier));
    operations
        .send_selected(&clock, call, &mut log)
        .await
        .unwrap();
    capture(upstream).await.unwrap();
    let times = CallTimes {
        start: DateTime::from_timestamp_millis(0).unwrap().fixed_offset(),
        end: clock.now(),
    };
    assert_timings(log, times, &router_metadata(&state).unwrap()).await;
}

async fn assert_timings(log: LoggingState, times: CallTimes, metadata: &AttemptMetadata) {
    let details = &log.model_call_details;
    assert_eq!(
        details.get(DURATION_KEY),
        Some(&Json::Number(Number::from(7_u32)))
    );
    let expected: Json = serde_json::from_str("[[0.01,0.02],[0.107,0.114]]").unwrap();
    let Some(Json::Object(params)) = details.get("litellm_params") else {
        panic!("no callback params");
    };
    let Some(Json::Object(fields)) = params.get("metadata") else {
        panic!("no callback metadata");
    };
    assert_eq!(fields.get(TIMING_WINDOWS_KEY), Some(&expected));
    assert_eq!(log.litellm_params.get("metadata"), params.get("metadata"));
    let handle = OwnCallLogging::handle(log);
    let mut hidden = RequestMap::new();
    let update = MetadataUpdate {
        logging: Some(&handle),
        call_type: "arerank",
        model: None,
        request: &RequestMap::new(),
        times,
        answer: None,
    };
    metadata.update(Some(&mut hidden), update).await;
    let millis = |key: &str| {
        let Some(Json::Number(number)) = hidden.get(key) else {
            panic!("missing {key}");
        };
        number.to_string().parse::<Decimal>().unwrap()
    };
    // Clock reads advance seven milliseconds between pre-call, send, receipt and return.
    assert_eq!(millis("timing_pre_processing_ms"), Decimal::from(100_u32));
    assert_eq!(millis("timing_post_processing_ms"), Decimal::from(214_u32));
    assert_eq!(millis("litellm_overhead_time_ms"), Decimal::from(304_u32));
}
