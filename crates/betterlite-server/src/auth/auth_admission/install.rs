mod key_model;

use std::mem;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{FromRequestParts as _, RawPathParams};
use axum::http::Request;
use betterlite_auth::agent_policy::inference::InferenceModelKind;
use betterlite_auth::auth_admission::input::SharedModelResolver;
use betterlite_auth::auth_headers::mode::flags;
use betterlite_auth::auth_headers::public_route::normalize_public_auth_route;
use betterlite_auth::auth_route_patterns::canonical::{RequestRouteSource, get_request_route};
use betterlite_auth::auth_route_patterns::public_routes::check_configured_public_routes;
use betterlite_auth::central_auth_checks::input::{
    CentralPolicyChecks, CheckSwitch, SkipBudgetChecks,
};
use betterlite_auth::dev_auth_mode::is_no_auth_dev_mode;
use betterlite_auth::key_context::model_access::ModelNameRules;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::model::{ModelDefaults, resolve_inference_model};
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_tokenizer::count::Counter;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use super::names::ProductionNames;
use super::rule::AuthAdmissionRule;
use crate::auth::auth_common_checks;
use crate::auth::auth_common_checks::rule::{CommonChecksRule, CommonChecksStageInput};
use crate::auth::auth_context_sources::rewrite::{Markers, RawBodyAvailable, RewriteRule};
use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::central_auth_checks::gate::ProductionGate;
use crate::auth::central_auth_checks::policy::ProductionPolicy;
use crate::auth::central_auth_checks::rule::CentralAuthChecksRule;
use crate::auth::query_json;
use crate::key_headers::headers_json;
use crate::state::ServerState;
use crate::state::central_auth_checks::CentralPorts;
use crate::state::shared::routed_stores;

pub(crate) struct AdmissionFacts<'request> {
    pub(crate) token: &'request UserAPIKeyAuth,
    pub(crate) context: &'request AuthContext,
    pub(crate) bytes: &'request Bytes,
    pub(crate) master: Option<&'request SecretString>,
    pub(crate) force_virtual_key_checks: bool,
    // the stage loop runs only on the HTTP path; the other two callers run the admission order alone
    pub(crate) stage_loop: bool,
    pub(crate) api_key: SecretString,
    pub(crate) cli_model: Option<String>,
}

pub(crate) async fn install_rule(
    request: &mut Request<Body>,
    facts: AdmissionFacts<'_>,
) -> Result<(), StageFailure> {
    if kept_by_caller(request) {
        return Ok(());
    }
    let Some(setup) = rule_setup(request, &facts)? else {
        return Ok(());
    };
    let path = path_models(request).await;
    let revision = request_route(request);
    let names = model_names(&setup.state, request, &revision);
    let checks = checks_gate(&setup, &facts, &revision);
    request.extensions_mut().insert(Arc::new(AuthAdmissionRule {
        auth: facts.token.clone(),
        api_key: facts.api_key,
        force_virtual_key_checks: facts.force_virtual_key_checks,
        path_model: path.model,
        path_model_name: path.name,
        cli_model: facts.cli_model,
        registry: Arc::new(setup.state.virtual_key_routes.registry_snapshot()),
        names,
        resolve_model: model_resolver(&setup.state),
        managed: setup.state.auth_admission.managed.clone(),
        checks,
        end_users: Arc::clone(&setup.ports.end_users),
        state: Arc::clone(&setup.state),
        applied: Mutex::new(None),
        recovered: AtomicBool::new(false),
    }));
    Ok(())
}

struct RuleSetup {
    state: Arc<ServerState>,
    ports: Arc<CentralPorts>,
    stage: CommonChecksStageInput,
    release: Option<ReservationSlot<ReservationHandle>>,
    counter: Option<Arc<Counter>>,
}

fn rule_setup(
    request: &mut Request<Body>,
    facts: &AdmissionFacts<'_>,
) -> Result<Option<RuleSetup>, StageFailure> {
    let Some(state) = request.extensions().get::<Arc<ServerState>>().cloned() else {
        return Ok(None);
    };
    if metrics_auth_disabled(&state, request) {
        return Ok(None);
    }
    let tasks = request
        .extensions()
        .get::<TaskTracker>()
        .cloned()
        .unwrap_or_default();
    let Some(ports) =
        state
            .virtual_key_auth
            .central_ports
            .install(&state, || routed_stores(&state), &tasks)
    else {
        // a cache the ports need could not be built: refuse rather than skip admission
        return Err(StageFailure::Unhandled);
    };
    let checks_input = admission_stage(request, facts)?;
    if facts.stage_loop {
        key_model::install_key_model_rule(request, &state, &ports, facts)?;
    }
    Ok(Some(RuleSetup {
        state,
        ports,
        stage: checks_input,
        release: request
            .extensions()
            .get::<ReservationSlot<ReservationHandle>>()
            .cloned(),
        counter: request.extensions().get::<Arc<Counter>>().cloned(),
    }))
}

fn checks_gate(
    setup: &RuleSetup,
    facts: &AdmissionFacts<'_>,
    revision: &str,
) -> Arc<ProductionGate> {
    let policy = Arc::new(ProductionPolicy {
        state: Arc::clone(&setup.state),
        ports: Arc::clone(&setup.ports),
        stage: setup.stage.clone(),
        release: setup.release.clone(),
        counter: setup.counter.clone(),
    });
    let rule = central_checks_rule(&setup.state, &setup.ports, facts, revision, &policy);
    Arc::new(ProductionGate {
        rule,
        settings: Arc::clone(&setup.state.central_auth_checks.settings),
        database: setup.state.auth_tenant_budgets.database,
    })
}

fn kept_by_caller(request: &Request<Body>) -> bool {
    request
        .extensions()
        .get::<Arc<AuthAdmissionRule>>()
        .is_some()
        || request
            .extensions()
            .get::<Arc<CommonChecksRule>>()
            .is_some()
}

fn admission_stage(
    request: &Request<Body>,
    facts: &AdmissionFacts<'_>,
) -> Result<CommonChecksStageInput, StageFailure> {
    let Ok(StageInput::AuthCommonChecks(stage)) =
        auth_common_checks::stage_input(request, Some(facts.context), Some(facts.bytes))
    else {
        return Err(StageFailure::Unhandled);
    };
    Ok(*stage)
}

// require_auth_for_metrics_endpoint=false: LiteLLM's PrometheusAuthMiddleware passes /metrics through without auth
fn metrics_auth_disabled(state: &ServerState, request: &Request<Body>) -> bool {
    normalize_public_auth_route(&request_route(request)) == "/metrics"
        && !state.auth_headers.settings.metrics_required
}

fn request_route(request: &Request<Body>) -> String {
    get_request_route(&RequestRouteSource {
        scope: Ok(None),
        url_path: request.uri().path(),
    })
}

// _normalize_claude_model and _resolve_router_settings_model_group_alias over prepare's rewrite and markers
fn model_names(
    state: &Arc<ServerState>,
    request: &Request<Body>,
    route: &str,
) -> Arc<dyn ModelNameRules> {
    let rewrite = request
        .extensions()
        .get::<Arc<RewriteRule>>()
        .cloned()
        .unwrap_or_default();
    let markers = request
        .extensions()
        .get::<Markers>()
        .cloned()
        .unwrap_or_default();
    Arc::new(ProductionNames {
        state: Arc::clone(state),
        rule: rewrite,
        markers: Mutex::new(markers),
        route: route.to_owned(),
        headers: headers_json(request.headers()),
        query: query_json(request.uri().query()),
        raw_available: request
            .extensions()
            .get::<RawBodyAvailable>()
            .is_some_and(|raw| raw.0),
    })
}

fn central_checks_rule(
    state: &Arc<ServerState>,
    ports: &Arc<CentralPorts>,
    facts: &AdmissionFacts<'_>,
    route: &str,
    policy: &Arc<ProductionPolicy>,
) -> Arc<CentralAuthChecksRule> {
    let checks: Arc<dyn CentralPolicyChecks> = Arc::<ProductionPolicy>::clone(policy);
    let skip: Arc<dyn SkipBudgetChecks> = Arc::<ProductionPolicy>::clone(policy);
    Arc::new(CentralAuthChecksRule {
        auth: facts.token.clone(),
        force_virtual_key_checks: CheckSwitch(facts.force_virtual_key_checks),
        custom_auth_configured: CheckSwitch(state.virtual_key_auth.custom.is_some()),
        no_auth_dev_mode: CheckSwitch(is_no_auth_dev_mode(
            facts.master,
            &flags(&state.config.sections.auth_headers),
        )),
        additional_public_route: CheckSwitch(check_configured_public_routes(
            route,
            Ok(&state.config.sections.auth_route_patterns.public_routes),
        )),
        fetches: Arc::clone(&ports.fetches),
        end_users: Arc::clone(&ports.end_users),
        org: Arc::clone(&ports.org),
        outage: state.auth_org_lookup.allow_requests_on_outage.clone(),
        default_budget: Arc::clone(&ports.default_budget),
        policy: checks,
        metadata: Arc::clone(&ports.metadata),
        counters: Arc::clone(&ports.counters),
        skip,
        applied: Mutex::new(None),
    })
}

fn model_resolver(state: &Arc<ServerState>) -> Arc<SharedModelResolver<'static>> {
    let settings = &state.config.sections.moderation_model;
    let defaults = ModelDefaults {
        completion_model: settings.completion_model.clone(),
        image_generation_model: settings.image_generation_model.clone(),
        moderation_model: settings.moderation_model.clone(),
    };
    Arc::new(
        move |body_model: Option<&str>,
              cli_model: Option<&str>,
              endpoint_model: Option<&str>,
              kind: InferenceModelKind| {
            resolve_inference_model(body_model, &defaults, cli_model, endpoint_model, kind)
        },
    )
}

#[derive(Default)]
struct PathModels {
    model: Option<String>,
    name: Option<String>,
}

async fn path_models(request: &mut Request<Body>) -> PathModels {
    let (mut parts, body) = mem::replace(request, Request::new(Body::empty())).into_parts();
    let params = RawPathParams::from_request_parts(&mut parts, &())
        .await
        .ok();
    let mut found = PathModels::default();
    for (name, value) in params.iter().flatten() {
        match name {
            "model" => found.model = Some(value.to_owned()),
            "model_name" => found.name = Some(value.to_owned()),
            _ => {}
        }
    }
    *request = Request::from_parts(parts, body);
    found
}

mod tests;
