mod embedder;
mod ingest;
mod ocr;
mod rerank;
mod search;
mod tests;

use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use axum::Router;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::rag::document::RAGIngestResponse;
use betterlite_config::tls::TlsPolicyError;
use betterlite_error::error::ErrorClass;
use betterlite_models::model_registration::JsonObject;
use betterlite_rag::bedrock_ingestion::client::clock::SystemClock;
use betterlite_rag::rag_ingest_entry::entry::IngestCall;
use betterlite_redact::error::RedactionError;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::rag_query_call::pipeline::{QueryAnswer, QueryRequest};
use thiserror::Error;

use self::ingest::ingest_deps;
use self::ocr::RouterOcr;
use self::rerank::{ProxyPricing, RagRerank};
use self::search::RagSearch;
use crate::api::rag_routes::services::{Calls, Native, Persistence};
use crate::api::rag_routes::{RagRoutes, StoreAccess, routes};
use crate::api::rerank_routes::direct::DirectRerank;
use crate::api::vector_management_read::database::PostgresVectorDatabase;
use crate::api::vector_search_routes::registry::Stores;
use crate::app::inference::chat_stream::ProxySlotRelease;
use crate::app::inference::chat_stream::logging::ChatRequestLogging;
use crate::app::inference::completion_target::targets::SdkAsyncTarget;
use crate::app::inference::completion_target::{Client, SetupError};
use crate::rag_ingest_store::postgres::PostgresVectorStoreRows;
use crate::rag_ingest_store::store::RagIngestStore;
use crate::state::ServerState;
use crate::state::central_auth_checks::build::GatewayCache;
use crate::state::shared::routed_stores;
use crate::stream_cleanup::cleanup::DisconnectCleanup;

#[derive(Debug, Error)]
enum MountError {
    // authorize answers the RegistryError itself before a call gets here
    #[error("the vector store access checks are not built")]
    Stores,
    #[error(transparent)]
    Completion(#[from] SetupError),
    #[error(transparent)]
    Redaction(#[from] RedactionError),
    #[error(transparent)]
    Tls(#[from] TlsPolicyError),
}

// a service the mount could not build: every RAG call answers its setup error after the key check
struct Unbuilt(MountError);

#[async_trait]
impl Calls for Unbuilt {
    async fn ingest(
        &self,
        _call: IngestCall,
        _data: JsonObject,
    ) -> Result<RAGIngestResponse, ErrorClass> {
        Err(plain_error(&self.0.to_string()))
    }

    async fn query(&self, _request: QueryRequest) -> Result<QueryAnswer, ErrorClass> {
        Err(plain_error(&self.0.to_string()))
    }
}

// app.include_router(rag_router): the four RAG paths inside the key layers, over the proxy's own services
pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let stores = Stores::new(state, routed_stores(state)).map(Arc::new);
    let built = match &stores {
        Ok(held) => native(state, held),
        Err(_failed) => Err(MountError::Stores),
    };
    let calls: Arc<dyn Calls> = match built {
        Ok(services) => Arc::new(services),
        Err(error) => {
            tracing::error!(%error, "the RAG services are not built, so every RAG call answers this error");
            Arc::new(Unbuilt(error))
        }
    };
    let access = stores.map(|held| StoreAccess {
        registry: Arc::clone(&state.shared.vector_stores),
        database: held.database.is_some(),
        cache: Arc::<GatewayCache>::clone(&held.cache),
        rows: Arc::<Stores>::clone(&held),
        permissions: Arc::<Stores>::clone(&held),
        teams: Arc::<TeamLookup>::clone(&held.teams),
        sessions: Arc::<UserLookup>::clone(&held.users),
    });
    router.merge(routes(RagRoutes {
        server: Arc::clone(state),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        calls,
        save: persistence(state),
        stores: access,
        cleanup: Arc::new(cleanup(state)),
    }))
}

// aingest and aquery over the proxy's router, client and stores
fn native(state: &Arc<ServerState>, stores: &Arc<Stores>) -> Result<Native, MountError> {
    Ok(Native {
        server: Arc::clone(state),
        ingestion: ingest_deps(state)?,
        ocr_router: Some(Arc::new(RouterOcr(Arc::clone(state)))),
        search: Arc::new(RagSearch {
            server: Arc::clone(state),
            stores: Arc::clone(stores),
        }),
        rerank: Arc::new(RagRerank {
            direct: DirectRerank::from_server(state),
            server: Arc::clone(state),
        }),
        pricing: Arc::new(ProxyPricing {
            server: Arc::clone(state),
        }),
        completion: Arc::new(SdkAsyncTarget {
            client: Arc::new(Client::from_server(state)?),
        }),
    })
}

// prisma_client: the ingest saves its store only when the proxy holds a database
fn persistence(state: &Arc<ServerState>) -> Option<Arc<dyn Persistence>> {
    let routed = routed_stores(state)?;
    let store = RagIngestStore {
        rows: Arc::new(PostgresVectorStoreRows {
            database: PostgresVectorDatabase::new(routed.writer),
        }),
        clock: Arc::new(SystemClock),
    };
    Some(Arc::new(store))
}

// select_data_generator's cleanup: the query ran no pre-call, so it holds no logging object and no slot
fn cleanup(state: &ServerState) -> DisconnectCleanup<UserAPIKeyAuth> {
    let tracker = state.shared.http.tracker.clone();
    DisconnectCleanup {
        logging: Arc::new(ChatRequestLogging {
            logged: None,
            tracker: tracker.clone(),
            now: SystemTime::now,
        }),
        slots: Arc::new(ProxySlotRelease {
            logging: Arc::clone(&state.shared.proxy_logging),
            call_id: String::new(),
        }),
        tracker,
        disable_streaming_logging: state.config.sections.streaming_logging.disable,
    }
}
