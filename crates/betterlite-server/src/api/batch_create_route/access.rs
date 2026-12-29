use std::sync::Arc;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_config::sections::batch_route_support::Settings as FallbackSettings;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::batch_route_support::fallback::check_fallback_unservable;
use betterlite_core::api::file_credentials::routing::{
    authorize_model_for_key, authorized_credentials,
};
use betterlite_core::api::file_credentials::team::apply_team_credentials;
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_core::api::vertex_service_bindings::SLOT;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use secrecy::{ExposeSecret as _, SecretString};

use super::failure::{credentials_error, raised};
use crate::api::batch_list_route::credentials::NoProviders;
use crate::api::file_content_route::catalog::{ConfigCatalog, ContentGrants, vertex_fields};
use crate::api::file_content_route::ports::CatalogSlot as _;
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::routes::file_content::InstalledCatalog;
use crate::state::ServerState;
use crate::state::shared::Shared;

pub(in crate::api) enum CredentialUse {
    Upload,
    Batch,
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
        let slot = match usage {
            CredentialUse::Upload => None,
            CredentialUse::Batch => credentials.shift_remove(SLOT),
        };
        if let Some(Json::Text(id)) = slot {
            return vertex_fields(&self.shared, &id).map_err(|error| raised(&error, None));
        }
        // the catalog keeps deployment keys out of its rows; get_deployment_credentials_with_provider answers with the key
        if let Some(secret) = catalog.and_then(|installed| installed.provider_secret(model, None)) {
            let key = Json::Text(secret.expose_secret().to_owned());
            credentials.insert("api_key".to_owned(), key);
        }
        Ok(credentials)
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

    // apply_team_provider_credentials: the team's credentials for the fallback provider
    pub(in crate::api) fn apply_team(
        &self,
        data: &mut JsonObject,
        principal: &Principal,
        provider: &str,
    ) -> Result<(), TuningError> {
        let snapshot = CredentialSnapshot::new(Vec::new());
        let expansion = ExpansionContext {
            providers: &NoProviders,
            credentials: &snapshot,
            deployments: None,
        };
        let catalog = self.catalog.current();
        apply_team_credentials(data, catalog.as_deref(), principal, provider, &expansion)
            .map_err(|error| raised(&error, None))
    }

    // _raise_not_found_when_openai_fallback_unservable over the data's api_key
    pub(in crate::api) fn unservable(
        &self,
        data: &JsonObject,
        requested: Option<&str>,
        message: &str,
    ) -> Result<(), TuningError> {
        let api_key = text_of(data, "api_key").map(SecretString::from);
        check_fallback_unservable(requested, api_key.as_ref(), &self.fallback, message)
            .map_err(TuningError::Proxy)
    }
}
