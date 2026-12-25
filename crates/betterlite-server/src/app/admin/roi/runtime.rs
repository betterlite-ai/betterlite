use std::sync::Arc;

use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_roi::settings::ROISettings;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use chrono::Utc;
use url::{ParseError, Url};
use uuid::Uuid;

use super::capabilities::ServerCapabilities;
use super::catalog::LiveRouter;
use super::gateway::{GatewayTransport, RoiTransport};
use crate::roi_connections::completion_caller::completion_caller;
use crate::roi_connections::state::RoiConnectionsState;
use crate::roi_github::client::GitHub;
use crate::roi_routes::ports::{CompletionFactory, SpendReaderFactory};
use crate::roi_routes::state::RoiRouteState;
use crate::roi_routes::store::DatabaseSyncStoreSource;
use crate::roi_settings::repository::{DatabaseSettingsRepository, SettingsRepository};
use crate::roi_settings::state::RoiSettingsState;
use crate::roi_spend::{PostgresSpendReader, SpendReads};
use crate::roi_sync::manager::SyncManager;
use crate::roi_sync::ports::{GitHubFactory, SyncClock, UuidSource};
use crate::state::ServerState;
use crate::utility_routes::UtilityRouteError;
use crate::utility_routes::metadata::MetadataState;

// the address LiteLLM's estimator posts to over its ASGITransport; the in-process gateway reads only the path
const GATEWAY_BASE: &str = "http://litellm.internal";

// the two steps that keep the ROI routes from mounting when they fail
#[derive(Debug, thiserror::Error)]
pub(super) enum RoiMountError {
    #[error("the estimator gateway address {base} does not parse: {source}")]
    Gateway {
        base: &'static str,
        #[source]
        source: ParseError,
    },
    #[error("the capability tables did not load: {0}")]
    Capabilities(#[from] UtilityRouteError),
}

// the three ROI routers' states over one set of ports, as LiteLLM's module globals hold them
pub(super) struct RoiRuntime {
    pub(super) route_state: RoiRouteState,
    pub(super) settings: RoiSettingsState,
    pub(super) connections: RoiConnectionsState<RoiTransport>,
}

impl RoiRuntime {
    pub(super) fn build(state: &ServerState) -> Result<Self, RoiMountError> {
        let shared = &state.shared;
        let repository = shared.db.as_ref().map(|db| -> Arc<dyn SettingsRepository> {
            Arc::new(DatabaseSettingsRepository {
                store: Arc::clone(db),
                availability: Availability::default(),
            })
        });
        let settings = RoiSettingsState {
            repository,
            catalog: Some(Arc::new(LiveRouter {
                handle: Arc::clone(&shared.router),
            })),
            cipher: Arc::new(StoredCipher {
                settings: state.config.general_settings.cipher.clone(),
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            }),
        };
        let connections = RoiConnectionsState {
            repository: settings.repository.clone(),
            catalog: settings.catalog.clone(),
            cipher: Arc::clone(&settings.cipher),
            master_key: state.config.general_settings.master_key.clone(),
            http: RoiTransport::Gateway(GatewayTransport {
                app: Arc::clone(&shared.roi_gateway),
            }),
            github_transport: Some(RoiTransport::Outbound(Box::new(shared.http.clone()))),
            gateway_base: Url::parse(GATEWAY_BASE).map_err(|source| RoiMountError::Gateway {
                base: GATEWAY_BASE,
                source,
            })?,
        };
        Ok(Self {
            route_state: route_state(state, &settings, &connections)?,
            settings,
            connections,
        })
    }
}

// B8588's routes over the settings ports, the one SyncManager, the database sync store and the spend reads
fn route_state(
    state: &ServerState,
    settings: &RoiSettingsState,
    connections: &RoiConnectionsState<RoiTransport>,
) -> Result<RoiRouteState, UtilityRouteError> {
    // a proxy without a database answers db_not_connected from a store with no pool
    let store = state
        .shared
        .db
        .as_ref()
        .map_or_else(|| Arc::new(PostgresStore { pool: None }), Arc::clone);
    let reads = PostgresStore::clone(&store);
    let spend_reader: SpendReaderFactory = Arc::new(move || -> Arc<dyn SpendReads> {
        Arc::new(PostgresSpendReader {
            store: reads.clone(),
        })
    });
    let gateway = connections.clone();
    let completions: CompletionFactory =
        Arc::new(move |roi_settings: &ROISettings| completion_caller(roi_settings, &gateway));
    let clock: SyncClock = Arc::new(Utc::now);
    let next_id: UuidSource = Arc::new(Uuid::new_v4);
    Ok(RoiRouteState {
        repository: settings.repository.clone(),
        cipher: Arc::clone(&settings.cipher),
        catalog: settings.catalog.clone(),
        sync_store: Arc::new(DatabaseSyncStoreSource { store }),
        manager: Arc::new(sync_manager(
            state,
            Arc::clone(&clock),
            Arc::clone(&next_id),
        )?),
        clock,
        spend_reader,
        completion_caller: completions,
        next_id,
    })
}

// the process's one SyncManager, whose GitHub calls go out through the proxy's client
fn sync_manager(
    state: &ServerState,
    clock: SyncClock,
    next_id: UuidSource,
) -> Result<SyncManager<ProxiedClient>, UtilityRouteError> {
    let outbound = state.shared.http.clone();
    let factory: GitHubFactory<ProxiedClient> = Arc::new(
        move |settings: &ROISettings, transport: Option<ProxiedClient>| {
            GitHub::new(settings, transport.unwrap_or_else(|| outbound.clone()))
        },
    );
    let capabilities = ServerCapabilities {
        metadata: MetadataState::build(
            &state.config,
            Arc::clone(&state.executor.bundled_catalog),
            None,
        )?,
        credentials: SelfHostedCredentials::from_config(&state.config),
        client: state.shared.client.clone(),
    };
    Ok(SyncManager::new(
        factory,
        clock,
        next_id,
        Arc::new(capabilities),
    ))
}
