mod model;
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_policy::competitor_enrich::settings::CompetitorSettings;
use betterlite_server_ops::policy_inspect_routes::PolicyInspectState;
use betterlite_server_ops::policy_inspect_routes::routes::routes as inspect_routes;
use betterlite_server_ops::policy_template_routes::{
    PolicyTemplateState, routes as template_routes,
};

use self::model::RouterCompetitorClient;
use super::routes::GuardrailRouteState;
use crate::app::inference::router_completion::router_completion;
use crate::state::ServerState;

// The plural resolver already matches the CRUD path /policies/{policy_id} in the auth admission table.
pub(crate) const PATHS: [&str; 6] = [
    "/policy/validate",
    "/policy/list",
    "/policy/info/{policy_name}",
    "/policy/test",
    "/policy/templates/enrich",
    "/policy/templates/enrich/stream",
];

pub fn mount(router: Router, state: &Arc<ServerState>, _routes: &GuardrailRouteState) -> Router {
    let runtime = &state.shared.policies;
    let inspection = PolicyInspectState {
        policies: Arc::clone(&runtime.policies),
        attachments: Arc::clone(&runtime.attachments),
        validator: runtime.validator.clone(),
        sync: runtime.persistence.as_ref().map(Arc::clone),
    };
    let sections = &state.config.sections;
    let enrichment = PolicyTemplateState {
        client: RouterCompetitorClient {
            router: Arc::clone(&state.shared.router),
            completion: router_completion(state)
                .map(|assembled| assembled.completion)
                .map_err(Arc::new),
        },
        settings: CompetitorSettings {
            max_competitor_names: sections.policy_engine.max_competitor_names,
            temperature: sections.policy_engine.competitor_temperature,
        },
        ping_interval: sections
            .assistant_keepalive
            // ast-grep-ignore: no-long-names - the config field retains the LiteLLM setting name
            .sse_keepalive_ping_interval_seconds
            .clone(),
    };
    router
        .merge(inspect_routes(inspection))
        .merge(template_routes(enrichment))
}
