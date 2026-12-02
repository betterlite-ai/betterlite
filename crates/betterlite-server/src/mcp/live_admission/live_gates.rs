use self::mapping::{GateRejection, map_common_failure, map_proxy_failure};
use super::{AdmissionGates, AdmissionRequest, GateFailure};
use crate::api::request_body::read_request_body;
use crate::auth::central_auth_checks::rule::CentralAuthChecksRule;
use crate::auth::request_body_safety::{CoreMetadata, request_model};
use crate::state::{
    auth_request_policy::Slot as PolicySlot, central_auth_checks::Slot as CommonSlot,
    virtual_key_routes::Slot as RouteSlot,
};
use betterlite_auth::auth_request_policy::{
    ip::RequestProvenance,
    policy::{PreDbRequest, pre_db_read_auth_checks},
};
use betterlite_auth::central_auth_checks::{
    input::{CentralChecksDeps, CentralChecksInput},
    order::run_centralized_common_checks,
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
use std::sync::PoisonError;
pub mod mapping;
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
    async fn pre_db_read_checks(
        &self,
        request: &AdmissionRequest,
    ) -> Result<(), GateFailure<GateRejection>> {
        pre_db_entry(self.pre_db, request, self.body_settings, self.limits)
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
        let rule = self.common_rule;
        let deps = CentralChecksDeps {
            fetches: &*rule.fetches,
            end_users: &*rule.end_users,
            org: &rule.org,
            outage: &rule.outage,
            default_budget: &*rule.default_budget,
            policy: &*rule.policy,
            metadata: &*rule.metadata,
            counters: &*rule.counters,
            skip: &*rule.skip,
        };
        let mut token = key.clone();
        let method = request.method.as_str().to_uppercase();
        let mut input = CentralChecksInput {
            route: &request.route,
            method: Some(&method),
            headers: &request.headers,
            query: &JsonObject::new(),
            request_data: &mut body,
            token: &mut token,
            force_virtual_key_checks: rule.force_virtual_key_checks,
            settings: &self.common.settings,
            database: self.database,
            custom_auth_configured: rule.custom_auth_configured,
            no_auth_dev_mode: rule.no_auth_dev_mode,
            additional_public_route: rule.additional_public_route,
        };
        run_centralized_common_checks(&mut input, &deps)
            .await
            .map_err(map_common_failure)?;
        *rule.applied.lock().unwrap_or_else(PoisonError::into_inner) = Some(token);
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
    let encoded = serde_json::to_vec(&decoded.body).map_err(|_| GateFailure::Unclassified)?;
    serde_json::from_slice(&encoded).map_err(|_| GateFailure::Unclassified)
}

fn pre_db_entry(
    slot: &PolicySlot,
    request: &AdmissionRequest,
    settings: &BodySettings,
    limits: &ApiLimits,
) -> Result<(), GateFailure<GateRejection>> {
    let body = read_body(request, settings, limits)?;
    pre_db_checks(slot, request, &body)
}

fn pre_db_checks(
    slot: &PolicySlot,
    request: &AdmissionRequest,
    body: &JsonObject,
) -> Result<(), GateFailure<GateRejection>> {
    let read_header = |name| {
        request
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
    };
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
    pre_db_read_auth_checks(&pre_db, &slot.settings)
        .map_err(|error| map_proxy_failure(error.into_proxy_exception()))
}
