use std::ptr::addr_eq;
use std::sync::OnceLock;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::parameters::CREDENTIAL_FIELDS;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::hints::ModelHints;
use betterlite_core::api::file_credentials::routing::{
    AuthorizedCredentialsError, RoutingOutcome, RoutingRequest, handle_model_based_routing,
};
use betterlite_core::api::file_credentials::team::apply_team_credentials;
use betterlite_core::api::managed_file_routes::{Target, target};
use betterlite_core::api::model_credentials::{
    CredentialLookupError, CredentialSource, trusted_snapshot,
};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::decisions::Json;
use betterlite_models::decisions::Json::Text;
use betterlite_reporting::safe_proxy_config::ConfigValue::{List, Object, Text as Setting};
use betterlite_router::deployment_credentials::params::CredentialParams;
use betterlite_router::deployment_credentials::selection::credential_deployment;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::{
    Call, DeploymentCatalog, Failure, Fields, ServerState, envelope, last_query_value, refused,
};
use crate::api::batch_list_route::credentials::NoProviders;
use crate::api::file_content_route::catalog::{ConfigCatalog, ContentGrants, failed};
use crate::api::vector_file_resolution::header_text;
use crate::state::entity_model_access::content::production_rule;

pub(super) async fn resolve(
    call: &Call<'_>,
    data: &mut Fields,
    provider: &str,
) -> Result<(Target, RoutingOutcome), Failure> {
    let server = &call.state.server;
    let principal = call.caller.principal;
    let installed = server.shared.router.get().map(|router| DeleteCatalog {
        view: ConfigCatalog { router },
        server,
        original: call.state.original.as_deref(),
        provider: None,
        trusted: OnceLock::new(),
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
    original: Option<&'call DeploymentCatalog>,
    provider: Option<&'call str>,
    // The catalog returns only hook-safe fields. The first matching deployment supplies the private snapshot.
    trusted: OnceLock<TrustedCredentials>,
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
        let row = selected.deployment;
        let params = &row.litellm_params;
        let name = selected.model;
        let (prefix, _) = name.split_once('/').unwrap_or(("openai", ""));
        let provider = text_of(params, "custom_llm_provider").unwrap_or_else(|| prefix.to_owned());
        if self.provider.is_some_and(|expected| expected != provider) {
            return Ok(None);
        }
        let mut trusted = project(params)?;
        let mut credential = text_of(params, "litellm_credential_name");
        if let Some(initial) = self.original
            && addr_eq(initial, catalog.as_ref())
            && let Some(index) = row.id().and_then(|id| catalog.id_index.get(id))
        {
            self.configure(*index, &mut trusted)?;
            let info = &self.server.config.sections.model_info_v1.deployments;
            credential = credential.or_else(|| info.get(*index)?.litellm_credential_name.clone());
        }
        self.overlay(credential, &mut trusted);
        let mut fields = Fields::from([
            ("model".to_owned(), Text(name)),
            ("custom_llm_provider".to_owned(), Text(provider)),
        ]);
        for key in ["api_base", "api_version", "organization"] {
            if let Some(value) = trusted.values.get(key) {
                fields.insert(key.to_owned(), Text(value.expose_secret().to_owned()));
            }
        }
        self.trusted
            .set(trusted)
            .map_err(|_| failed(&"Multiple file deployments selected"))?;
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

impl DeleteCatalog<'_> {
    fn overlay(&self, name: Option<String>, trusted: &mut TrustedCredentials) {
        if let Some(key) = name {
            let entries = self.server.shared.credentials.get_credential_values(&key);
            for (field, value) in entries.0 {
                let raw = value.expose_json();
                if raw.is_null() {
                    continue;
                }
                let text = raw.as_str().map_or_else(|| raw.to_string(), str::to_owned);
                trusted.values.insert(field, SecretString::from(text));
            }
        }
        if self.provider.is_some() {
            trusted.values.remove("s3_bucket_name");
            trusted.values.remove("s3_output_bucket_name");
            trusted.values.remove("allow_legacy_cloud_file_ids");
        }
    }

    // RouterParts keeps only common client fields. Supplement that initial snapshot with the declared credential fields.
    fn configure(&self, index: usize, auth: &mut TrustedCredentials) -> Result<(), ProxyException> {
        let config = &self.server.config;
        let environment = &self.server.shared.environment;
        let values = &mut auth.values;
        if let Some(List(models)) = config.document.values.get("model_list")
            && let Some(Object(row)) = models.get(index)
            && let Some(Object(params)) = row.get("litellm_params")
        {
            for field in CREDENTIAL_FIELDS {
                if let Some(Setting(text)) = params.get(field)
                    && !values.contains_key(field)
                {
                    let value = match text.strip_prefix("os.environ/") {
                        Some(key) => environment.get(key).ok_or_else(|| failed(&field))?,
                        None => text,
                    };
                    values.insert(field.to_owned(), SecretString::from(value.as_str()));
                }
            }
        }
        let aws = &config.sections.bedrock_settings.deployments;
        if let Some(settings) = aws.get(index)
            && let Some(tags) = &settings.session_tags
        {
            let list = serde_json::to_string(tags).map_err(|error| failed(&error))?;
            values.insert("aws_session_tags".to_owned(), SecretString::from(list));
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
    let rule = production_rule(
        server,
        call.caller.auth,
        &server.shared.http.tracker,
        catalog,
    )?;
    let grants = ContentGrants::Entity {
        rule: &rule,
        max_recurse_depth: server.auth_model_patterns.max_recurse_depth,
    };
    handle_model_based_routing(catalog, &grants, &request, call.caller.principal)
        .await
        .map_err(denied)
}

fn denied(error: AuthorizedCredentialsError<ProxyException, ProxyException>) -> Failure {
    match error {
        AuthorizedCredentialsError::Unauthorized(exception)
        | AuthorizedCredentialsError::Credentials(CredentialLookupError::Source {
            source: exception,
            ..
        }) => Box::new(exception),
        AuthorizedCredentialsError::Credentials(source) => {
            refused(source.status().unwrap_or(500), &source)
        }
    }
}

mod tests;
