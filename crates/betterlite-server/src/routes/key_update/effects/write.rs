use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::KeyUpdateResult;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::key_user_writes::{KeyUserWrites, WritePorts};
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::tool_spend::TokioPause;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_server_base::key_fields::decode::to_object;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::management_guards::amounts::Amount as GuardAmount;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_patch_fields::Row;
use betterlite_server_management::key_patch_fields::prepare::{
    PrepareContext, prepare_key_update_data,
};
use betterlite_server_management::key_patch_fields::transaction::KeyPatchWrite;
use betterlite_server_management::key_patch_fields::transaction::update_key_row_with_soft_budget as write_soft_budget; // ast-grep-ignore: no-long-names - LiteLLM names the soft-budget transaction this way
use betterlite_server_management::key_policy_fields::KeyClock;
use betterlite_server_management::key_update::ports::WriteMode;
use betterlite_server_management::key_update::record;
use secrecy::ExposeSecret as _;

use super::ProductionEffects;
use crate::key_persistence::writes::key_write;
use crate::routes::key_update::support::{LoggedFailure, NO_DATABASE, failure};

#[cfg_attr(test, mutants::skip)]
pub(super) async fn prepare_values(
    effects: &ProductionEffects<'_>,
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
) -> Result<Row, CaughtFailure> {
    let clock = KeyClock {
        now: effects.now,
        reset: &effects.state.config.sections.budget_reset,
        database: effects.zones,
    };
    let mut warnings = Vec::new();
    let mut context = PrepareContext {
        existing,
        clock,
        flags: FeatureFlags {
            otel_v2_enabled: false,
        },
        models: effects.models,
        configured: effects.deployments.map(|set| &set.catalog),
        warnings: &mut warnings,
    };
    let values = prepare_key_update_data(data, effects.cipher, &mut context)
        .await
        .map_err(CaughtFailure::from)?;
    tracing::debug!(
        warnings = warnings.len(),
        "the key update metadata was prepared"
    );
    Ok(values)
}

#[cfg_attr(test, mutants::skip)]
pub(super) async fn perform(
    effects: &ProductionEffects<'_>,
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    values: Row,
    mode: WriteMode,
) -> Result<Option<Row>, CaughtFailure> {
    match mode {
        WriteMode::Ordinary => ordinary(effects, data, values).await,
        WriteMode::SoftBudget => soft(effects, data, existing, values).await,
    }
}

#[cfg_attr(test, mutants::skip)]
async fn ordinary(
    effects: &ProductionEffects<'_>,
    data: &UpdateKeyRequest,
    values: Row,
) -> Result<Option<Row>, CaughtFailure> {
    let Some(prisma) = effects.prisma else {
        return Err(failure(String::from(NO_DATABASE)));
    };
    let requested = data
        .base
        .key_fields
        .key
        .as_ref()
        .and_then(Option::as_ref)
        .ok_or_else(|| failure(String::from("Key not found.")))?;
    let fields = key_write(&values).map_err(|error| failure(error.to_string()))?;
    let session = prisma
        .writer
        .session()
        .await
        .map_err(|error| failure(error.to_string()))?;
    let jitter = SystemJitter::try_new().map_err(|error| failure(error.to_string()))?;
    let writes = KeyUserWrites {
        client: &session,
        ports: WritePorts {
            clock: &SystemWriteClock,
            jitter: &jitter,
            pause: &TokioPause,
            sink: &LoggedFailure,
        },
    };
    let updated = writes
        .update_key(requested, &fields)
        .await
        .map_err(|error| failure(error.to_string()))?;
    prisma_answer(updated)
}

// update_data answers the Prisma model dump, so the stored row is serialized through the key model
#[cfg_attr(test, mutants::skip)]
fn prisma_answer(updated: KeyUpdateResult) -> Result<Option<Row>, CaughtFailure> {
    let Some(model) = updated.data else {
        return Ok(Some(Row::new()));
    };
    let stored = updated
        .stored
        .as_ref()
        .and_then(|record| record.dict.as_ref());
    let dump = to_object(&model).map_err(|error| failure(error.to_string()))?;
    Ok(Some(record::prisma_record(dump, record::policies(stored))))
}

#[cfg_attr(test, mutants::skip)]
async fn soft(
    effects: &ProductionEffects<'_>,
    data: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    values: Row,
) -> Result<Option<Row>, CaughtFailure> {
    let Some(prisma) = effects.prisma else {
        return Err(failure(String::from(NO_DATABASE)));
    };
    let requested = data
        .base
        .key_fields
        .key
        .as_ref()
        .and_then(Option::as_ref)
        .ok_or_else(|| failure(String::from("Key not found.")))?;
    let soft_budget = data
        .update
        .soft_budget
        .flatten()
        .map(|value| GuardAmount::Finite(value.0));
    let write = KeyPatchWrite {
        key: requested.expose_secret(),
        soft_budget,
        values,
        existing_budget_id: existing.budget_id.as_deref(),
        changed_by: effects.changed_by.write,
        now: effects.now,
    };
    let outcome = write_soft_budget(prisma, &write)
        .await
        .map_err(CaughtFailure::from)?;
    if outcome.data.is_empty() {
        return Ok(Some(outcome.data));
    }
    let policies = stored_policies(prisma, &outcome.token).await?;
    Ok(Some(record::prisma_record(outcome.data, policies)))
}

const POLICIES_SQL: &str =
    "SELECT \"policies\" FROM \"LiteLLM_VerificationToken\" WHERE \"token\" = $1::text";

// The soft-budget transaction answers the model dump, which does not carry the policies column
#[cfg_attr(test, mutants::skip)]
async fn stored_policies(
    prisma: PrismaClient<'_>,
    token: &str,
) -> Result<Vec<JsonData>, CaughtFailure> {
    let session = prisma
        .writer
        .session()
        .await
        .map_err(|error| failure(error.to_string()))?;
    let Some(row) = session
        .query_opt(POLICIES_SQL, &[&token])
        .await
        .map_err(|error| failure(error.to_string()))?
    else {
        return Ok(Vec::new());
    };
    let policies: Option<Vec<String>> =
        row.try_get(0).map_err(|error| failure(error.to_string()))?;
    Ok(policies
        .unwrap_or_default()
        .into_iter()
        .map(JsonData::String)
        .collect())
}
