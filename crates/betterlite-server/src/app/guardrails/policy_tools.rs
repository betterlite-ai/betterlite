mod agent_chat;
pub(crate) mod completion;
mod decisions;
mod embedder;
mod tests;

use std::collections::BTreeMap;
use std::future::{Ready, ready};
use std::panic::Location;
use std::sync::Arc;

use axum::Router;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::team_repository::repository::TeamTable;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::rubrik_delivery::clock::{Clock as _, SystemClock as UnixClock};
use betterlite_server_guardrails::guardrail_dispatch::router_kinds::completion::GuardCompletion;
use betterlite_server_guardrails::guardrail_dispatch::semantic::GuardEmbedder;
use betterlite_server_guardrails::guardrails::pipeline_executor::executor::PipelineExecutor;
use betterlite_server_guardrails::pipeline_test_route::router::{
    InstalledExecutor, PipelineTestState, router as pipeline_test_routes,
};
use betterlite_server_management::management_effects::wrapper::SystemClock;
use betterlite_server_ops::attachment_impact::estimate::{AttachmentImpact, row_limit_from_env};
use betterlite_server_ops::attachment_impact::route::routes as impact_routes;
use betterlite_server_ops::policy_catalog_routes::production_routes;
use betterlite_server_ops::policy_compliance_routes::error::ComplianceFailure;
use betterlite_server_ops::policy_compliance_routes::routes::{
    ComplianceState, routes as compliance_routes,
};
use betterlite_server_ops::template_preview::route::routes as preview_routes;
use betterlite_server_ops::template_preview::run::TemplatePreview;

use self::agent_chat::RouterAgentChat;
use self::completion::RouterGuardCompletion;
use self::embedder::RouterGuardEmbedder;
use super::routes::GuardrailRouteState;
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::app::inference::router_calls::embedder::router_embedder;
use crate::app::inference::router_completion::router_completion;
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_logging::stream_guardrails::stream_parts;
use crate::state::ServerState;

const ROW_LIMIT: &str = "MAX_POLICY_ESTIMATE_IMPACT_ROWS";

// the hooks service installs its executor in callbacks::start, after the routes mount, so the route reads it per request
struct InstalledPipelines {
    logging: Arc<ProxyLogging>,
}

impl InstalledExecutor for InstalledPipelines {
    fn executor(&self) -> Option<Arc<PipelineExecutor>> {
        stream_parts(&self.logging).map(|parts| Arc::clone(&parts.pipelines.executor))
    }
}

// estimate_attachment_impact reads the key and team tables, so it needs the proxy's database
fn attachment_impact(
    state: &ServerState,
    routes: &GuardrailRouteState,
) -> Option<AttachmentImpact> {
    let store = &routes.policies.as_ref()?.client.store;
    let pool = store.pool.as_ref()?;
    let configured = state.shared.environment.get(ROW_LIMIT).map(String::as_str);
    let row_limit = row_limit_from_env(configured)
        .inspect_err(|error| tracing::error!(%error, "attachment impact estimates are off"))
        .ok()?;
    Some(AttachmentImpact::new(pool, &TeamTable { store }, row_limit))
}

// handle_exception_on_proxy for what escapes test_policies_and_guardrails
fn compliance_exception(
    failure: ComplianceFailure,
    location: &'static Location<'static>,
    notices: &BugReportNotices,
) -> ProxyException {
    let message = failure.to_string();
    let caught = match failure {
        ComplianceFailure::Http { status, detail } => CaughtException::Http(HttpFailure {
            status_code: status,
            detail,
        }),
        ComplianceFailure::Proxy(exception) => CaughtException::Proxy(*exception),
        ComplianceFailure::Messages(_)
        | ComplianceFailure::Guardrail(_)
        | ComplianceFailure::Compiler(_)
        | ComplianceFailure::Auth(_) => CaughtException::Failure(FailureFacts {
            message: &message,
            exception_type: "Exception",
            status_code: None,
            param: None,
            database_error: None,
            location,
        }),
    };
    handle_exception_on_proxy(caught, None, notices, None)
}

fn compliance_state(state: &Arc<ServerState>) -> ComplianceState {
    let classes = &state.shared.guardrails.classes;
    let guardrails = Arc::clone(classes);
    let notices = Arc::clone(&state.proxy_diagnostics.notices);
    ComplianceState {
        policies: Arc::clone(&state.shared.policy_registry),
        guardrails,
        chat: Arc::new(RouterAgentChat {
            completion: router_completion(state).map_err(Arc::new),
        }),
        host: Arc::clone(&classes.custom_code().module),
        code_clock: || UnixClock.now_unix(),
        tracker: state.shared.http.tracker.clone(),
        clock: Arc::new(SystemClock),
        handle_exception_on_proxy: Arc::new(
            move |failure: ComplianceFailure, location: &'static Location<'static>| {
                compliance_exception(failure, location, &notices)
            },
        ),
    }
}

pub fn mount(
    router: Router,
    state: &Arc<ServerState>,
    route_state: &GuardrailRouteState,
) -> Router {
    let classes = &state.shared.guardrails.classes;
    let notices = Arc::clone(&state.proxy_diagnostics.notices);
    let preview = preview_routes(
        TemplatePreview(Arc::clone(classes)),
        Arc::new(move |message: &str, location: &'static Location<'static>| {
            let failure = FailureFacts {
                message,
                exception_type: "Exception",
                status_code: None,
                param: None,
                database_error: None,
                location,
            };
            handle_exception_on_proxy(CaughtException::Failure(failure), None, &*notices, None)
        }),
    );
    // the catalog URL is a constant, so this only fails if that constant stops parsing
    let catalog = production_routes(state.shared.http.clone(), state.shared.environment.clone())
        .inspect_err(|error| tracing::error!(%error, "the policy template catalog is not mounted"))
        .unwrap_or_default();
    router
        .merge(impact_routes(attachment_impact(state, route_state)))
        .merge(preview)
        .merge(compliance_routes(compliance_state(state)))
        .merge(catalog)
        .merge(pipeline_test_routes(PipelineTestState {
            executor: Arc::new(InstalledPipelines {
                logging: Arc::clone(&state.shared.proxy_logging),
            }),
        }))
}

// The guardrail classes read every slot per call; a slot keeps its first value, so a second start only logs
pub fn start(state: &Arc<ServerState>) -> Ready<()> {
    let classes = &state.shared.guardrails.classes;
    let bare = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()));
    match (router_embedder(state), bare) {
        (Ok(router), Ok(caller)) => {
            let embedder: Arc<dyn GuardEmbedder> = Arc::new(RouterGuardEmbedder { router, caller });
            if classes.embedder().set(embedder).is_err() {
                tracing::error!("the guardrail embedder was already set");
            }
        }
        (Err(error), _) => tracing::error!(%error, "the guardrail embedder could not be built"),
        (Ok(_), Err(error)) => tracing::error!(%error, "the guardrail embedder has no caller"),
    }
    let completion = Arc::new(RouterGuardCompletion::from_state(state));
    let judge = Arc::clone(&completion.judge);
    let held: Arc<dyn GuardCompletion> = completion;
    if classes.completion().0.set(held).is_err() {
        tracing::error!("the guardrail completion was already set");
    }
    decisions::start(state, judge);
    ready(())
}
