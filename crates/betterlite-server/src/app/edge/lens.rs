mod billing;
mod catalog;
mod chat;
mod ports;
mod tests;

use std::sync::{Arc, Mutex};

use axum::Router;
use betterlite_db::lens_repository::database::StoreDatabase;
use betterlite_db::lens_repository::repository::LensRepository;
use betterlite_logging::clickhouse::clickhouse_logging::context::LensAnalysis;
use betterlite_server_mcp::lens_access::state::LensRoutesState;
use betterlite_server_mcp::lens_admin_routes::router as admin_router;
use betterlite_server_mcp::lens_billing::completion::Billing;
use betterlite_server_mcp::lens_worker_routes::model::Inference;
use betterlite_server_mcp::lens_worker_routes::{WorkerRoutesState, router as worker_router};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};

use self::billing::{KeyJobs, McpClientIp, UnboundRelease};
use self::catalog::{ModelPrices, RouterDeployments};
use self::chat::ServerChat;
use self::ports::{IdentityKeys, RandomIds, RouterModelNames, SystemClock};
use crate::passthrough_runtime::cost::slot_costs::SlotCosts;
use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::ServerError;
use crate::spend::estimates::counter::TokenizerCounter;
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
fn seeded_generator() -> Option<StdRng> {
    StdRng::try_from_rng(&mut SysRng)
        .inspect_err(|error| {
            tracing::error!(%error, "no random seed, so the Lens routes stay unmounted");
        })
        .ok()
}

pub fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let Some(generator) = seeded_generator() else {
        return router;
    };
    router.merge(admin_router(admin_state(state, generator)))
}

// the worker routes check their own bearer in worker_auth, so they sit outside the key layer
pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    let Some(generator) = seeded_generator() else {
        return router;
    };
    let include_call_id = state
        .config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body;
    let chat = state
        .chat_calls()
        .map_err(ServerError::from)
        .and_then(|calls| {
            let routes = chat_routes_with_call_id(Arc::clone(&calls), include_call_id)?;
            Ok((routes, calls))
        });
    let (routes, calls) = match chat {
        Ok(pair) => pair,
        Err(error) => {
            tracing::error!(%error, "no chat pipeline, so the Lens worker routes stay unmounted");
            return router;
        }
    };
    let worker = WorkerRoutesState {
        routes: admin_state(state, generator),
        inference: inference(state, routes, &calls),
    };
    router.merge(worker_router(worker))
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

// lens/billing.py complete: B052's key auth, the proxy's chat route, B3003's release and B743's client address
fn billing_ports(state: &Arc<ServerState>, chat: Router) -> Billing {
    Billing {
        authorizer: Arc::new(KeyJobs {
            server: Arc::clone(state),
        }),
        runner: Arc::new(ServerChat {
            server: Arc::clone(state),
            chat,
        }),
        releaser: Arc::new(UnboundRelease {
            releaser: state.shared.budget.releaser(),
        }),
        client_ip: Arc::new(McpClientIp {
            server: Arc::clone(state),
        }),
    }
}

// lens_inference.analyze's ports; the ClickHouse logger builds its own Lens context, so this one marks no rows yet
fn inference(state: &Arc<ServerState>, chat: Router, calls: &ChatCalls) -> Inference {
    Inference {
        billing: Arc::new(billing_ports(state, chat)),
        keys: Arc::new(IdentityKeys {
            server: Arc::clone(state),
        }),
        models: Arc::new(RouterDeployments {
            handle: Arc::clone(&state.shared.router),
        }),
        prices: Arc::new(ModelPrices {
            server: Arc::clone(state),
        }),
        costs: Arc::new(SlotCosts {
            server: Arc::clone(state),
            counter: Arc::new(TokenizerCounter {
                counter: Arc::clone(&calls.counter),
            }),
        }),
        clock: Arc::new(SystemClock),
        lens_analysis: LensAnalysis::default(),
    }
}
