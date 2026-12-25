#![cfg(test)]

use super::Ranking;
use crate::api::rerank_operations::logging::logging_state;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::api::rerank_provider_plan::call::ReturnDocuments;
use betterlite_core::api::rerank_provider_plan::dispatch::{
    OptionsRequest, Params, RerankOperations as _, SendRequest,
};
use betterlite_core::api::rerank_provider_plan::selection::SelectedConfig;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Extra;
use betterlite_openai::api::rerank_contracts::records::RerankDocument;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_redact::secret::Redactor;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::vertex_interactions::mint::ProjectOnlyMint;
use http::HeaderMap;
use std::collections::BTreeMap;
use std::future::ready;
use std::time::Duration;
use uuid::Uuid;

struct Discovery;
impl TranscriptionTransport for Discovery {
    async fn send(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        ready(()).await;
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
struct RankFixture {
    settings: VertexSettings,
    mint: ProjectOnlyMint,
    transport: Discovery,
}

fn rank_fixture() -> RankFixture {
    RankFixture {
        settings: VertexSettings::default(),
        mint: ProjectOnlyMint {
            project: "project-id".to_owned(),
        },
        transport: Discovery,
    }
}

impl RankFixture {
    fn rank(&self) -> Ranking<'_, Discovery> {
        Ranking {
            settings: &self.settings,
            params: VertexParams::default(),
            mint: &self.mint,
            transport: &self.transport,
            timeout: Duration::from_secs(4),
            new_id: fixed_rank_id,
        }
    }
}

fn fixed_rank_id() -> Uuid {
    Uuid::from_u128(42)
}

fn mapped_options(rank: &Ranking<'_, Discovery>, documents: &[RerankDocument]) -> Params {
    rank.map_options(OptionsRequest {
        model: "semantic-ranker-default@latest",
        config: SelectedConfig::VertexAi,
        query: "plants",
        documents,
        top_n: Some(1),
        return_documents: ReturnDocuments::Value(false),
        drop_params: false,
        custom_llm_provider: Some("vertex_ai"),
        rank_fields: None,
        max_chunks_per_doc: None,
        max_tokens_per_doc: None,
        instruction: None,
        non_default_params: &mut Params::new(),
    })
    .unwrap()
}

fn rank_log() -> LoggingState {
    logging_state(
        &Redactor::new(4).unwrap(),
        "arerank",
        "semantic-ranker-default@latest",
        "call",
        &Extra::new(),
    )
    .unwrap()
}

#[tokio::test]
async fn rerank_uses_global_target() {
    let fixture = rank_fixture();
    let rank = fixture.rank();
    let documents = [RerankDocument::Text("garden flowers".to_owned())];
    let mapped = mapped_options(&rank, &documents);
    let mut log = rank_log();
    let request = SendRequest {
        config: SelectedConfig::VertexAi,
        provider: "vertex_ai",
        model: "semantic-ranker-default@latest",
        query: "plants",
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
        top_n: Some(1),
        return_documents: ReturnDocuments::Value(false),
        rank_fields: None,
        max_chunks_per_doc: None,
        max_tokens_per_doc: None,
        instruction: None,
    };
    let reply = rank.send(request, &mut log).await.unwrap();
    assert_eq!(reply.results.unwrap().first().unwrap().index, 0);
    assert_eq!(
        reply.id.as_deref(),
        Some("vertex_ai_rerank_00000000-0000-0000-0000-00000000002a")
    );
}
