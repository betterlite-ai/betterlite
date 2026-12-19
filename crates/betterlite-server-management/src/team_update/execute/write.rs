use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::caller_identity::audit_identity;
use betterlite_server_base::team_access::caller::TeamCaller;

use super::super::effects::{MemberBudgetWrite, MetadataValidation, TeamUpdateAudit};
use super::super::error::TeamUpdateError;
use super::super::steps;
use super::{TeamUpdateResponse, TeamUpdateSession};
use crate::key_policy_fields::KeyClock;
use crate::team_delete::audit::team_audit_value;
use crate::team_limits::guard::MaxBudgetGuard;
use crate::team_member_budgets::pure::{clean_team_member_fields, should_create_budget};
use crate::team_org_move::validate::member_user_ids;
use crate::team_patch::budget::set_budget_reset_at;
use crate::team_request_contracts::shared::to_data;
use crate::team_request_contracts::update::UpdateTeamRequest;

pub(super) async fn update_after_guards(
    request: UpdateTeamRequest,
    existing: LiteLLMTeamTable,
    guard: Option<MaxBudgetGuard>,
    session: TeamUpdateSession<'_>,
) -> Result<TeamUpdateResponse, TeamUpdateError> {
    let updated_kv = prepared_payload(&request, &existing, session).await?;
    let stored = steps::write::jsonify_team_object(&updated_kv);
    let team_id = request.team_id.clone();
    let Some(row) = session
        .effects
        .write_team(&team_id, &stored, guard, session.settings.now)
        .await?
    else {
        return Err(TeamUpdateError::http(400, "Team doesn't exist. Got=None"));
    };
    finish_write(&team_id, &existing, &stored, &row, session).await
}

// The ordered mutations the source makes to the request payload before the one team write.
async fn prepared_payload(
    request: &UpdateTeamRequest,
    existing: &LiteLLMTeamTable,
    session: TeamUpdateSession<'_>,
) -> Result<BTreeMap<String, JsonData>, TeamUpdateError> {
    let mut updated_kv = steps::supplied_kv(request)?;
    steps::fill_model_max_budget(&mut updated_kv);
    steps::strip_submitted_metadata(&mut updated_kv);
    validate_metadata(request, &updated_kv, existing, session).await?;
    set_budget_reset_at(
        &request.fields,
        &mut updated_kv,
        KeyClock {
            now: session.settings.now,
            reset: session.settings.budget_reset,
            database: session.settings.database_tz,
        },
    )?;
    let member_fields = steps::member_fields_supplied(&updated_kv);
    apply_metadata_backing(&mut updated_kv, existing, &member_fields);
    apply_member_budget(&mut updated_kv, existing, &member_fields, request, session).await?;
    if updated_kv.contains_key("object_permission") {
        guard_object_permission(existing, request, session).await?;
        let permission_id = existing.fields.object_permission_id.as_deref();
        session
            .effects
            .update_object_permission(&mut updated_kv, permission_id)
            .await?;
    }
    steps::move_metadata_fields(&mut updated_kv)?;
    steps::encrypt_metadata(&mut updated_kv, session.effects);
    if updated_kv.remove("model_aliases").is_some() {
        let aliases = request.fields.model_aliases.as_ref();
        apply_model_aliases(&mut updated_kv, aliases, existing.fields.model_id, session).await?;
    }
    steps::dump_router_settings(&mut updated_kv)?;
    Ok(updated_kv)
}

async fn validate_metadata(
    request: &UpdateTeamRequest,
    updated_kv: &BTreeMap<String, JsonData>,
    existing: &LiteLLMTeamTable,
    session: TeamUpdateSession<'_>,
) -> Result<(), TeamUpdateError> {
    if !updated_kv.contains_key("metadata") {
        return Ok(());
    }
    let metadata = steps::metadata_of(updated_kv);
    let stored = steps::stored_metadata(existing);
    let auth_document = to_data(session.caller.auth)?;
    let team_alias = request.fields.team_alias.as_deref().or(existing
        .fields
        .base
        .team_alias
        .as_deref());
    session
        .effects
        .validate_metadata(MetadataValidation {
            metadata: &metadata,
            existing_metadata: stored.as_ref(),
            team_id: &request.team_id,
            team_alias,
            user_id: string_field(&auth_document, "user_id"),
            user_email: string_field(&auth_document, "user_email"),
            user_role: string_field(&auth_document, "user_role"),
            settings: session.settings.team_fields,
        })
        .await
}

fn string_field<'document>(document: &'document JsonData, field: &str) -> Option<&'document str> {
    let JsonData::Object(fields) = document else {
        return None;
    };
    match fields.get(field) {
        Some(JsonData::String(text)) if !text.is_empty() => Some(text.as_str()),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::String(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}

fn apply_metadata_backing(
    updated_kv: &mut BTreeMap<String, JsonData>,
    existing: &LiteLLMTeamTable,
    member_fields: &BTreeSet<String>,
) {
    let Some(stored) = existing.fields.base.metadata.as_ref() else {
        return;
    };
    if !updated_kv.contains_key("metadata")
        && (!member_fields.is_empty() || steps::writes_metadata_backed_field(updated_kv))
    {
        updated_kv.insert("metadata".to_owned(), JsonData::Object(stored.clone()));
        return;
    }
    if matches!(updated_kv.get("metadata"), Some(JsonData::Object(_))) {
        steps::restore_system_metadata(updated_kv, existing);
    }
}

async fn apply_member_budget(
    updated_kv: &mut BTreeMap<String, JsonData>,
    existing: &LiteLLMTeamTable,
    member_fields: &BTreeSet<String>,
    request: &UpdateTeamRequest,
    session: TeamUpdateSession<'_>,
) -> Result<(), TeamUpdateError> {
    if member_fields.is_empty() {
        clean_team_member_fields(updated_kv);
        return Ok(());
    }
    let limits = steps::member_budget_limits(&request.fields);
    if !should_create_budget(&limits) {
        return session
            .effects
            .clear_member_budget(MemberBudgetWrite {
                updated_kv: &mut *updated_kv,
                existing,
                supplied: member_fields,
            })
            .await;
    }
    session
        .effects
        .upsert_member_budget(
            MemberBudgetWrite {
                updated_kv: &mut *updated_kv,
                existing,
                supplied: member_fields,
            },
            &limits,
        )
        .await?;
    backfill_roster(existing, &request.team_id, updated_kv, session).await
}

async fn backfill_roster(
    existing: &LiteLLMTeamTable,
    team_id: &str,
    updated_kv: &BTreeMap<String, JsonData>,
    session: TeamUpdateSession<'_>,
) -> Result<(), TeamUpdateError> {
    let Some(budget_id) = steps::write::backfill_budget_id(updated_kv) else {
        return Ok(());
    };
    let roster = &existing.fields.base.members_with_roles;
    if roster.is_empty() {
        return Ok(());
    }
    session
        .effects
        .backfill_member_budgets(team_id, roster, &budget_id)
        .await?;
    let user_ids = member_user_ids(roster);
    session
        .effects
        .evict_member_caches(team_id, &user_ids)
        .await
}

async fn guard_object_permission(
    existing: &LiteLLMTeamTable,
    request: &UpdateTeamRequest,
    session: TeamUpdateSession<'_>,
) -> Result<(), TeamUpdateError> {
    let Some(permission) = request.fields.object_permission.as_ref() else {
        return Ok(());
    };
    let resolved = permission.resolved_json()?;
    let servers = steps::write::requested_mcp_servers(&resolved);
    let is_proxy_admin =
        TeamCaller::try_from(session.caller.auth)?.user_role == Some(UserRole::ProxyAdmin);
    session
        .effects
        .guard_mcp_grant(
            servers.as_deref(),
            existing.fields.object_permission_id.as_deref(),
            is_proxy_admin,
        )
        .await
}

async fn apply_model_aliases(
    updated_kv: &mut BTreeMap<String, JsonData>,
    aliases: Option<&BTreeMap<String, JsonData>>,
    stored_model_id: Option<i64>,
    session: TeamUpdateSession<'_>,
) -> Result<(), TeamUpdateError> {
    let updated = session
        .effects
        .update_model_aliases(aliases, stored_model_id)
        .await?;
    if let Some(model_id) = updated {
        updated_kv.insert(
            "model_id".to_owned(),
            JsonData::Number(serde_json::Number::from(model_id)),
        );
    }
    Ok(())
}

async fn finish_write(
    team_id: &str,
    existing: &LiteLLMTeamTable,
    stored: &BTreeMap<String, JsonData>,
    row: &LiteLLMTeamTable,
    session: TeamUpdateSession<'_>,
) -> Result<TeamUpdateResponse, TeamUpdateError> {
    tracing::info!(team_id, "Successfully updated team");
    session.effects.sync_access_groups(team_id).await?;
    session.effects.refresh_cache(row).await?;
    schedule_audit(existing, stored, team_id, session)?;
    Ok(TeamUpdateResponse {
        team_id: row.fields.base.team_id.clone(),
        data: row.clone(),
    })
}

fn schedule_audit(
    existing: &LiteLLMTeamTable,
    stored: &BTreeMap<String, JsonData>,
    team_id: &str,
    session: TeamUpdateSession<'_>,
) -> Result<(), TeamUpdateError> {
    let before =
        team_audit_value(existing).map_err(|error| TeamUpdateError::plain(&error.to_string()))?;
    let after = serde_json::to_string(stored)
        .map_err(|error| TeamUpdateError::plain(&error.to_string()))?;
    let identity: CallerIdentity = audit_identity(session.caller.principal)
        .map_err(|error| TeamUpdateError::plain(&error.to_string()))?;
    session.effects.schedule_audit(&TeamUpdateAudit {
        team_id,
        before_value: &before,
        after_value: &after,
        litellm_changed_by: session.caller.litellm_changed_by,
        caller: &identity,
    });
    Ok(())
}
