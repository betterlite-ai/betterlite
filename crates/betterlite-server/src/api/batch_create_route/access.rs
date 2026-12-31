use std::sync::Arc;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_config::sections::batch_route_support::Settings as FallbackSettings;
use betterlite_config::sections::routing_timeouts::Settings as TimeoutSettings;
use betterlite_core::api::batch_route_support::fallback::check_fallback_unservable;
use betterlite_core::api::executed_batch_input::row::batch_error;
use betterlite_core::api::file_credentials::routing::{
    authorize_model_for_key, authorized_credentials,
};
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_core::api::model_credentials::{apply_team_trusted, prepare_data_with_credentials};
use betterlite_core::api::vertex_service_bindings::SLOT;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_openai::openai_base_config::Object;
use betterlite_router::deployment_credentials::params::CredentialParams;
use betterlite_router::deployment_credentials::selection::credential_deployment;
use secrecy::{ExposeSecret as _, SecretString};

use super::failure::{credentials_error, raised};
use crate::api::anthropic_messages_routes::errors::blocked::decision_json;
use crate::api::batch_list_route::credentials::NoProviders;
use crate::api::file_content_route::catalog::{ConfigCatalog, ContentGrants, vertex_fields};
use crate::api::file_content_route::ports::CatalogSlot as _;
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::routes::file_content::InstalledCatalog;
use crate::state::shared::Shared;
use crate::state::{ServerState, request_setup};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum CredentialUse {
    Upload,
    Batch,
}

pub(in crate::api) struct ProviderArgs {
    pub(in crate::api) fields: JsonObject,
    pub(in crate::api) key: Option<SecretString>,
    pub(in crate::api) team: bool,
}

// the installed router as the credential catalog, the caller's grants and the fallback settings every batch route resolves a model or provider through
pub(in crate::api) struct ModelAccess {
    pub(in crate::api) catalog: InstalledCatalog,
    pub(in crate::api) grants: ContentGrants<'static, ConfigCatalog>,
    shared: Arc<Shared>,
    fallback: FallbackSettings,
}

impl ModelAccess {
    pub(in crate::api) fn new(server: &ServerState) -> Self {
        Self {
            catalog: InstalledCatalog {
                routers: Arc::clone(&server.shared.router),
            },
            grants: ContentGrants::Configured {
                max_recurse_depth: server.auth_model_patterns.max_recurse_depth,
            },
            shared: Arc::clone(&server.shared),
            fallback: server.config.sections.batch_route_support.clone(),
        }
    }

    // get_authorized_credentials_for_model under the caller's grants
    pub(in crate::api) async fn credentials(
        &self,
        principal: &Principal,
        model: &str,
        operation_context: &str,
    ) -> Result<JsonObject, TuningError> {
        self.credentials_for(principal, model, operation_context, CredentialUse::Batch)
            .await
    }

    pub(in crate::api) async fn credentials_for(
        &self,
        principal: &Principal,
        model: &str,
        operation_context: &str,
        usage: CredentialUse,
    ) -> Result<JsonObject, TuningError> {
        let catalog = self.catalog.current();
        let authorized = authorized_credentials(
            catalog.as_deref(),
            &self.grants,
            model,
            principal,
            operation_context,
        );
        let mut credentials = Box::pin(authorized).await.map_err(credentials_error)?;
        if usage == CredentialUse::Upload {
            return Ok(credentials);
        }
        if let Some(Json::Text(id)) = credentials.shift_remove(SLOT) {
            return vertex_fields(&self.shared, &id).map_err(|error| raised(&error, None));
        }
        // the catalog keeps deployment keys out of its rows; get_deployment_credentials_with_provider answers with the key
        if let Some(secret) = catalog.and_then(|installed| installed.provider_secret(model, None)) {
            let key = Json::Text(secret.expose_secret().to_owned());
            credentials.insert("api_key".to_owned(), key);
        }
        Ok(credentials)
    }

    // Balanced uploads give inline deployment fields precedence over named credentials.
    pub(in crate::api) async fn upload_params(
        &self,
        principal: &Principal,
        model: &str,
        resolution: &ResolutionContext<'_>,
        (data, settings): (&Object, &TimeoutSettings),
    ) -> Result<JsonObject, TuningError> {
        let installed = self.catalog.current();
        authorize_model_for_key(installed.as_deref(), &self.grants, model, principal)
            .await
            .map_err(|error| TuningError::Proxy(Box::new(error)))?;
        let missing = || raised(&"Upload deployment no longer active", None);
        let catalog = installed.ok_or_else(missing)?.router.catalog_snapshot();
        let row = credential_deployment(&catalog, model, None)
            .map_err(|error| raised(&error, None))?
            .ok_or_else(missing)?;
        let mut params = row.deployment.litellm_params;
        let provider = upload_provider(&params, &row.model, resolution)?;
        params.insert("custom_llm_provider".to_owned(), Json::Text(provider));
        params.insert("model".to_owned(), Json::Text(row.model));
        let timeout = upload_timeout(data, &params, settings);
        params.insert("timeout".to_owned(), timeout);
        self.fill_missing(&mut params)?;
        params.shift_remove(SLOT);
        CredentialParams::project(&params).map_err(|error| raised(&error, None))?;
        Ok(params)
    }

    fn fill_missing(&self, params: &mut JsonObject) -> Result<(), TuningError> {
        let name = match params.shift_remove("litellm_credential_name") {
            None | Some(Json::Null) => return Ok(()),
            Some(Json::Text(name)) => name,
            Some(Json::Bool(_) | Json::Object(_) | Json::List(_) | Json::Number(_)) => {
                return Err(raised(&"litellm_credential_name must be a string", None));
            }
        };
        let list = self.shared.credentials.credential_list();
        let entries = request_setup::snapshot(&list);
        if let Some(entry) = entries.find(&name) {
            for (field, value) in &entry.credential_values {
                params.entry(field.clone()).or_insert_with(|| value.clone());
            }
        } else {
            tracing::warn!(
                "litellm_credential_name={name} matched none of the {} loaded credentials; the request runs without it",
                list.len()
            );
        }
        Ok(())
    }

    // a unified id's deployment: Router.resolve_model_name_from_model_id, falling back to the id, then authorize_model_for_key
    pub(in crate::api) async fn authorize_deployment(
        &self,
        principal: &Principal,
        model_id: &str,
    ) -> Result<(), TuningError> {
        let resolved = self.catalog.routers.get().and_then(|router| {
            let snapshot = router.catalog_snapshot();
            let indexes = router.indexes_snapshot();
            let queries = router.catalog_queries(&snapshot, &indexes);
            queries.lookup.resolve_model_name(Some(model_id)).ok()?
        });
        let model = resolved.as_deref().unwrap_or(model_id);
        let catalog = self.catalog.current();
        authorize_model_for_key(catalog.as_deref(), &self.grants, model, principal)
            .await
            .map_err(|exception| TuningError::Proxy(Box::new(exception)))
    }

    // Hooks and response headers read the original request, so team secrets need a private copy.
    pub(in crate::api) fn provider_args(
        &self,
        principal: &Principal,
        provider: &str,
        mut fields: JsonObject,
    ) -> Result<ProviderArgs, TuningError> {
        let snapshot = CredentialSnapshot::new(Vec::new());
        let expansion = ExpansionContext {
            providers: &NoProviders,
            credentials: &snapshot,
            deployments: None,
        };
        let catalog = self.catalog.current();
        let source = catalog.as_deref();
        fields.shift_remove(SLOT);
        let trusted = apply_team_trusted(&mut fields, source, principal, provider, &expansion)
            .map_err(|error| raised(&error, None))?;
        let team = trusted.is_some();
        let mut pins = trusted.unwrap_or_default().values;
        let mut key = pins.remove("api_key");
        if let Some(id) = pins.remove(SLOT) {
            let mut vertex =
                vertex_fields(&self.shared, id.expose_secret()).map_err(TuningError::Proxy)?;
            vertex.shift_remove("model");
            if let Some(Json::Text(value)) = vertex.shift_remove("api_key") {
                key = Some(SecretString::from(value));
            }
            fields.shift_remove("api_base");
            fields.shift_remove("vertex_project");
            fields.shift_remove("vertex_location");
            fields.shift_remove("vertex_credentials");
            let _snapshot = prepare_data_with_credentials(&mut fields, &vertex, None, false);
        }
        if let Some(Json::Text(value)) = fields.shift_remove("api_key") {
            key.get_or_insert_with(|| SecretString::from(value));
        }
        Ok(ProviderArgs { fields, key, team })
    }

    pub(in crate::api) fn unservable(
        &self,
        key: Option<&SecretString>,
        requested: Option<&str>,
        message: &str,
    ) -> Result<(), TuningError> {
        check_fallback_unservable(requested, key, &self.fallback, message)
            .map_err(TuningError::Proxy)
    }
}

fn upload_provider(
    params: &JsonObject,
    model: &str,
    resolution: &ResolutionContext<'_>,
) -> Result<String, TuningError> {
    let declared = match params.get("custom_llm_provider") {
        Some(Json::Text(name)) => Some(name.as_str()),
        Some(Json::Null) | None => None,
        Some(Json::Bool(_) | Json::Object(_) | Json::List(_) | Json::Number(_)) => {
            return Err(raised(&"custom_llm_provider must be a string", None));
        }
    };
    let request = ResolutionRequest {
        model,
        custom_llm_provider: declared,
        api_base: None,
        api_key: None,
    };
    let inferred = resolve(&request, resolution)
        .map_err(|error| TuningError::Proxy(Box::new(batch_error(400, &error.to_string()))))?;
    let provider = declared
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| inferred.provider.slug());
    Ok(provider.to_owned())
}

pub(super) fn upload_timeout(data: &Object, row: &JsonObject, settings: &TimeoutSettings) -> Json {
    let fields = ["timeout", "request_timeout"];
    let caller = fields.map(|key| data.get(key).map(decision_json));
    let deployment = fields.map(|key| row.get(key));
    for value in caller.iter().map(Option::as_ref).chain(deployment) {
        match value {
            None | Some(Json::Null) => {}
            Some(Json::Number(number)) if number.as_f64() == Some(0.0_f64) => {}
            Some(Json::Text(text)) if text.is_empty() => {}
            Some(deadline) => return deadline.clone(),
        }
    }
    let global = settings.global;
    [
        global.explicitly_set.then_some(global.seconds),
        settings.router.timeout,
        Some(global.seconds),
        settings.router.default_timeout,
    ]
    .into_iter()
    .flatten()
    .find(|seconds| *seconds != 0.0_f64)
    .map_or(Json::Null, |seconds| Json::Text(seconds.to_string()))
}
