use std::convert::Infallible;

use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_db::postgres_store::deadline::{begin_write, within_deadline};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::team_repository::decoder::{TeamRecord, decode_team_record};
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::deployment_sync::ports::DatabaseHandle;

const TEAM_WITH_GRANTS: &str = r#"SELECT (to_jsonb(t) || jsonb_build_object(
    'admins', COALESCE(to_jsonb(t.admins), '[]'::jsonb),
    'members', COALESCE(to_jsonb(t.members), '[]'::jsonb),
    'models', COALESCE(to_jsonb(t.models), '[]'::jsonb),
    'litellm_model_table', (
        SELECT (to_jsonb(m) - 'aliases') || jsonb_build_object('model_aliases', m.aliases)
        FROM "LiteLLM_ModelTable" m WHERE m.id = t.model_id
    ),
    'object_permission', (
        SELECT to_jsonb(p) FROM "LiteLLM_ObjectPermissionTable" p
        WHERE p.object_permission_id = t.object_permission_id
    )
))::text FROM "LiteLLM_TeamTable" t WHERE t.team_id = $1"#;

pub(super) async fn team_with_grants(
    database: &DatabaseHandle,
    team_id: &str,
    operation: &'static str,
    deadline_seconds: f64,
) -> Result<Option<LiteLLMTeamTable>, PortError> {
    let store = database.store.as_ref();
    let found = within_deadline(operation, deadline_seconds, async {
        let mut client = store.session().await.map_err(PortError::from_error)?;
        let transaction = begin_write(&mut client, operation, deadline_seconds)
            .await
            .map_err(PortError::from_error)?;
        let row = transaction
            .query_opt(TEAM_WITH_GRANTS, &[&team_id])
            .await
            .map_err(backend::<Infallible>)
            .map_err(PortError::from_error)?;
        transaction.commit().await.map_err(PortError::from_error)?;
        Ok::<_, PortError>(row)
    })
    .await
    .map_err(PortError::from_error)??;
    let Some(row) = found else {
        return Ok(None);
    };
    let text: &str = row.try_get(0).map_err(PortError::from_error)?;
    let record = TeamRecord::parse(text.as_bytes()).map_err(PortError::from_error)?;
    decode_team_record(record.as_ref()).map_err(PortError::from_error)
}
