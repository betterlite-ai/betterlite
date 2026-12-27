use crate::auth::central_auth_checks::rule::CentralAuthChecksRule;
use crate::auth::central_auth_checks::{ChecksFacts, run_checks};
use crate::auth::request_body_safety::{CoreMetadata, request_model};
use crate::mcp::live_admission::gate_rejection::{
    GateRejection, map_common_failure, map_proxy_failure,
};
use crate::mcp::live_admission::{AdmissionGates, AdmissionRequest, GateFailure};
use crate::request_body::read_request_body;
use crate::state::{
    auth_request_policy::Slot as PolicySlot, central_auth_checks::Slot as CommonSlot,
    virtual_key_routes::Slot as RouteSlot,
};
use betterlite_auth::auth_request_policy::{
    ip::RequestProvenance,
    policy::{PreDbRequest, pre_db_read_auth_checks},
};
use betterlite_auth::request_body_safety::RequestBodySafety;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::virtual_key_routes::{
    caller::RouteCaller,
    route_checks::{CalledRoute, check_virtual_key_route},
};
use betterlite_config::sections::request_body::Settings as BodySettings;
use betterlite_core::api::{api_boundaries::ApiLimits, request_body::RequestBodyInput};
use betterlite_models::model_registration::JsonObject;
use std::collections::BTreeMap;
use std::future::{Future, ready};
mod tests;

pub struct LiveAdmissionGates<'deps> {
    pub pre_db: &'deps PolicySlot,
    pub routes: &'deps RouteSlot,
    pub common: &'deps CommonSlot,
    pub common_rule: &'deps CentralAuthChecksRule,
    pub body_settings: &'deps BodySettings,
    pub limits: &'deps ApiLimits,
    pub database: bool,
}
impl AdmissionGates for LiveAdmissionGates<'_> {
    type Rejection = GateRejection;
    fn pre_db_read_checks(
        &self,
        request: &AdmissionRequest,
    ) -> impl Future<Output = Result<(), GateFailure<GateRejection>>> + Send {
        let result = read_body(request, self.body_settings, self.limits)
            .and_then(|body| pre_db_checks(self.pre_db, request, &body));
        ready(result)
    }
    fn route_allowed(
        &self,
        key: &UserAPIKeyAuth,
        request: &AdmissionRequest,
    ) -> Result<(), GateFailure<GateRejection>> {
        let method = request.method.as_str().to_uppercase();
        let route = CalledRoute {
            route: &request.route,
            method: Some(&method),
        };
        check_virtual_key_route(
            route,
            &RouteCaller::of_key(key),
            &self.routes.registry_snapshot(),
        )
        .map_err(|error| map_proxy_failure(*error))
    }
    async fn common_checks(
        &self,
        key: &UserAPIKeyAuth,
        request: &AdmissionRequest,
    ) -> Result<(), GateFailure<GateRejection>> {
        let mut body = read_body(request, self.body_settings, self.limits)?;
        let mut token = key.clone();
        let method = request.method.as_str().to_uppercase();
        let query = JsonObject::new();
        let facts = ChecksFacts {
            route: &request.route,
            method: Some(&method),
            headers: &request.headers,
            query: &query,
            settings: &self.common.settings,
            database: self.database,
            force_virtual_key_checks: self.common_rule.force_virtual_key_checks.0,
        };
        run_checks(self.common_rule, &mut token, &mut body, &facts)
            .await
            .map_err(map_common_failure)?;
        Ok(())
    }
}
fn read_body(
    request: &AdmissionRequest,
    settings: &BodySettings,
    limits: &ApiLimits,
) -> Result<JsonObject, GateFailure<GateRejection>> {
    let input = RequestBodyInput {
        method: request.method.to_string(),
        route_path: request.route.clone(),
        headers: request
            .headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|text| (name.to_string(), text.to_owned()))
            })
            .collect(),
        query_params: BTreeMap::new(),
        body: request.body.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    };
    let decoded = read_request_body(&input, settings, limits)
        .map_err(|error| GateFailure::Rejected(GateRejection::Body(error)))?;
    let encoded =
        serde_json::to_vec(&decoded.body).map_err(|_conversion_error| GateFailure::Unclassified)?;
    serde_json::from_slice(&encoded).map_err(|_conversion_error| GateFailure::Unclassified)
}

fn pre_db_checks(
    slot: &PolicySlot,
    request: &AdmissionRequest,
    body: &JsonObject,
) -> Result<(), GateFailure<GateRejection>> {
    let read_header = |name| request.headers.get(name)?.to_str().ok();
    let safety = RequestBodySafety {
        body,
        model: request_model(body),
        allow_client_side_credentials: slot.body_safety.settings.allow_client_side_credentials,
        allowed_hosts: &slot.body_safety.settings.allowed_hosts,
        grants: slot,
        metadata: &CoreMetadata,
        max_fallbacks: slot.body_safety.settings.max_fallbacks,
    };
    let pre_db = PreDbRequest {
        content_length: read_header("content-length"),
        body: &request.body,
        route: &request.route,
        provenance: RequestProvenance {
            forwarded_for: read_header("x-forwarded-for"),
            client_host: request.client_ip.as_deref(),
        },
        body_safety: Some(safety),
    };
    pre_db_read_auth_checks(&pre_db, &slot.settings.current())
        .map_err(|error| map_proxy_failure(error.into_proxy_exception()))
}
