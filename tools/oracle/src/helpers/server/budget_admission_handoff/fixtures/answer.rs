use std::collections::BTreeSet;

use betterlite_auth::auth_context_sources::context::ModelContext;
use betterlite_auth::auth_request_models::catalog::Collaborators;
use betterlite_auth::auth_request_models::sources::DispatchContext;
use betterlite_auth::budget_admission_handoff::skip::{SkipError, should_skip_budget_checks};
use betterlite_server::auth::auth_request_models::CoreDecoders;
use serde_json::{Value, json};

use super::input::Call;
use super::router::ScriptedCatalog;

// _should_skip_budget_checks over the call's body, route and team, with the scripted router as both
// the model catalog its resolution reads and the pricing catalog the zero-cost check reads
pub(crate) fn answer(call: &Call) -> Result<Value, SkipError> {
    let catalog = ScriptedCatalog::new(&call.router);
    let path_params = BTreeSet::new();
    let context = ModelContext {
        route: call.route.as_str(),
        body: &call.body,
        headers: None,
        query: None,
        dispatch: DispatchContext {
            endpoint_marker: None,
            path_params: &path_params,
        },
        team_id: call.team_id.as_deref(),
    };
    let decoders = CoreDecoders;
    let collaborators = Collaborators {
        catalog: Some(&catalog),
        decoders: &decoders,
    };
    let skip = should_skip_budget_checks(&context, &collaborators, Some(&catalog))?;
    Ok(json!({"skip": skip}))
}
