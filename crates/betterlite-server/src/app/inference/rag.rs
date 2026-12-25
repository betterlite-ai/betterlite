mod embedder;
mod ingest;
mod rerank;
mod search;
mod tests;

use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use axum::Router;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::tls::TlsPolicyError;
use betterlite_rag::bedrock_ingestion::client::clock::SystemClock;
use betterlite_redact::error::RedactionError;
use thiserror::Error;

use self::ingest::ingest_deps;
use self::rerank::{ProxyPricing, RagRerank};
use self::search::RagSearch;
use crate::api::rag_routes::services::{Native, Persistence};
use crate::api::rag_routes::{RagRoutes, StoreAccess, routes};
use crate::api::rerank_routes::direct::DirectRerank;
use crate::api::vector_management_read::database::PostgresVectorDatabase;
use crate::api::vector_search_routes::registry::{RegistryError, Stores, load_registry};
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
    #[error(transparent)]
    Stores(#[from] RegistryError),
    #[error(transparent)]
    Completion(#[from] SetupError),
    #[error(transparent)]
    Redaction(#[from] RedactionError),
    #[error(transparent)]
    Tls(#[from] TlsPolicyError),
}

// app.include_router(rag_router): the four RAG paths inside the key layers, over the proxy's own services
pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    match rag_routes(state) {
        Ok(rag) => router.merge(routes(rag)),
        Err(error) => {
            tracing::error!(%error, "the RAG routes are not mounted");
            router
        }
    }
}

fn rag_routes(state: &Arc<ServerState>) -> Result<RagRoutes, MountError> {
    seed_registry(state)?;
    let stores = Arc::new(Stores::new(state, routed_stores(state))?);
    let calls = native(state, &stores)?;
    Ok(RagRoutes {
        server: Arc::clone(state),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        calls: Arc::new(calls),
        save: persistence(state),
        stores: StoreAccess {
            registry: Arc::clone(&state.shared.vector_stores),
            database: stores.database.is_some(),
            cache: Arc::<GatewayCache>::clone(&stores.cache),
            rows: Arc::<Stores>::clone(&stores),
            permissions: Arc::<Stores>::clone(&stores),
            teams: Arc::<TeamLookup>::clone(&stores.teams),
            sessions: Arc::<UserLookup>::clone(&stores.users),
        },
        cleanup: Arc::new(cleanup(state)),
    })
}

// B9998 loads shared.vector_stores at startup; until it does, the config's registry fills the empty slot once
fn seed_registry(state: &ServerState) -> Result<(), RegistryError> {
    let slot = &state.shared.vector_stores.stores;
    let mut held = slot.write().unwrap_or_else(PoisonError::into_inner);
    if held.is_none() {
        let (registry, _credentials) = load_registry(state)?;
        *held = Some(registry);
    }
    Ok(())
}

// aingest and aquery over the proxy's router, client and stores; Router.aocr is not built, so OCR runs natively
fn native(state: &Arc<ServerState>, stores: &Arc<Stores>) -> Result<Native, MountError> {
    Ok(Native {
        server: Arc::clone(state),
        ingestion: ingest_deps(state)?,
        ocr_router: None,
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
