#![cfg(test)]

use super::Ranking;
use crate::api::rerank_operations::logging::logging_state;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::api::rerank_provider_plan::call::ReturnDocuments;
use betterlite_core::api::rerank_provider_plan::dispatch::{
    OptionsRequest, Params, RerankOperations, SendRequest,
};
use betterlite_core::api::rerank_provider_plan::selection::SelectedConfig;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Extra;
use betterlite_openai::api::rerank_contracts::records::RerankDocument;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_redact::secret::Redactor;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::vertex_interactions::mint::ProjectOnlyMint;
use http::HeaderMap;
use std::collections::BTreeMap;
use std::time::Duration;

struct Discovery;
impl TranscriptionTransport for Discovery {
    async fn send(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        assert_eq!(
            request.url.as_str(),
            "https://discoveryengine.googleapis.com/v1/projects/project-id/locations/global/rankingConfigs/default_ranking_config:rank"
        );
        assert_eq!(
            request.headers.get("authorization").unwrap(),
            "Bearer override"
        );
        assert_eq!(
            request.headers.get("x-goog-user-project").unwrap(),
            "project-id"
        );
        assert_eq!(request.deadline, Duration::from_secs(2));
        let RequestBody::Json(body) = request.body else {
            panic!("expected rank request");
        };
        let text = String::from_utf8(body).unwrap();
        assert!(text.contains(r#""topN":1"#));
        assert!(text.contains(r#""title":"garden flowers""#));
        assert!(text.contains(r#""ignoreRecordDetailsInResponse":true"#));
        Ok(UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: br#"{"records":[{"id":"0","score":0.8}]}"#.to_vec(),
        })
    }
}
#[tokio::test]
async fn rerank_uses_global_target() {
    let settings = VertexSettings::default();
    let mint = ProjectOnlyMint {
        project: "project-id".to_owned(),
    };
    let rank = Ranking {
        settings: &settings,
        params: VertexParams::default(),
        mint: &mint,
        transport: &Discovery,
        timeout: Duration::from_secs(4),
    };
    let documents = [RerankDocument::Text("garden flowers".to_owned())];
    let model = "semantic-ranker-default@latest";
    let config = SelectedConfig::VertexAi;
    let provider = "vertex_ai";
    let query = "plants";
    let top_n = Some(1);
    let return_documents = ReturnDocuments::Value(false);
    let mapped = rank
        .map_options(OptionsRequest {
            model,
            config,
            query,
            documents: &documents,
            top_n,
            return_documents,
            drop_params: false,
            custom_llm_provider: Some(provider),
            rank_fields: None,
            max_chunks_per_doc: None,
            max_tokens_per_doc: None,
            instruction: None,
            non_default_params: &mut Params::new(),
        })
        .unwrap();
    let mut log = logging_state(
        &Redactor::new(4).unwrap(),
        "arerank",
        model,
        "call",
        &Extra::new(),
    )
    .unwrap();
    let request = SendRequest {
        model,
        config,
        provider,
        query,
        documents: &documents,
        optional_params: &mapped,
        litellm_params: &Params::new(),
        generic_params: &Params::new(),
        api_key: None,
        api_base: Some("https://unused.test"),
        headers: &BTreeMap::from([(
            String::from("Authorization"),
            String::from("Bearer override"),
        )]),
        timeout_seconds: Some(2.0_f64),
        is_async: true,
        top_n,
        return_documents,
        rank_fields: None,
        max_chunks_per_doc: None,
        max_tokens_per_doc: None,
        instruction: None,
    };
    let reply = rank.send(request, &mut log).await.unwrap();
    assert_eq!(reply.results.unwrap().first().unwrap().index, 0);
    assert!(reply.id.unwrap().starts_with("vertex_ai_rerank_"));
}
