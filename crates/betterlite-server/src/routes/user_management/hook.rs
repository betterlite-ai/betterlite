use super::mailer::InviteMailer;
use super::{Engine, error::RouteError};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::key_fields::base::GenerateRequestBase;
use betterlite_server_base::key_fields::decode::decode_group;
use betterlite_server_management::proxy_request_contracts::user::NewUserRequest;
use betterlite_server_management::user_delete::audit::SinkUserAudit;
use betterlite_server_management::user_delete::hook::{CreatedUser, UserCreatedHook};
use betterlite_server_management::user_delete::postgres::PostgresCreatedUserDirectory;
use betterlite_server_management::user_management::fields::Fields;
use std::sync::Arc;
use tokio_util::task::TaskTracker;

use crate::state::audit_sink;

pub(super) fn schedule(
    engine: &Arc<Engine>,
    request: &NewUserRequest,
    response: &Fields,
    auth: &UserAPIKeyAuth,
    tasks: &TaskTracker,
) {
    let owned_engine = Arc::clone(engine);
    let data = request.clone();
    let result = response.clone();
    let caller = auth.clone();
    let tracker = tasks.clone();
    let _task = tasks.spawn(async move {
        if let Err(error) = deliver(&owned_engine, &data, &result, &caller, &tracker).await {
            tracing::error!(%error, "/user/new: creation hook failed");
        }
    });
}

async fn deliver(
    engine: &Arc<Engine>,
    data: &NewUserRequest,
    fields: &Fields,
    caller: &UserAPIKeyAuth,
    tasks: &TaskTracker,
) -> Result<(), RouteError> {
    let base: GenerateRequestBase = decode_group(fields)?;
    let response =
        NewUserRequest::from_value(&serde_json::to_value(fields)?).map_err(RouteError::Contract)?;
    let created = CreatedUser {
        token: None,
        spend: base.spend.flatten().map(|amount| amount.0),
        max_budget: response.max_budget.map(|amount| amount.0),
        user_id: base.user_id.flatten(),
        user_email: response.user_email,
        team_id: base.team_id.flatten(),
        key_alias: base.key_alias.flatten(),
    };
    let (Some(stores), Some(sink)) = (&engine.stores, &engine.audit) else {
        return Ok(());
    };
    let directory = PostgresCreatedUserDirectory {
        store: stores.writer.as_ref(),
    };
    let parts = audit_sink::Slot::parts_with_tracker(&engine.server, tasks);
    let audit = SinkUserAudit {
        sink: Arc::clone(sink),
        spawner: Arc::clone(&parts.spawner),
        litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
    };
    UserCreatedHook {
        alerting: &engine.server.config.sections.user_delete.alerting,
        mailer: Arc::new(InviteMailer {
            server: Arc::clone(&engine.server),
            store: Some(Arc::clone(&stores.writer)),
        }),
        directory: Some(&directory),
        audit: &audit,
        tasks,
    }
    .run(data.send_invite_email, &created, caller)
    .await?;
    Ok(())
}
