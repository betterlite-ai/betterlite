mod ports;
mod tests;

use std::sync::{Arc, Mutex};

use axum::Router;
use betterlite_db::lens_repository::database::StoreDatabase;
use betterlite_db::lens_repository::repository::LensRepository;
use betterlite_server_mcp::lens_access::state::LensRoutesState;
use betterlite_server_mcp::lens_admin_routes::router as admin_router;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};

use self::ports::{IdentityKeys, RandomIds, RouterModelNames, SystemClock};
use crate::state::ServerState;

// lens_router's paths, which LiteLLM serves behind user_api_key_auth; the route table admits each one
pub const ADMIN_PATHS: [&str; 13] = [
    "/lens",
    "/lens/activity/available",
    "/lens/agents",
    "/lens/preview/sample",
    "/lens/workers/register",
    "/lens/workers/{worker_id}/billing-key",
    "/lens/workers/{worker_id}",
    "/lens/{lens_id}",
    "/lens/{lens_id}/runs",
    "/lens/{lens_id}/runs/{job_id}",
    "/lens/{lens_id}/cancel",
    "/lens/{lens_id}/findings/{finding_id}",
    "/lens/{lens_id}/executions/{execution_id}",
];

// the worker token needs a generator the operating system seeded, so without a seed the routes stay off
pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let seeded = StdRng::try_from_rng(&mut SysRng).inspect_err(|error| {
        tracing::error!(%error, "no random seed, so the Lens routes stay unmounted");
    });
    let Ok(generator) = seeded else {
        return router;
    };
    router.merge(admin_router(admin_state(state, generator)))
}

// endpoints.py reads prisma_client and llm_router per request; no task builds the ClickHouse Lens storage yet
fn admin_state(state: &Arc<ServerState>, generator: StdRng) -> LensRoutesState<StoreDatabase> {
    let repository = state.shared.db.as_ref().map(|store| {
        Arc::new(LensRepository {
            database: StoreDatabase {
                store: Arc::clone(store),
            },
        })
    });
    LensRoutesState {
        repository,
        storage: None,
        models: Some(Arc::new(RouterModelNames {
            handle: Arc::clone(&state.shared.router),
        })),
        keys: Arc::new(IdentityKeys {
            server: Arc::clone(state),
        }),
        clock: Arc::new(SystemClock),
        ids: Arc::new(RandomIds {
            generator: Mutex::new(generator),
        }),
    }
}
