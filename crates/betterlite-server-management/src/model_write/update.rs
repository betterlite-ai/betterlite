use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_repository::table::RowWrite;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::config_sync::table_actions::TableActions as _;
use betterlite_router::catalog_updates::catalog::CatalogHandle;

use super::error::Failure;
use super::members::{MemberEdit, Members};
use super::{Service, dump, params};
use crate::access_group_models::postgres::PostgresModelGrants;
use crate::access_group_models::{ModelRename, sync_groups_for_renamed_model};
use crate::access_group_sync::cache::AccessGroupCache;
use crate::model_allowlist_rename::cache::AllowlistCache;
use crate::model_allowlist_rename::postgres::PostgresAllowlists;
use crate::model_allowlist_rename::sync_renamed_model_allowlists;
use crate::model_patch::request::PatchRequest;
use crate::model_reload::live_ids::live_model_ids_snapshot;
// ast-grep-ignore: no-long-names - B841 exports the pinned name.
use crate::model_reload::verdict::raise_if_reload_degraded_serving as raise_if_degraded;
use crate::model_reload::verdict::{ReloadState, WrittenModel};
use crate::model_team_assignment::json::text_field;
use crate::model_team_assignment::store::deployment_from_row;
use crate::model_team_assignment::types::{PreparedUpdate, StoredDeployment};
use crate::model_write_fields::fields::{ModelPatch, can_attach_credential, can_set_session_tags};
use crate::model_write_fields::member::{MemberWrite, ModelWriteGrant};
use crate::team_fields::rows::TeamObjectCache;

pub(super) async fn apply<Cache>(
    service: &Service<'_, Cache>,
    request: &PatchRequest,
    raw: &JsonObject,
    members: Option<&Members<'_>>,
    row: &ProxyModelTable,
) -> Result<Option<JsonObject>, Failure>
where
    Cache: AccessGroupCache + AllowlistCache + TeamObjectCache,
{
    let stored = deployment_from_row(row)?;
    let before = dump(row)?;
    let team = text_field(&stored.model_info, "team_id");
    let write = MemberWrite::Update {
        patch: raw,
        existing: &before,
    };
    let grant = service
        .access
        .can_make_member_write(service.caller, team, members, write)
        .await?;
    let member = match grant {
        ModelWriteGrant::Authorized => None,
        ModelWriteGrant::MemberRouter(approved) => Some(approved),
    };
    let marker = check_fields(service, request, &stored, member.is_some())?;
    if !service.enabled {
        return Ok(None);
    }
    let data = params::prepare(request, &stored, &service.cipher, marker)?;
    let updated = Box::pin(persist(service, &stored, &data, marker, member)).await?;
    if data.model_name != stored.model_name {
        synchronize(service, &stored, &data.model_name).await?;
    }
    let after = dump(&updated)?;
    publish(service, &stored.model_id, &before, &after).await?;
    Ok(Some(after))
}

fn check_fields<Cache>(
    service: &Service<'_, Cache>,
    request: &PatchRequest,
    stored: &StoredDeployment,
    member: bool,
) -> Result<Option<bool>, Failure> {
    let fields: ModelPatch = serde_json::from_slice(&serde_json::to_vec(&stored.litellm_params)?)?;
    let incoming = request.fields.as_ref();
    can_attach_credential(
        incoming,
        Some(&fields),
        service.caller,
        false,
        &service.cipher,
    )?;
    can_set_session_tags(incoming, Some(&fields), service.caller)?;
    service
        .runtime
        .strategy(
            &service.cipher,
            stored,
            request.patch.litellm_params.as_ref(),
            member,
        )
        .map_err(Failure::Strategy)
}

async fn persist<Cache>(
    service: &Service<'_, Cache>,
    stored: &StoredDeployment,
    data: &PreparedUpdate,
    marker: Option<bool>,
    member: Option<MemberEdit<'_>>,
) -> Result<ProxyModelTable, Failure>
where
    Cache: Sync,
{
    let id = &stored.model_id;
    let actor = service
        .caller
        .user_id
        .as_deref()
        .unwrap_or(LITELLM_PROXY_ADMIN_NAME);
    if let Some(edit) = member {
        return edit.commit(service, id, data, actor).await;
    }
    let mut record = RowWrite::default();
    record
        .0
        .insert("updated_by".to_owned(), JsonData::String(actor.to_owned()));
    record.0.insert(
        "litellm_params".to_owned(),
        serde_json::from_str(&data.litellm_params)?,
    );
    if data.model_name != stored.model_name {
        record.0.insert(
            "model_name".to_owned(),
            JsonData::String(data.model_name.clone()),
        );
    }
    if marker.is_some() {
        record.0.insert(
            "model_info".to_owned(),
            serde_json::from_str(&data.model_info)?,
        );
    }
    let row = service
        .repository
        .table()?
        .update(record, id.clone())
        .await?
        .ok_or(Failure::Missing)?;
    Ok(ProxyModelTable::try_from(row)?)
}

async fn synchronize<Cache>(
    service: &Service<'_, Cache>,
    model: &StoredDeployment,
    new_name: &str,
) -> Result<(), Failure>
where
    Cache: AccessGroupCache + AllowlistCache,
{
    let catalog = service.runtime.snapshot();
    let client = Some(service.repository.prisma_client()?);
    let grants = PostgresModelGrants { client };
    let rename = ModelRename {
        model_id: &model.model_id,
        old_name: &model.model_name,
        new_name,
    };
    sync_groups_for_renamed_model(&grants, service.cache, catalog.as_deref(), &rename).await?;
    sync_renamed_model_allowlists(
        &grants,
        &PostgresAllowlists { client },
        service.cache,
        catalog.as_deref(),
        &rename,
    )
    .await?;
    Ok(())
}

async fn publish<Cache>(
    service: &Service<'_, Cache>,
    id: &str,
    before: &JsonObject,
    after: &JsonObject,
) -> Result<(), Failure>
where
    Cache: AccessGroupCache + TeamObjectCache,
{
    let catalog = service.runtime.snapshot().map(CatalogHandle::new);
    let live = live_model_ids_snapshot(catalog.as_ref());
    let outcome = service.runtime.reload().await;
    service.audit(id, before, Some(after))?;
    let written = [WrittenModel {
        id: id.to_owned(),
        model_info: after.get("model_info").cloned().unwrap_or(Json::Null),
    }];
    let state = ReloadState {
        before: &live,
        written: &written,
        still_desired: outcome.still_desired.as_ref(),
        live_after: outcome.live_after.as_ref(),
        catalog: catalog.as_ref(),
        environment: service.environment,
    };
    raise_if_degraded(&state, "update").map_err(Failure::Reload)
}
