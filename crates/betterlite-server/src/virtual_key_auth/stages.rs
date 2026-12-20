use std::sync::Arc;

use axum::http::request::Parts;
use betterlite_auth::auth_headers::mode::flags;
use betterlite_auth::auth_headers::public_route::normalize_public_auth_route;
use betterlite_auth::auth_route_patterns::public_routes::is_public_route;
use betterlite_auth::central_auth_checks::exemptions::{ExemptionInput, exemption};
use betterlite_auth::central_auth_checks::input::CheckSwitch;
use betterlite_auth::dev_auth_mode::is_no_auth_dev_mode;
use secrecy::SecretString;

use crate::auth::auth_admission::rule::AuthAdmissionRule;
use crate::auth::auth_identity::PipelineCredential;
use crate::auth::central_auth_checks::rule::CentralAuthChecksRule;
use crate::state::ServerState;

pub(super) fn credential(
    state: &ServerState,
    parts: &Parts,
    master: Option<&SecretString>,
) -> PipelineCredential {
    let route = super::request_route(parts);
    let forced = parts
        .extensions
        .get::<Arc<AuthAdmissionRule>>()
        .is_some_and(|rule| rule.force_virtual_key_checks)
        || parts
            .extensions
            .get::<Arc<CentralAuthChecksRule>>()
            .is_some_and(|rule| rule.force_virtual_key_checks.0);
    let public = is_public_route(
        &route,
        &state.config.sections.auth_route_patterns.public_routes,
    ) || (normalize_public_auth_route(&route) == "/metrics"
        && !state.auth_headers.settings.metrics_required);
    PipelineCredential(exemption(&ExemptionInput {
        route: &route,
        force_virtual_key_checks: CheckSwitch(forced),
        settings: &state.central_auth_checks.settings,
        additional_public_route: CheckSwitch(public),
        no_auth_dev_mode: CheckSwitch(is_no_auth_dev_mode(
            master,
            &flags(&state.config.sections.auth_headers),
        )),
        custom_auth_configured: CheckSwitch(state.virtual_key_auth.custom.is_some()),
    }))
}
