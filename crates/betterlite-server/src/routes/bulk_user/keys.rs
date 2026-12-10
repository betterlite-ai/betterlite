mod tests;

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_user_writes::WritePorts;
use betterlite_db::key_user_writes::retry::{FailureEvent, FailureFuture, FailureSink};
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_db::tool_spend::TokioPause;
use betterlite_secrets::secret_codec::StoredCipher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_server_base::key_fields::decode::decode_group;
use betterlite_server_management::access_group_sync::key::postgres::PostgresKeyMembership;
use betterlite_server_management::key_policy_fields::KeyClock;
use betterlite_server_management::user_bulk_create::key::KeyInput;
use betterlite_server_management::user_bulk_create::ports::KeyResponse;
use rust_decimal::Decimal;

use super::error::CollaboratorError;
use super::{backend::JitterFactory as _, collaborators::Creation};
use crate::key_persistence::generation::generate_key_helper_fn;
use crate::key_persistence::input::{ArgsMap, GenerateKeyInput, TableName};
use crate::key_persistence::settings::{KeyPersistenceSettings, KeyPersistenceState};

pub(super) async fn generate(
    context: &Creation<'_>,
    input: &KeyInput<'_>,
) -> Result<KeyResponse, CollaboratorError> {
    let jitter = context.backend.dependencies.jitter.create()?;
    let availability = Availability::default();
    let prisma = PrismaClient {
        writer: context.backend.store.as_ref(),
        reader: context.backend.store.as_ref(),
        availability: &availability,
    };
    persist(context, input, prisma, jitter.as_ref()).await
}

async fn persist(
    context: &Creation<'_>,
    input: &KeyInput<'_>,
    prisma: PrismaClient<'_>,
    jitter: &dyn JitterSource,
) -> Result<KeyResponse, CollaboratorError> {
    let config = &context.backend.server.config;
    let settings = KeyPersistenceSettings::from_config(config);
    let configured = context.backend.dependencies.timezone.as_ref();
    let database = configured.map_err(Clone::clone)?;
    let membership = PostgresKeyMembership {
        client: Some(prisma),
    };
    let cipher = StoredCipher {
        settings: config.general_settings.cipher.clone(),
        nonces: context.backend.dependencies.nonces.clone(),
        diagnostics: TracingDiagnostics,
    };
    let state = KeyPersistenceState {
        database: Some(context.backend.store.as_ref()),
        models: None,
        configured: None,
        membership: &membership,
        cache: context.invalidation,
        settings: &settings,
        ports: WritePorts {
            clock: context.backend.dependencies.write_clock.as_ref(),
            jitter,
            pause: &TokioPause,
            sink: &KeyFailures,
        },
        clock: KeyClock {
            now: (context.backend.dependencies.now)(),
            reset: &config.sections.budget_reset,
            database,
        },
    };
    let row = generate_key_helper_fn(
        &state,
        &key_input(input),
        &cipher,
        &context.backend.dependencies.nonces,
    )
    .await?;
    Ok(decode_group(&row)?)
}

struct KeyFailures;
impl FailureSink for KeyFailures {
    fn record(&self, event: FailureEvent<'_>) -> FailureFuture<'_> {
        tracing::error!(
            call = event.call_type.as_str(),
            "bulk user key persistence failed"
        );
        Box::pin(async {})
    }
}

fn key_input(input: &KeyInput<'_>) -> GenerateKeyInput {
    let defaults = GenerateKeyInput::default();
    let mut result = GenerateKeyInput {
        table_name: Some(TableName::Key),
        user_id: Some(input.user_id.to_owned()),
        team_id: input.team_id.map(str::to_owned),
        agent_id: input.agent_id.map(str::to_owned),
        duration: input.duration.map(str::to_owned),
        key_alias: input.key_alias.map(str::to_owned),
        models: input.models.map(<[String]>::to_vec).unwrap_or_default(),
        blocked: input.blocked.copied(),
        spend: input.spend.map_or(Decimal::ZERO, |amount| amount.0),
        object_permission_id: input.object_permission_id.map(str::to_owned),
        ..defaults
    };
    fill_limits(&mut result, input);
    fill_maps(&mut result, input);
    result
}

fn fill_maps(result: &mut GenerateKeyInput, input: &KeyInput<'_>) {
    result.aliases = ArgsMap(Some(
        input
            .aliases
            .map(|value| value.0.clone())
            .unwrap_or_default(),
    ));
    result.config = ArgsMap(Some(
        input
            .config
            .map(|value| value.0.clone())
            .unwrap_or_default(),
    ));
    result.permissions = ArgsMap(Some(
        input
            .permissions
            .map(|value| value.0.clone())
            .unwrap_or_default(),
    ));
    result.metadata = ArgsMap(Some(
        input
            .metadata
            .map(|value| value.0.clone())
            .unwrap_or_default(),
    ));
    result.model_max_budget = ArgsMap(Some(
        input
            .model_max_budget
            .map(|value| value.0.clone())
            .unwrap_or_default(),
    ));
}

fn fill_limits(result: &mut GenerateKeyInput, input: &KeyInput<'_>) {
    result.max_parallel_requests = input.max_parallel_requests.copied();
    result.tpm_limit = input.tpm_limit.copied();
    result.rpm_limit = input.rpm_limit.copied();
    result.allowed_cache_controls = input
        .allowed_cache_controls
        .unwrap_or_default()
        .iter()
        .cloned()
        .map(JsonData::String)
        .collect();
    result.budget_fallbacks = input.budget_fallbacks.cloned();
    result.budget_limits = input.budget_limits.map(<[_]>::to_vec);
    result.model_rpm_limit = input.model_rpm_limit.map(|value| value.0.clone());
    result.model_tpm_limit = input.model_tpm_limit.map(|value| value.0.clone());
    result.mcp_rpm_limit = input.mcp_rpm_limit.cloned();
    result.tag_rpm_limit = input.tag_rpm_limit.cloned();
    result.guardrails = input.guardrails.map(<[String]>::to_vec);
    result.policies = input.policies.map(<[String]>::to_vec);
    result.prompts = input.prompts.map(<[String]>::to_vec);
}
