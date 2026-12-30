use std::future::Future;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_server_management::team_list_query::TeamListQueryError;
use betterlite_server_management::team_lists::TeamListError;
use futures_util::future::BoxFuture;
use serde::Serialize;

use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, management_endpoint_wrapper, no_effect_deps,
};
use betterlite_logging::logging_metadata::exception::failure_facts;

// LiteLLM decorates list_team_v2 and list_team with management_endpoint_wrapper; neither route carries an effect
pub(super) fn managed_route<'call, R, Handler>(
    call: ManagementCall<'call>,
    default_auth: &'call UserAPIKeyAuth,
    handler: Handler,
) -> BoxFuture<'call, Result<R, TeamListError>>
where
    R: Serialize + Send + Sync + 'call,
    Handler: Future<Output = Result<R, TeamListError>> + Send + 'call,
{
    Box::pin(async move {
        let body_settings = RequestBodySettings::default();
        let limits = ApiLimits::default();
        let effects = NoEffects;
        let deps = no_effect_deps(&body_settings, &limits, &effects, default_auth);
        // the wrapper future outgrows clippy's size limit once the handler is inside it
        Box::pin(management_endpoint_wrapper(call, deps, async move {
            handler.await.map_err(management_failure)
        }))
        .await
    })
}

// the failure span's facts: LiteLLM's exception class, the raised message and the status the route answers with
pub(super) fn management_failure(error: TeamListError) -> ManagementFailure<TeamListError> {
    let (class_name, status) = match &error {
        TeamListError::Query(TeamListQueryError::Rejected(rejection)) => {
            ("HTTPException", Some(rejection.status()))
        }
        TeamListError::InvalidStatus => ("HTTPException", Some(400_u16)),
        TeamListError::Query(
            TeamListQueryError::Database(_)
            | TeamListQueryError::Record(_)
            | TeamListQueryError::Row(_)
            | TeamListQueryError::Contract(_)
            | TeamListQueryError::Lookup(_)
            | TeamListQueryError::Caller(_)
            | TeamListQueryError::AccessGroup(_)
            | TeamListQueryError::Count { .. },
        )
        | TeamListError::Memberships(_)
        | TeamListError::Database(_) => ("Exception", Some(500_u16)),
    };
    ManagementFailure {
        exception: failure_facts(class_name, error.to_string(), status),
        error,
    }
}
