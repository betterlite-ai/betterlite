use std::sync::Arc;

use axum::Json;
use axum::http::StatusCode;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_core::api::claude_skill_write::SearchPage;
use betterlite_core::skills::search::{
    HostedSkillSearchRequest, SkillSearchIndex, SkillSearchOutcome, SkillSearchRuntime,
    search_hosted_skills,
};
use betterlite_core::skills::store::{HostedSkillStore, StoreError};
use serde::Serialize;

use super::error::WriteError;
use crate::app::inference::router_calls::embedder::{RouterEmbedder, router_embedder};
use crate::app::spend::cli_writer_store;
use crate::management_effects::wrapper::default_management_auth;
use crate::proxy_logging::adapters::skills::repository::OwnedSkillRepository;
use crate::server::chat_setup::vertex_embedding::media_clock;
use crate::state::ServerState;

pub type SearchAnswer = Result<Json<SearchPage>, WriteError>;

pub struct SkillSearch {
    pub(super) store: Result<HostedSkillStore<OwnedSkillRepository>, Arc<StoreError>>,
    index: SkillSearchIndex,
    router: Option<RouterEmbedder>,
    pub(super) model: Option<String>,
}

impl SkillSearch {
    #[must_use]
    pub fn new(state: &Arc<ServerState>) -> Self {
        let next_id = state.executor.next_id;
        let repository = OwnedSkillRepository::new(cli_writer_store(state));
        let store = HostedSkillStore::new(
            repository,
            Arc::new(move || next_id().to_string()),
            media_clock(),
        )
        .map_err(Arc::new);
        let model = state
            .config
            .sections
            .claude_skill_write
            .skill_search_embedding_model
            .clone();
        let router = model.as_ref().and_then(|_| {
            router_embedder(state)
                .inspect_err(|error| tracing::warn!(%error,"skill search router unavailable"))
                .ok()
        });
        Self {
            store,
            index: SkillSearchIndex::default(),
            router,
            model,
        }
    }

    pub async fn run(
        &self,
        caller: &Principal,
        provider: Option<&str>,
        query: &str,
        top_k: usize,
    ) -> SearchAnswer {
        let store = self.store.as_ref().map_err(Arc::clone)?;
        let key = default_management_auth(caller.source_key.0.as_ref())?;
        let embedder = self
            .router
            .as_ref()
            .zip(self.model.as_deref())
            .map(|(router, model)| router.embedder(model, key));
        let mut runtime = SkillSearchRuntime {
            embedder: None,
            embedding_model: self.model.as_deref(),
            index: &self.index,
        };
        if let Some(bound) = &embedder {
            runtime.embedder = Some(bound);
        }
        let request = HostedSkillSearchRequest {
            custom_llm_provider: provider,
            query,
            top_k,
            runtime,
        };
        let outcome = search_hosted_skills(store, Some(caller), request).await?;
        search_response(outcome)
    }
}

#[derive(Debug, Serialize)]
pub struct SearchDetail {
    pub error: &'static str,
    pub message: String,
}

pub(super) fn search_response(outcome: SkillSearchOutcome) -> SearchAnswer {
    let (status, error, message) = match outcome {
        SkillSearchOutcome::Hits(hits) => return Ok(Json(SearchPage::try_from(hits)?)),
        SkillSearchOutcome::UnsupportedProvider { reason } => (
            StatusCode::BAD_REQUEST,
            "skill_search_unsupported_provider",
            reason,
        ),
        SkillSearchOutcome::NotConfigured { reason } => (
            StatusCode::BAD_REQUEST,
            "skill_search_not_configured",
            reason,
        ),
        SkillSearchOutcome::EmbeddingFailed { reason } => (
            StatusCode::SERVICE_UNAVAILABLE,
            "skill_search_unavailable",
            reason,
        ),
    };
    Err(WriteError::Search {
        status,
        detail: SearchDetail { error, message },
    })
}
