use super::Gateway;
use crate::auth::central_auth_checks::{policy::ProductionPolicy, rule::CentralAuthChecksRule};
use crate::auth::{
    auth_common_checks::stage_input, auth_identity::StageInput, master_database_auth::project,
};
use crate::mcp_live_gates::LiveAdmissionGates;
use crate::state::{ServerState, central_auth_checks::CentralPorts};
use axum::body::{Body, Bytes};
use betterlite_auth::auth_headers::mode::flags;
use betterlite_auth::auth_route_patterns::public_routes::check_configured_public_routes;
use betterlite_auth::central_auth_checks::input::CheckSwitch;
use betterlite_auth::dev_auth_mode::is_no_auth_dev_mode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_server_mcp::mcp::credential_write::{WriteChecks, WriteDenied};
use betterlite_server_mcp::mcp::live_admission::{AdmissionGates as _, AdmissionRequest};
use http::{HeaderMap, Method, Request};
use std::sync::{Arc, Mutex};
pub(super) fn http_request(
    state: &Arc<ServerState>,
    facts: &AdmissionRequest,
) -> Option<Request<Body>> {
    let mut request = Request::builder()
        .method(facts.method.clone())
        .uri(&facts.route)
        .extension(Arc::clone(state))
        .body(Body::from(facts.body.clone()))
        .ok()?;
    request.headers_mut().clone_from(&facts.headers);
    Some(request)
}
pub(super) struct Policy<'state> {
    state: &'state ServerState,
    rule: CentralAuthChecksRule,
    limits: ApiLimits,
}
impl<'state> Policy<'state> {
    pub(super) fn new(
        state: &'state Arc<ServerState>,
        facts: &AdmissionRequest,
        auth: &UserAPIKeyAuth,
    ) -> Option<Self> {
        let ports = Gateway::ports(state)?;
        let policy = Self::policy(state, facts, auth, &ports)?;
        let sections = &state.config.sections;
        let routes = &sections.auth_route_patterns.public_routes;
        let public = check_configured_public_routes(&facts.route, Ok(routes));
        let master = state.config.general_settings.master_key.as_ref();
        let dev = is_no_auth_dev_mode(master, &flags(&sections.auth_headers));
        let rule = CentralAuthChecksRule {
            auth: auth.clone(),
            policy: Arc::<ProductionPolicy>::clone(&policy),
            skip: policy,
            org: Arc::clone(&ports.org),
            outage: state.auth_org_lookup.allow_requests_on_outage.clone(),
            fetches: Arc::clone(&ports.fetches),
            end_users: Arc::clone(&ports.end_users),
            metadata: Arc::clone(&ports.metadata),
            counters: Arc::clone(&ports.counters),
            default_budget: Arc::clone(&ports.default_budget),
            applied: Mutex::new(None),
            force_virtual_key_checks: CheckSwitch(false),
            custom_auth_configured: CheckSwitch(state.virtual_key_auth.custom.is_some()),
            no_auth_dev_mode: CheckSwitch(dev),
            additional_public_route: CheckSwitch(public),
        };
        Some(Self {
            state,
            rule,
            limits: ApiLimits::default(),
        })
    }
    fn policy(
        state: &Arc<ServerState>,
        facts: &AdmissionRequest,
        auth: &UserAPIKeyAuth,
        ports: &Arc<CentralPorts>,
    ) -> Option<Arc<ProductionPolicy>> {
        let request = http_request(state, facts)?;
        let context = project(auth, None, false);
        let prepared = stage_input(&request, Some(&context), Some(&facts.body)).ok()?;
        let StageInput::AuthCommonChecks(input) = prepared else {
            return None;
        };
        Some(Arc::new(ProductionPolicy {
            state: Arc::clone(state),
            ports: Arc::clone(ports),
            stage: *input,
            release: None,
            counter: None,
        }))
    }
    pub(super) fn gates(&self) -> LiveAdmissionGates<'_> {
        let state = self.state;
        LiveAdmissionGates {
            pre_db: &state.auth_request_policy,
            routes: &state.virtual_key_routes,
            common: &state.central_auth_checks,
            common_rule: &self.rule,
            body_settings: &state.config.sections.request_body,
            limits: &self.limits,
            database: state.shared.db.is_some(),
        }
    }
}
impl WriteChecks for Gateway {
    async fn admit_write(&self, auth: &UserAPIKeyAuth, route: &str) -> Result<(), WriteDenied> {
        let request = AdmissionRequest {
            route: route.to_owned(),
            method: Method::POST,
            headers: HeaderMap::new(),
            body: Bytes::new(),
            client_ip: None,
        };
        let state = self.server().ok_or(WriteDenied::Rejected)?;
        let policy = Policy::new(&state, &request, auth).ok_or(WriteDenied::Rejected)?;
        let gates = policy.gates();
        gates
            .route_allowed(auth, &request)
            .map_err(|_| WriteDenied::Rejected)?;
        gates
            .common_checks(auth, &request)
            .await
            .map_err(|_| WriteDenied::Rejected)
    }
}
