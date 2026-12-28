use super::{Call, Failure, Fields, ServerState, envelope, last_query_value, refused};
use crate::api::file_content_route::catalog::{ConfigCatalog, ContentGrants, failed};
use crate::api::{batch_list_route::credentials::NoProviders, vector_file_resolution::header_text};
use crate::state::entity_model_access::content::production_rule;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_context::cloud_storage::policy::{
    LegacyCloudSetting, TrustedCloudCredentials, allow_legacy,
};
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::{
    AuthorizedCredentialsError, RoutingOutcome, RoutingRequest, handle_model_based_routing,
};
use betterlite_core::api::file_credentials::{hints::ModelHints, team::apply_team_credentials};
use betterlite_core::api::managed_file_routes::{Target, target};
use betterlite_core::api::model_credentials::CredentialLookupError::Source;
use betterlite_core::api::model_credentials::{CredentialSource, trusted_snapshot};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::{controls::call_params::TrustedCredentials, decisions::Json};
use betterlite_router::deployment_credentials::params::CredentialParams;
use betterlite_router::deployment_credentials::selection::credential_deployment;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::OnceCell;

const LEGACY_SETTING: &str = "allow_legacy_cloud_file_ids";
pub(super) const STORAGE_FIELDS: [&str; 3] =
    ["s3_bucket_name", "s3_output_bucket_name", LEGACY_SETTING];

pub(super) async fn resolve(
    call: &Call<'_>,
    data: &mut Fields,
    provider: &str,
) -> Result<(Target, RoutingOutcome), Failure> {
    let server = &call.state.server;
    let installed = server.shared.router.get().map(|router| DeleteCatalog {
        view: ConfigCatalog { router },
        server,
        provider: None,
        trusted: OnceCell::new(),
    });
    let outcome = route(call, installed.as_ref(), data).await?;
    let mut selected = target(data, &call.path.rest, provider, &outcome).map_err(envelope)?;
    if let Some(mut catalog) = installed {
        if outcome.credentials.is_none() {
            catalog.provider = Some(provider);
            let context = ExpansionContext {
                providers: &NoProviders,
                credentials: &CredentialSnapshot::default(),
                deployments: None,
            };
            let principal = call.caller.principal;
            apply_team_credentials(data, Some(&catalog), principal, provider, &context)
                .map_err(|error| refused(500, &error))?;
        }
        selected.trusted = catalog.trusted.into_inner();
    }
    Ok((selected, outcome))
}

struct DeleteCatalog<'call> {
    view: ConfigCatalog,
    server: &'call ServerState,
    provider: Option<&'call str>,
    // The catalog returns only hook-safe fields. The first matching deployment supplies the private snapshot.
    trusted: OnceCell<TrustedCredentials>,
}

impl CredentialCatalog for DeleteCatalog<'_> {
    fn model_names(&self, team: Option<&str>) -> Result<Vec<String>, ProxyException> {
        self.view.model_names(team)
    }
    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, ProxyException> {
        self.view.model_access_groups()
    }
    fn deployments(&self) -> Result<Vec<DeploymentRow>, ProxyException> {
        self.view.deployments()
    }
    fn resolved_model_info(&self, model: &str) -> Result<Option<Fields>, ProxyException> {
        self.view.resolved_model_info(model)
    }
}

impl CredentialSource for DeleteCatalog<'_> {
    type Error = ProxyException;

    fn credentials_with_provider(
        &self,
        model: &str,
        team: Option<&str>,
    ) -> Result<Option<Fields>, ProxyException> {
        let catalog = self.view.router.catalog_snapshot();
        let Some(selected) =
            credential_deployment(&catalog, model, team).map_err(|error| failed(&error))?
        else {
            return Ok(None);
        };
        let params = &selected.deployment.litellm_params;
        let name = selected.model;
        let (prefix, _) = name.split_once('/').unwrap_or(("openai", ""));
        let provider = text_of(params, "custom_llm_provider").unwrap_or_else(|| prefix.to_owned());
        let mut trusted = project(params)?;
        if let Some(key) = text_of(params, "litellm_credential_name") {
            self.overlay(&key, &mut trusted)
                .map_err(|error| failed(&error))?;
        }
        if let Some(expected) = self.provider {
            if expected != provider {
                return Ok(None);
            }
            for field in STORAGE_FIELDS {
                trusted.values.remove(field);
            }
        }
        let mut fields = Fields::from([
            ("model".to_owned(), Json::Text(name)),
            ("custom_llm_provider".to_owned(), Json::Text(provider)),
        ]);
        for key in ["api_base", "api_version", "organization"] {
            if let Some(value) = trusted.values.get(key) {
                fields.insert(key.to_owned(), Json::Text(value.expose_secret().to_owned()));
            }
        }
        self.trusted
            .set(trusted)
            .map_err(|_duplicate| failed(&"Multiple file deployments selected"))?;
        Ok(Some(fields))
    }
}

fn project(params: &Fields) -> Result<TrustedCredentials, ProxyException> {
    let entry = CredentialParams::project(params).map_err(|error| failed(&error))?;
    let mut trusted = trusted_snapshot(&entry.fields);
    for (key, value) in entry.fields {
        if matches!(value, Json::Object(_) | Json::List(_)) {
            let text = serde_json::to_string(&value).map_err(|error| failed(&error))?;
            trusted.values.insert(key, SecretString::from(text));
        }
    }
    Ok(trusted)
}

fn legacy_enabled(value: JsonData) -> bool {
    let setting = match value {
        JsonData::Bool(flag) => LegacyCloudSetting::Boolean(flag),
        JsonData::String(text) => LegacyCloudSetting::Text(text),
        JsonData::Null | JsonData::Number(_) | JsonData::Array(_) | JsonData::Object(_) => {
            LegacyCloudSetting::Other
        }
    };
    allow_legacy(Some(&TrustedCloudCredentials::from(setting)))
}

impl DeleteCatalog<'_> {
    fn overlay(
        &self,
        key: &str,
        trusted: &mut TrustedCredentials,
    ) -> Result<(), serde_json::Error> {
        let entries = self.server.shared.credentials.get_credential_values(key);
        if entries.0.is_empty() {
            tracing::warn!("Credential '{key}' not found in credential_list");
        }
        for (field, value) in entries.0 {
            let raw = value.expose_json();
            let text = match raw {
                JsonData::Null => {
                    trusted.values.remove(&field);
                    continue;
                }
                setting if field == LEGACY_SETTING => legacy_enabled(setting).to_string(),
                JsonData::String(text) => text,
                JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_) => serde_json::to_string(&raw)?,
            };
            trusted.values.insert(field, SecretString::from(text));
        }
        Ok(())
    }
}

async fn route(
    call: &Call<'_>,
    catalog: Option<&DeleteCatalog<'_>>,
    data: &Fields,
) -> Result<RoutingOutcome, Failure> {
    let server = &call.state.server;
    let hints = ModelHints {
        body: text_of(data, "model"),
        query: last_query_value(call.parts.uri.query(), "model"),
        header: header_text(&call.parts.headers, "x-litellm-model"),
    };
    let request = RoutingRequest {
        file_id: &call.path.rest,
        hints: &hints,
        check_file_id_encoding: true,
    };
    let tracker = &server.shared.http.tracker;
    let rule = production_rule(server, call.caller.auth, tracker, catalog)?;
    let grants = ContentGrants::Entity {
        rule: &rule,
        max_recurse_depth: server.auth_model_patterns.max_recurse_depth,
    };
    let routing = handle_model_based_routing(catalog, &grants, &request, call.caller.principal);
    routing.await.map_err(denied)
}

fn denied(error: AuthorizedCredentialsError<ProxyException, ProxyException>) -> Failure {
    use AuthorizedCredentialsError::{Credentials, Unauthorized};
    match error {
        Unauthorized(source) | Credentials(Source { source, .. }) => Box::new(source),
        Credentials(cause) => refused(cause.status().unwrap_or(500), &cause),
    }
}

mod tests;
