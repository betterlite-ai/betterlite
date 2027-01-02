use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use betterlite_core::api::rerank_provider_plan::call::ReturnDocuments;
use betterlite_core::api::rerank_provider_plan::dispatch::SendRequest;
use betterlite_core::api::rerank_provider_plan::selection::SelectedConfig;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_streams::duration::DURATION_KEY;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_provider::api::rerank_contracts::{
    BaseRerankConfig, EnvironmentRequest, Headers, MapCohereRerankParams, Params, ResponseTransform,
};
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;

use super::server;
use crate::api::rerank_routes::operations::{ProxyOperations, RerankContext};
use crate::app::inference::evals::tests::capture;
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;

struct ConversionClock(AtomicU64);

impl WrapperClock for ConversionClock {
    fn now(&self) -> DateTime<FixedOffset> {
        let millis = i64::try_from(self.0.load(Ordering::Relaxed)).unwrap();
        DateTime::from_timestamp_millis(millis)
            .unwrap()
            .fixed_offset()
    }

    fn monotonic(&self) -> Duration {
        Duration::from_millis(self.0.fetch_add(7, Ordering::Relaxed))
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
    operations
        .send_selected(&clock, call, &mut log)
        .await
        .unwrap();
    capture(upstream).await.unwrap();
    let Some(Json::Number(elapsed)) = log.model_call_details.get(DURATION_KEY) else {
        panic!("no provider time");
    };
    assert_eq!(
        elapsed.to_string().parse::<Decimal>().unwrap(),
        Decimal::from(7_u32)
    );
    assert_eq!(clock.0.load(Ordering::Relaxed), 314);
}
