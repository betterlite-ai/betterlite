use super::Call;
use crate::api::batch_create_route::failure::raised;
use crate::api::batch_list_route::credentials::NoProviders;
use crate::api::file_content_route::ports::CatalogSlot as _;
use crate::api::fine_tuning_routes::ports::TuningError;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::model_credentials::apply_team_trusted;
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;

impl Call<'_> {
    pub(super) fn apply_team(
        &self,
        data: &mut JsonObject,
        provider: &str,
    ) -> Result<Option<SecretString>, TuningError> {
        let snapshot = CredentialSnapshot::new(Vec::new());
        let expansion = ExpansionContext {
            providers: &NoProviders,
            credentials: &snapshot,
            deployments: None,
        };
        let catalog = self.route.access.catalog.current();
        let trusted = apply_team_trusted(
            data,
            catalog.as_deref(),
            self.principal,
            provider,
            &expansion,
        )
        .map_err(|error| raised(&error, None))?;
        // The catalog keeps its key separate from the connection fields so it never enters hook data.
        let key = trusted.and_then(|mut credentials| credentials.values.remove("api_key"));
        Ok(key.or_else(|| text_of(data, "api_key").map(SecretString::from)))
    }
}
