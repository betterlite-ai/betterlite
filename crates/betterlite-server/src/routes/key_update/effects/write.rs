use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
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
use betterlite_server_management::key_patch_fields::error::KeyPatchError;
use betterlite_server_management::key_patch_fields::prepare::{
    PrepareContext, prepare_key_update_data,
};
use betterlite_server_management::key_patch_fields::transaction::KeyPatchWrite;
use betterlite_server_management::key_patch_fields::transaction::update_key_row_with_soft_budget as write_soft_budget; // ast-grep-ignore: no-long-names - LiteLLM names the soft-budget transaction this way
use betterlite_server_management::key_policy_fields::KeyClock;
use betterlite_server_management::key_update::ports::WriteMode;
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

// prisma_client.update_data(token=key, data={**update_values, "token": key})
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
    let clock = SystemWriteClock;
    let pause = TokioPause;
    let sink = LoggedFailure;
    let writes = KeyUserWrites {
        client: &session,
        ports: WritePorts {
            clock: &clock,
            jitter: &jitter,
            pause: &pause,
            sink: &sink,
        },
    };
    let updated = writes
        .update_key(requested, &fields)
        .await
        .map_err(|error| failure(error.to_string()))?;
    match updated.data {
        Some(model) => {
            let row = to_object(&model)
                .map_err(KeyPatchError::from)
                .map_err(CaughtFailure::from)?;
            Ok(Some(row))
        }
        None => Ok(None),
    }
}

// _update_key_row_with_soft_budget: the budget row and the key row in one transaction, naming who changed it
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
    Ok(Some(outcome.data))
}
