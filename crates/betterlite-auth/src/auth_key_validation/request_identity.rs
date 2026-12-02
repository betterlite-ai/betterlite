use betterlite_db::identity_rows::Payload;

use crate::agent_policy::caller::AgentCaller;
use crate::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};

// The server-owned request markers on an authenticated key; constructing one from wire fields strips them.
pub struct RequestIdentity<'key> {
    pub agent_id: Option<&'key str>,
    pub caller: &'key mut Option<AgentCaller>,
    pub reservation: &'key mut Option<Payload>,
    pub route: &'key mut Option<String>,
    pub parent_span: &'key mut Option<ParentOtelSpan>,
    pub custom: &'key mut bool,
}

pub fn request_identity(auth: &mut UserAPIKeyAuth) -> RequestIdentity<'_> {
    RequestIdentity {
        agent_id: auth.view.token.agent_id.as_deref(),
        caller: &mut auth.extra.agent_caller,
        reservation: &mut auth.extra.budget_reservation,
        route: &mut auth.extra.request_route,
        parent_span: &mut auth.extra.parent_otel_span,
        custom: &mut auth.extra.provenance.authenticated_by_custom_auth,
    }
}
