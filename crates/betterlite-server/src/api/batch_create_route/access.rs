use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_config::sections::batch_route_support::Settings as FallbackSettings;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::batch_route_support::fallback::check_fallback_unservable;
use betterlite_core::api::file_credentials::routing::authorized_credentials;
use betterlite_core::api::file_credentials::team::apply_team_credentials;
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use secrecy::{ExposeSecret as _, SecretString};

use super::failure::{credentials_error, raised};
use crate::api::batch_list_route::credentials::NoProviders;
use crate::api::file_content_route::catalog::{ConfigCatalog, ContentGrants};
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::state::ServerState;

// the credential catalog, the caller's grants and the fallback settings every batch route resolves a model or provider through
pub(in crate::api) struct ModelAccess {
    pub(in crate::api) catalog: ConfigCatalog,
    pub(in crate::api) grants: ContentGrants<'static, ConfigCatalog>,
    fallback: FallbackSettings,
}

impl ModelAccess {
    pub(in crate::api) fn new(server: &ServerState) -> Self {
        let construction =
            RouterConstruction::read(&server.shared.secrets, &server.shared.environment);
        Self {
            catalog: ConfigCatalog::from_config(&server.config, construction),
            grants: ContentGrants::Configured {
                max_recurse_depth: server.auth_model_patterns.max_recurse_depth,
            },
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
        let authorized = authorized_credentials(
            Some(&self.catalog),
            &self.grants,
            model,
            principal,
            operation_context,
        );
        let mut credentials = Box::pin(authorized).await.map_err(credentials_error)?;
        // the catalog keeps deployment keys out of its rows; get_deployment_credentials_with_provider answers with the key
        if let Some(secret) = self.catalog.provider_secret(model, None) {
            let key = Json::Text(secret.expose_secret().to_owned());
            credentials.insert("api_key".to_owned(), key);
        }
        Ok(credentials)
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
        apply_team_credentials(data, Some(&self.catalog), principal, provider, &expansion)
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
