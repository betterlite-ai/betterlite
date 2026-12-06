use std::mem;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{FromRequestParts as _, RawPathParams};
use axum::http::Request;
use betterlite_auth::agent_policy::inference::InferenceModelKind;
use betterlite_auth::auth_admission::input::SharedModelResolver;
use betterlite_auth::auth_headers::mode::flags;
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
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use super::names::ProductionNames;
use super::rule::AuthAdmissionRule;
use crate::app::spend::cli_writer_store;
use crate::auth::auth_common_checks;
use crate::auth::auth_context_sources::rewrite::{Markers, RawBodyAvailable, RewriteRule};
use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::auth_key_lookup::key_headers::headers_json;
use crate::auth::central_auth_checks::gate::ProductionGate;
use crate::auth::central_auth_checks::policy::ProductionPolicy;
use crate::auth::central_auth_checks::rule::CentralAuthChecksRule;
use crate::auth::query_json;
use crate::state::ServerState;

// What the caller resolution already knows when the admission rule is inserted.
pub(crate) struct AdmissionFacts<'request> {
    pub(crate) token: &'request UserAPIKeyAuth,
    pub(crate) context: &'request AuthContext,
    pub(crate) bytes: &'request Bytes,
    pub(crate) master: Option<&'request SecretString>,
    pub(crate) force_virtual_key_checks: bool,
    pub(crate) api_key: SecretString,
    pub(crate) cli_model: Option<String>,
}

// The one place B052 hands a resolved caller to the admission order; every other stage stays inert.
pub(crate) async fn install_rule(
    request: &mut Request<Body>,
    facts: AdmissionFacts<'_>,
) -> Result<(), StageFailure> {
    // a rule the caller already installed stays in place, so a test or an embedding keeps the one it built
    if request
        .extensions()
        .get::<Arc<AuthAdmissionRule>>()
        .is_some()
    {
        return Ok(());
    }
    let Some(state) = request.extensions().get::<Arc<ServerState>>().cloned() else {
        return Ok(());
    };
    let tasks = request
        .extensions()
        .get::<TaskTracker>()
        .cloned()
        .unwrap_or_default();
    let Some(ports) =
        state
            .virtual_key_auth
            .central_ports
            .install(&state, || cli_writer_store(&state), &tasks)
    else {
        // a cache the ports need could not be built: refuse rather than skip admission
        return Err(StageFailure::Unhandled);
    };
    let (path_model, path_model_name) = path_models(request).await;
    let Some(StageInput::AuthCommonChecks(stage)) =
        auth_common_checks::stage_input(request, Some(facts.context), Some(facts.bytes)).ok()
    else {
        return Err(StageFailure::Unhandled);
    };
    let policy = Arc::new(ProductionPolicy {
        state: Arc::clone(&state),
        ports: Arc::clone(&ports),
        stage: *stage,
        release: request
            .extensions()
            .get::<ReservationSlot<ReservationHandle>>()
            .cloned(),
    });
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
    let path = request.uri().path();
    let route = get_request_route(&RequestRouteSource {
        scope: Ok(None),
        url_path: path,
    });
    let names: Arc<dyn ModelNameRules> = Arc::new(ProductionNames {
        state: Arc::clone(&state),
        rule: rewrite,
        markers: Mutex::new(markers),
        route: route.clone(),
        headers: headers_json(request.headers()),
        query: query_json(request.uri().query()),
        raw_available: request
            .extensions()
            .get::<RawBodyAvailable>()
            .is_some_and(|raw| raw.0),
    });
    let checks: Arc<dyn CentralPolicyChecks> = Arc::<ProductionPolicy>::clone(&policy);
    let skip: Arc<dyn SkipBudgetChecks> = policy;
    let central_rule = Arc::new(CentralAuthChecksRule {
        auth: facts.token.clone(),
        force_virtual_key_checks: CheckSwitch(facts.force_virtual_key_checks),
        custom_auth_configured: CheckSwitch(state.virtual_key_auth.custom.is_some()),
        no_auth_dev_mode: CheckSwitch(is_no_auth_dev_mode(
            facts.master,
            &flags(&state.config.sections.auth_headers),
        )),
        additional_public_route: CheckSwitch(check_configured_public_routes(
            &route,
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
    });
    let gate = Arc::new(ProductionGate {
        rule: Arc::clone(&central_rule),
        settings: Arc::clone(&state.central_auth_checks.settings),
        database: state.auth_tenant_budgets.database,
    });
    let rule = Arc::new(AuthAdmissionRule {
        auth: facts.token.clone(),
        api_key: facts.api_key,
        force_virtual_key_checks: facts.force_virtual_key_checks,
        path_model,
        path_model_name,
        cli_model: facts.cli_model,
        registry: Arc::new(state.virtual_key_routes.registry_snapshot()),
        names,
        resolve_model: model_resolver(&state),
        managed: None,
        checks: gate,
        end_users: Arc::clone(&ports.end_users),
        state: Arc::clone(&state),
        applied: Mutex::new(None),
        recovered: AtomicBool::new(false),
    });
    request.extensions_mut().insert(rule);
    Ok(())
}

// the model resolver: resolve_inference_model over the three general_settings defaults from config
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

// axum's matched path parameters "model" and "model_name", read when the router populated them
async fn path_models(request: &mut Request<Body>) -> (Option<String>, Option<String>) {
    let (mut parts, body) = mem::replace(request, Request::new(Body::empty())).into_parts();
    let params = RawPathParams::from_request_parts(&mut parts, &())
        .await
        .ok();
    let mut model = None;
    let mut model_name = None;
    if let Some(params) = params {
        for (name, value) in params.iter() {
            match name {
                "model" => model = Some(value.to_owned()),
                "model_name" => model_name = Some(value.to_owned()),
                _ => {}
            }
        }
    }
    *request = Request::from_parts(parts, body);
    (model, model_name)
}
