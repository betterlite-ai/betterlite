use std::sync::Arc;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_config::sections::batch_route_support::Settings as FallbackSettings;
use betterlite_core::api::batch_route_support::fallback::check_fallback_unservable;
use betterlite_core::api::file_credentials::routing::{
    authorize_model_for_key, authorized_credentials,
};
use betterlite_core::api::file_upload_routing::route::FILE_UPLOAD_CONTEXT;
use betterlite_core::api::model_credentials::{
    CredentialSource as _, apply_team_trusted, prepare_data_with_credentials,
};
use betterlite_core::api::vertex_service_bindings::SLOT;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_credentials::params::CredentialParams;
use betterlite_router::deployment_credentials::selection::credential_deployment;
use secrecy::{ExposeSecret as _, SecretString};

use super::failure::{credentials_error, raised};
use crate::api::batch_list_route::credentials::NoProviders;
use crate::api::file_content_route::catalog::{ConfigCatalog, ContentGrants, vertex_fields};
use crate::api::file_content_route::ports::CatalogSlot as _;
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::routes::file_content::InstalledCatalog;
use crate::state::shared::Shared;
use crate::state::{ServerState, request_setup};

const VERTEX_TARGET: [&str; 4] = [
    "api_base",
    "vertex_project",
    "vertex_location",
    "vertex_credentials",
];

pub(in crate::api) enum CredentialUse {
    Upload,
    Batch,
}

pub(in crate::api) struct ProviderArgs {
    pub(in crate::api) fields: JsonObject,
    pub(in crate::api) key: Option<SecretString>,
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
        if let CredentialUse::Upload = usage {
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
    ) -> Result<JsonObject, TuningError> {
        let authorized = self
            .credentials_for(principal, model, FILE_UPLOAD_CONTEXT, CredentialUse::Upload)
            .await?;
        let missing = || raised(&"Upload deployment no longer active", None);
        let router = self.shared.router.get().ok_or_else(missing)?;
        let catalog = router.catalog_snapshot();
        let name = if let Some(Json::Text(id)) = authorized.get(SLOT) {
            catalog.id_index.get(id).ok_or_else(missing)?;
            id.as_str()
        } else {
            model
        };
        let row = credential_deployment(&catalog, name, None)
            .map_err(|error| raised(&error, None))?
            .ok_or_else(missing)?;
        let mut params = row.deployment.litellm_params;
        // The authorized model includes any wildcard substitution.
        for key in ["model", "custom_llm_provider"] {
            if let Some(value) = authorized.get(key) {
                params.insert(key.to_owned(), value.clone());
            }
        }
        if let Some(Json::Text(credential)) = params.shift_remove("litellm_credential_name") {
            let entries = request_setup::snapshot(&self.shared.credentials.credential_list());
            for (key, value) in entries.values(&credential) {
                params.entry(key).or_insert(value);
            }
        }
        params.shift_remove(SLOT);
        CredentialParams::project(&params).map_err(|error| raised(&error, None))?;
        Ok(params)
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
        data: &JsonObject,
    ) -> Result<ProviderArgs, TuningError> {
        let snapshot = CredentialSnapshot::default();
        let expansion = ExpansionContext {
            providers: &NoProviders,
            credentials: &snapshot,
            deployments: None,
        };
        let mut args = data.clone();
        args.shift_remove(SLOT);
        let catalog = self.catalog.current();
        let trusted = apply_team_trusted(
            &mut args,
            catalog.as_deref(),
            principal,
            provider,
            &expansion,
        )
        .map_err(|error| raised(&error, None))?;
        let mut pins = trusted.unwrap_or_default().values;
        let mut key = pins.remove("api_key");
        if let Some(id) = pins.remove(SLOT) {
            let mut fields =
                vertex_fields(&self.shared, id.expose_secret()).map_err(TuningError::Proxy)?;
            fields.shift_remove("model");
            if let Some(Json::Text(value)) = fields.shift_remove("api_key") {
                key = Some(SecretString::from(value));
            }
            for field in VERTEX_TARGET {
                args.shift_remove(field);
            }
            let _snapshot = prepare_data_with_credentials(&mut args, &fields, None, false);
        }
        if let Some(Json::Text(value)) = args.shift_remove("api_key") {
            key.get_or_insert_with(|| SecretString::from(value));
        }
        Ok(ProviderArgs { fields: args, key })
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
