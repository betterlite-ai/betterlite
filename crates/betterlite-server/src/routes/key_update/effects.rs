use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::key_policy_fields::AliasRule;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::key_fields::policy::{PolicyOperation, PolicyRequestBody};
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_patch_fields::accessors::handle_update_object_permission as handle_object_permission; // ast-grep-ignore: no-long-names - LiteLLM names this object-permission update
use betterlite_server_management::key_patch_fields::{Row, string_of};
use betterlite_server_management::key_policy_fields::KeyClock;
use betterlite_server_management::key_policy_fields::alias::validate_key_alias_format;
use betterlite_server_management::key_policy_fields::columns::update_policy_request;
use betterlite_server_management::key_policy_fields::hooks::{
    KeyHooks, enforce_key_policy_hook, enforce_key_update_hook,
};
use betterlite_server_management::key_policy_fields::rotation::{
    RotationSwitches, set_key_rotation_fields,
};
use betterlite_server_management::key_policy_fields::unique_alias::enforce_unique_key_alias;
use betterlite_server_management::key_reassignment::existing_key::get_and_validate_existing_key;
use betterlite_server_management::key_update::changed_by::ChangedBy;
use betterlite_server_management::key_update::error::resolve_failure;
use betterlite_server_management::key_update::ports::{UpdateEffects, WriteMode};
use betterlite_server_management::key_update_write::effects::{
    SupervisedUpdateEvents, UpdateEvents as _,
};
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::ExposeSecret;

use super::checks::Checks;
use super::events;
use super::support::{
    NO_DATABASE, alias_uniqueness_failure, column_decode, failure, rotation_failure,
};
use crate::cost_estimate_route::deployments::DeploymentSet;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Composed;

mod authorize;
mod cache;
mod write;

pub(super) struct ProductionEffects<'deps> {
    pub(super) state: &'deps ServerState,
    pub(super) store: Option<&'deps PostgresStore>,
    pub(super) prisma: Option<PrismaClient<'deps>>,
    pub(super) caller: &'deps CreateCaller,
    pub(super) auth: &'deps UserAPIKeyAuth,
    pub(super) principal: &'deps Principal,
    pub(super) checks: &'deps Checks<'deps>,
    pub(super) hooks: &'deps KeyHooks,
    pub(super) hook_error: Option<&'deps CaughtFailure>,
    pub(super) composed: Option<&'deps Composed>,
    pub(super) cipher: &'deps StoredCipher<OsNonces, TracingDiagnostics>,
    pub(super) models: Option<&'deps ModelRepository<'deps>>,
    pub(super) deployments: Option<&'deps DeploymentSet>,
    pub(super) general: &'deps GeneralSettingsMap,
    pub(super) now: DateTime<Utc>,
    pub(super) changed_by: ChangedBy<'deps>,
    pub(super) zones: &'deps TimeZoneDatabase,
    pub(super) alias_rule: Option<AliasRule<'deps>>,
    pub(super) events: Option<SupervisedUpdateEvents<'deps>>,
}

#[cfg_attr(test, mutants::skip)]
#[async_trait]
impl UpdateEffects for ProductionEffects<'_> {
    async fn resolve(
        &self,
        data: &UpdateKeyRequest,
    ) -> Result<LiteLLMVerificationToken, CaughtFailure> {
        let token = data
            .base
            .key_fields
            .key
            .as_ref()
            .and_then(Option::as_ref)
            .map(ExposeSecret::expose_secret);
        let alias = data.base.base.key_alias.as_ref().and_then(Option::as_deref);
        get_and_validate_existing_key(token, alias, self.prisma)
            .await
            .map_err(|error| resolve_failure(&error))
    }

    async fn authorize(
        &self,
        data: &mut UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
    ) -> Result<(), CaughtFailure> {
        authorize::validate(self, data, existing).await
    }

    async fn update_hook(&self, data: &UpdateKeyRequest) -> Result<(), CaughtFailure> {
        if let Some(error) = self.hook_error {
            return Err(error.clone());
        }
        enforce_key_update_hook(self.hooks.update.as_ref(), data)
            .await
            .map_err(CaughtFailure::from)
    }

    fn upperbound(&self, data: &UpdateKeyRequest) -> Result<(), CaughtFailure> {
        authorize::upperbound(self, data)
    }

    async fn prepare(
        &self,
        data: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
    ) -> Result<Row, CaughtFailure> {
        write::prepare_values(self, data, existing).await
    }

    fn alias(&self, alias: Option<&str>) -> Result<(), CaughtFailure> {
        validate_key_alias_format(alias, self.alias_rule.as_ref()).map_err(CaughtFailure::Proxy)
    }

    async fn unique(
        &self,
        alias: Option<&str>,
        existing: &LiteLLMVerificationToken,
    ) -> Result<(), CaughtFailure> {
        let stored = existing.token.as_ref().map(ExposeSecret::expose_secret);
        enforce_unique_key_alias(alias, self.store, stored)
            .await
            .map_err(alias_uniqueness_failure)
    }

    fn rotate(
        &self,
        values: &mut Row,
        existing: &LiteLLMVerificationToken,
    ) -> Result<(), CaughtFailure> {
        apply_rotation(self, values, existing)
    }

    async fn policy(
        &self,
        data: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
        values: &Row,
    ) -> Result<(), CaughtFailure> {
        if let Some(error) = self.hook_error {
            return Err(error.clone());
        }
        let request = data.clone();
        enforce_key_policy_hook(self.hooks.policy.as_ref(), || {
            update_policy_request(
                PolicyOperation::Update,
                existing,
                values,
                PolicyRequestBody::Update(request),
            )
            .map_err(column_decode)
        })
        .await
        .map_err(CaughtFailure::from)
    }

    fn database(&self) -> Result<(), CaughtFailure> {
        if self.prisma.is_some() {
            return Ok(());
        }
        Err(failure(String::from("Not connected to DB!")))
    }

    async fn permission(
        &self,
        values: &mut Row,
        existing: &LiteLLMVerificationToken,
    ) -> Result<(), CaughtFailure> {
        let prisma = self
            .prisma
            .ok_or_else(|| failure(String::from(NO_DATABASE)))?;
        handle_object_permission(
            values,
            existing.object_permission_id.as_deref(),
            prisma,
            &[],
        )
        .await
        .map_err(CaughtFailure::from)
    }

    async fn write(
        &self,
        data: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
        values: Row,
        mode: WriteMode,
    ) -> Result<Option<Row>, CaughtFailure> {
        write::perform(self, data, existing, values, mode).await
    }

    async fn permissions_changed(
        &self,
        old: Option<&str>,
        new: Option<&str>,
    ) -> Result<(), CaughtFailure> {
        cache::permissions_changed(self, old, new).await
    }

    async fn evict(&self, hash: &str) -> Result<(), CaughtFailure> {
        cache::evict(self, hash).await
    }

    async fn groups(
        &self,
        data: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
        hash: &str,
    ) -> Result<(), CaughtFailure> {
        cache::groups(self, data, existing, hash).await
    }

    fn memory(&self, counter: &str, value: Decimal, ttl: u64) -> Result<(), CaughtFailure> {
        cache::memory(self, counter, value, ttl)
    }

    fn has_redis(&self) -> bool {
        cache::has_redis(self)
    }

    async fn redis(&self, counter: &str, value: Decimal, ttl: u64) -> Result<(), CaughtFailure> {
        cache::redis(self, counter, value, ttl).await
    }

    fn enqueue(
        &self,
        data: UpdateKeyRequest,
        existing: LiteLLMVerificationToken,
        response: &Option<Row>,
    ) {
        if let Some(events) = &self.events {
            events.schedule(
                events::updated(data, existing, response.as_ref()),
                self.caller.key_event_caller(),
                self.changed_by.event,
            );
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn apply_rotation(
    effects: &ProductionEffects<'_>,
    values: &mut Row,
    existing: &LiteLLMVerificationToken,
) -> Result<(), CaughtFailure> {
    let switches = RotationSwitches {
        auto_rotate: matches!(values.get("auto_rotate"), Some(JsonData::Bool(true))),
        store_virtual_keys: effects
            .state
            .config
            .sections
            .key_management_settings
            .store_virtual_keys,
    };
    let interval = values
        .get("rotation_interval")
        .and_then(string_of)
        .map(str::to_owned);
    let clock = KeyClock {
        now: effects.now,
        reset: &effects.state.config.sections.budget_reset,
        database: effects.zones,
    };
    set_key_rotation_fields(
        values,
        switches,
        interval.as_deref(),
        existing.key_alias.as_deref(),
        clock,
    )
    .map_err(rotation_failure)
}
