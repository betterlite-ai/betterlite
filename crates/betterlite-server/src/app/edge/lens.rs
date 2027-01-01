pub mod billing;
pub mod chat;
pub mod database;
pub mod keys;
pub mod ports;
pub mod worker_call;

mod tests;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::middleware::from_fn;
use betterlite_db::lens_repository::repository::LensRepository;
use betterlite_logging::clickhouse::clickhouse_logging::context::LensAnalysis;
use betterlite_server_mcp::lens_access::state::LensRoutesState;
use betterlite_server_mcp::lens_billing::completion::Billing;
use betterlite_server_mcp::lens_worker_routes::WorkerRoutesState;
use betterlite_server_mcp::lens_worker_routes::model::Inference;
use betterlite_server_mcp::{lens_admin_routes, lens_worker_routes};
use betterlite_tokenizer::count::Counter;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysError, SysRng};

use self::billing::{BudgetRelease, Identities, JobAuthorizer, TrustedClientIp};
use self::chat::LoopbackChat;
use self::database::PoolDatabase;
use self::keys::StoreKeys;
use self::ports::{ProviderCosts, RandomIds, RouterModels, RouterPrices, SystemClock};
use self::worker_call::bound_worker_call;
use crate::passthrough_runtime::cost::slot_costs::SlotCosts;
use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::with_request_timeout;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;

// lens.state: the Postgres repository when a pool is configured, no trace storage, and the router read per call
pub(crate) fn routes_state(
    server: &Arc<ServerState>,
) -> Result<LensRoutesState<PoolDatabase>, SysError> {
    let ids = RandomIds {
        rng: Mutex::new(StdRng::try_from_rng(&mut SysRng)?),
    };
    let pool = server
        .shared
        .db
        .as_ref()
        .and_then(|store| store.pool.clone());
    let repository = pool.map(|pool| LensRepository {
        database: PoolDatabase { pool },
    });
    // a router installed after the mount answers the next call, and no router answers no names, as LiteLLM's None does
    let models = RouterModels {
        router: Arc::clone(&server.shared.router),
    };
    let keys = StoreKeys {
        server: Arc::clone(server),
    };
    Ok(LensRoutesState {
        repository: repository.map(Arc::new),
        storage: None,
        models: Some(Arc::new(models)),
        keys: Arc::new(keys),
        clock: Arc::new(SystemClock),
        ids: Arc::new(ids),
    })
}

// the 16 administration routes, which sit behind user_api_key_auth
pub(crate) fn admin_router(server: &Arc<ServerState>) -> Option<Router> {
    let state = routes_state(server)
        .inspect_err(|error| tracing::error!(%error, "the Lens routes are not mounted"))
        .ok()?;
    Some(with_request_timeout(lens_admin_routes::router(state)))
}

// the authorizer parks the identity it admitted, and the chat runner takes it for the same request
fn billing(server: &Arc<ServerState>, chat: Router) -> Billing {
    let identities = Arc::new(Identities::default());
    let authorizer = JobAuthorizer {
        server: Arc::clone(server),
        identities: Arc::clone(&identities),
    };
    let runner = LoopbackChat {
        chat,
        server: Arc::clone(server),
        identities,
    };
    let releaser = BudgetRelease {
        releaser: server.shared.budget.releaser(),
    };
    let client_ip = TrustedClientIp {
        settings: Arc::clone(&server.trusted_network.settings),
    };
    Billing {
        authorizer: Arc::new(authorizer),
        runner: Arc::new(runner),
        releaser: Arc::new(releaser),
        client_ip: Arc::new(client_ip),
    }
}

pub(crate) fn inference(
    server: &Arc<ServerState>,
    routes: &LensRoutesState<PoolDatabase>,
    chat: Router,
    counter: Arc<Counter>,
) -> Inference {
    let router = Arc::clone(&server.shared.router);
    let costs = SlotCosts {
        server: Arc::clone(server),
        counter: Arc::new(TokenizerCounter { counter }),
    };
    Inference {
        billing: Arc::new(billing(server, chat)),
        keys: Arc::clone(&routes.keys),
        models: Arc::new(RouterModels {
            router: Arc::clone(&router),
        }),
        prices: Arc::new(RouterPrices { router }),
        costs: Arc::new(ProviderCosts { costs }),
        clock: Arc::new(SystemClock),
        // the ClickHouse spend logger builds its own marker at startup, so this scope reaches no spend row yet
        lens_analysis: LensAnalysis::default(),
    }
}

// the seven worker routes, which check only the worker's own bearer token
pub(crate) fn worker_router(server: &Arc<ServerState>) -> Option<Router> {
    let routes = routes_state(server)
        .inspect_err(|error| tracing::error!(%error, "the Lens worker routes are not mounted"))
        .ok()?;
    let include_call_id = server
        .config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body;
    let calls = server
        .chat_calls()
        .inspect_err(|error| tracing::error!(%error, "the Lens worker routes are not mounted"))
        .ok()?;
    let counter = Arc::clone(&calls.counter);
    let chat = chat_routes_with_call_id(calls, include_call_id)
        .inspect_err(|error| tracing::error!(%error, "the Lens worker routes are not mounted"))
        .ok()?;
    let inference = inference(server, &routes, chat, counter);
    let workers = lens_worker_routes::router(WorkerRoutesState { routes, inference });
    Some(workers.layer(from_fn(bound_worker_call)))
}
