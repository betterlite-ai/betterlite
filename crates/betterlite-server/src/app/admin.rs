pub mod config;
pub mod debugging;
pub mod models;
pub mod prompts;
pub mod public_hubs;
pub mod roi;
pub mod search_usage;
pub mod urls;
pub mod usage_chat;

use std::future::{Ready, ready};
use std::sync::Arc;

use axum::{Extension, Router};
use betterlite_config::loader::startup::process_environment;

use crate::app::edge;
use crate::routes::with_request_timeout;
use crate::state::ServerState;

use self::usage_chat::mount_usage_chat;

#[cfg_attr(test, mutants::skip)]
pub fn mount(mut router: Router, state: &Arc<ServerState>) -> Router {
    router = debugging::mount(router, state);
    router = config::mount_config(router, state);
    router = models::mount_models(router, state, &edge::docs_urls(&process_environment()));
    router = prompts::mount_prompts(router, state);
    router = roi::mount_roi(router, state);
    search_usage::mount_search_usage(router, state)
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    // The route table omits usage chat, so it installs the same key check directly, like spend analytics.
    let guarded = with_request_timeout(mount_usage_chat(Router::new(), state))
        .layer(Extension(Arc::clone(state)));
    let public = with_request_timeout(config::settings::routes(state).public.clone());
    public_hubs::mount_public(router.merge(guarded).merge(public), state)
}

#[cfg_attr(test, mutants::skip)]
pub fn start(_state: &Arc<ServerState>) -> Ready<()> {
    // the area owner fills this startup step
    ready(())
}
