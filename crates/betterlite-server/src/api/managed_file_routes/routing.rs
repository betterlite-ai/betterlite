use std::sync::OnceLock;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_config::sections::cloud_storage::RawSetting;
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
use betterlite_router::deployment_credentials::resolve::credentials_with_provider;
use betterlite_router::deployment_credentials::selection::credential_deployment;
use indexmap::IndexMap;
use secrecy::SecretString;

use super::{Call, Failure, Fields, ServerState, envelope, last_query_value, refused};
use crate::api::batch_list_route::credentials::NoProviders;
use crate::api::file_content_route::catalog::{ConfigCatalog, ContentGrants, failed};
use crate::api::vector_file_resolution::header_text;
use crate::state::entity_model_access::content::production_rule;
use crate::state::request_setup::snapshot;

pub(super) async fn resolve(
    call: &Call<'_>,
    data: &mut Fields,
    provider: &str,
) -> Result<(Target, RoutingOutcome), Failure> {
    let server = &call.state.server;
    let principal = call.caller.principal;
    let credentials = snapshot(&server.shared.credentials.credential_list());
    let installed = server.shared.router.get().map(|router| DeleteCatalog {
        view: ConfigCatalog { router },
        server,
        credentials: &credentials,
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
                credentials: &credentials,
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
    credentials: &'call CredentialSnapshot,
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
        let Some(mut entry) = credentials_with_provider(&catalog, model, team, self.credentials)
            .map_err(|error| failed(&error))?
        else {
            return Ok(None);
        };
        let fields = &mut entry.fields;
        if self.provider.is_some_and(|provider| {
            text_of(fields, "custom_llm_provider").as_deref() != Some(provider)
        }) {
            return Ok(None);
        }
        let row = credential_deployment(&catalog, model, team)
            .map_err(|error| failed(&error))?
            .ok_or_else(|| failed(&"Missing file deployment"))?
            .deployment;
        let index = self.server.executor.deployments.iter().position(|item| {
            Some(item.model_id.as_str()) == row.id() && item.model_group == row.model_name
        });
        let info = &self.server.config.sections.model_info_v1.deployments;
        if !row.litellm_params.contains_key("litellm_credential_name")
            && let Some(deployment) = index.and_then(|position| info.get(position))
            && let Some(name) = &deployment.litellm_credential_name
        {
            let mut values = self.credentials.values(name);
            values.shift_remove("model");
            values.shift_remove("custom_llm_provider");
            fields.extend(values);
        }
        self.capture(fields, index)?;
        Ok(Some(entry.fields))
    }
}

impl DeleteCatalog<'_> {
    fn capture(&self, fields: &mut Fields, index: Option<usize>) -> Result<(), ProxyException> {
        let mut trusted = trusted_snapshot(fields);
        if let Some(position) = index {
            self.configure(position, &mut trusted);
        }
        for key in ["vertex_credentials", "allow_legacy_cloud_file_ids"] {
            if let Some(value @ (Json::Object(_) | Json::Bool(_))) = fields.get(key) {
                let text = serde_json::to_string(value).map_err(|error| failed(&error))?;
                trusted
                    .values
                    .insert(key.to_owned(), SecretString::from(text));
            }
        }
        fields.retain(|name, _| {
            matches!(
                name.as_str(),
                "model" | "custom_llm_provider" | "api_base" | "api_version" | "organization"
            )
        });
        self.trusted
            .set(trusted)
            .map_err(|_| failed(&"Multiple file deployments selected"))
    }

    fn configure(&self, index: usize, trusted: &mut TrustedCredentials) {
        let settings = &self.server.config.sections;
        let values = &mut trusted.values;
        let mut fill = |key: &str, value: Option<&str>| {
            if let Some(text) = value {
                values
                    .entry(key.to_owned())
                    .or_insert_with(|| SecretString::from(text));
            }
        };
        if let Some(gcs) = settings.vertex_gcs_settings.deployments.get(index) {
            fill("gcs_bucket_name", gcs.gcs_bucket_name.as_deref());
            fill("bucket_name", gcs.bucket_name.as_deref());
        }
        if let Some(s3) = settings.bedrock_services_s3_access.deployments.get(index) {
            fill("s3_bucket_name", s3.bucket_name.as_deref());
            fill("s3_output_bucket_name", s3.output_bucket_name.as_deref());
            fill("s3_encryption_key_id", s3.encryption_key_id.as_deref());
            fill("s3_bucket_owner", s3.bucket_owner.as_deref());
        }
        if let Some(location) = settings.bedrock_services_s3_signing.deployments.get(index) {
            fill("s3_region_name", location.region_name.as_deref());
            fill("s3_endpoint_url", location.endpoint_url.as_deref());
        }
        if let Some(azure) = settings.azure_credentials.deployments.get(index) {
            fill("tenant_id", azure.tenant_id.as_deref());
            fill("client_id", azure.client_id.as_deref());
            fill("azure_username", azure.azure_username.as_deref());
            fill("azure_scope", Some(&azure.azure_scope));
        }
        if let Some(flag) = settings.cloud_storage.deployment_legacy.get(index) {
            let value = match flag {
                RawSetting::Boolean(enabled) => Some(enabled.to_string()),
                RawSetting::Text(text) => Some(text.clone()),
                RawSetting::Other(_) => None,
            };
            fill("allow_legacy_cloud_file_ids", value.as_deref());
        }
        self.secrets(index, trusted);
    }

    fn secrets(&self, index: usize, trusted: &mut TrustedCredentials) {
        let settings = &self.server.config.sections;
        let values = &mut trusted.values;
        let mut fill = |key: &str, value: Option<&SecretString>| {
            if let Some(secret) = value {
                values
                    .entry(key.to_owned())
                    .or_insert_with(|| secret.clone());
            }
        };
        if let Some(keys) = settings.bedrock_aws_settings.deployments.get(index) {
            fill("s3_access_key_id", keys.access_key_id.as_ref());
            fill("s3_secret_access_key", keys.secret_access_key.as_ref());
        }
        if let Some(azure) = settings.azure_credentials.deployments.get(index) {
            fill("azure_ad_token", azure.azure_ad_token.as_ref());
            fill("client_secret", azure.client_secret.as_ref());
            fill("azure_password", azure.azure_password.as_ref());
        }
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
