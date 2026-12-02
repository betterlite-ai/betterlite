use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model};
use betterlite_auth::key_context::model_access::ModelAccessError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::types::Config;
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::{GrantRequest, ModelGrant};
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::catalog_updates::entries::deployment_inputs;
use betterlite_router::deployment_credentials::error::CredentialError;
use betterlite_router::deployment_credentials::resolve::credentials_with_provider;
use betterlite_router::deployment_credentials::selection::credential_deployment;
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::deployment_identity::params::litellm_params;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::wildcard_catalog::error::PatternCatalogError;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use uuid::Uuid;

use crate::auth::entity_model_access::EntityModelRule;
use crate::auth::key_context::errors::model_exception;

// The config entry a deployment was built from, carried in model_info so its api_key stays a SecretString.
const ENTRY_KEY: &str = "__betterlite_config_entry";
// with no credential_list wired into this route, the named overlay is empty and the name is dropped
static NO_CREDENTIALS: CredentialSnapshot = CredentialSnapshot::new(Vec::new());

// A config deployment the router refused while loading; LiteLLM logs it and goes on with the rest.
#[derive(Debug, thiserror::Error)]
enum RegistrationError {
    #[error(transparent)]
    Invalid(#[from] InvalidDeployment),
    #[error(transparent)]
    Patterns(#[from] PatternCatalogError),
}

// The router's model list, built from the loaded config with every api_key kept out of the catalog itself.
pub(crate) struct ConfigCatalog {
    pub(super) catalog: DeploymentCatalog,
    pub(super) secrets: Vec<Option<SecretString>>,
}

impl ConfigCatalog {
    pub(crate) fn from_config(config: &Config) -> Self {
        let mut catalog = DeploymentCatalog::default();
        for (index, input) in deployment_inputs(&RouterParts::from_config(config, false).entries)
            .into_iter()
            .enumerate()
        {
            let mut params = input.litellm_params;
            params.shift_remove("api_key");
            // the marker travels in the entry's extra keys, which no catalog answer exposes
            let mut extra = input.extra;
            extra.insert(ENTRY_KEY.to_owned(), Json::Text(index.to_string()));
            let registered = litellm_params(&params)
                .and_then(|params| {
                    DeploymentSpec::new(input.model_name, params, input.model_info, extra, || {
                        Uuid::new_v4().to_string()
                    })
                })
                .map_err(RegistrationError::Invalid)
                .and_then(|spec| {
                    catalog
                        .index_patterns(&spec)
                        .map(|()| spec)
                        .map_err(RegistrationError::Patterns)
                });
            match registered {
                Ok(spec) => catalog.push(spec),
                Err(error) => {
                    tracing::error!(
                        "Error creating deployment: {error}, ignoring and continuing with other deployments."
                    );
                }
            }
        }
        let secrets = config
            .model_list
            .iter()
            .map(|deployment| deployment.litellm_params.api_key.clone())
            .collect();
        Self { catalog, secrets }
    }

    // The selected deployment's secret, found through the entry marker the build stamped into its extra keys.
    fn secret(&self, deployment: &DeploymentSpec) -> Option<SecretString> {
        let Some(Json::Text(entry)) = deployment.extra.get(ENTRY_KEY) else {
            return None;
        };
        let index: usize = entry.parse().ok()?;
        self.secrets.get(index)?.clone()
    }
}

impl CredentialSource for ConfigCatalog {
    type Error = ProxyException;

    // Router.get_deployment_credentials_with_provider, with the api_key from the secret store at the boundary
    fn credentials_with_provider(
        &self,
        model_id: &str,
        team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, ProxyException> {
        let Some(selected) =
            credential_deployment(&self.catalog, model_id, team_id).map_err(failed)?
        else {
            return Ok(None);
        };
        let Some(mut credentials) =
            credentials_with_provider(&self.catalog, model_id, team_id, &NO_CREDENTIALS)
                .map_err(failed)?
        else {
            return Ok(None);
        };
        if let Some(secret) = self.secret(&selected.deployment) {
            credentials.fields.insert(
                String::from("api_key"),
                Json::Text(secret.expose_secret().to_owned()),
            );
        }
        Ok(Some(credentials.fields))
    }
}

fn failed(error: CredentialError) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: error.to_string(),
        error_type: String::from("internal_server_error"),
        param: None,
        code: ExceptionCode::Status(500),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

impl CredentialCatalog for ConfigCatalog {
    fn model_names(&self, _team_id: Option<&str>) -> Result<Vec<String>, ProxyException> {
        Ok(self
            .catalog
            .models
            .iter()
            .map(|deployment| deployment.model_name.clone())
            .collect())
    }

    // an empty map is the only answer, so cargo-mutants' default replacement is equivalent
    #[cfg_attr(test, mutants::skip)]
    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, ProxyException> {
        Ok(IndexMap::new())
    }

    fn deployments(&self) -> Result<Vec<DeploymentRow>, ProxyException> {
        Ok(self
            .catalog
            .models
            .iter()
            .map(|deployment| DeploymentRow {
                model_name: deployment.model_name.clone(),
                model_info: deployment.model_info.clone(),
            })
            .collect())
    }

    fn resolved_model_info(&self, model_id: &str) -> Result<Option<JsonObject>, ProxyException> {
        let Some(selected) =
            credential_deployment(&self.catalog, model_id, None).map_err(failed)?
        else {
            return Ok(None);
        };
        Ok(Some(selected.deployment.model_info))
    }
}

pub(crate) struct ConfigGrants {
    pub(crate) max_recurse_depth: i64,
}

#[async_trait]
impl ModelGrant<ConfigCatalog> for ConfigGrants {
    type Error = ProxyException;

    async fn authorize(
        &self,
        request: &GrantRequest<'_, ConfigCatalog>,
    ) -> Result<(), ProxyException> {
        let context = key_context(self.max_recurse_depth);
        let deps = ResolvedDeps {
            teams: None,
            projects: None,
            admission: None,
            now: 0.0_f64,
        };
        key_grant(
            request.principal.source_key.0.as_ref(),
            request.model,
            &context,
            &deps,
        )
        .await
    }
}

// the per-request grant: the rule the auth stage left behind, or the shared key-level check without one
pub(crate) struct RuleGrants<'request, Grants> {
    pub(crate) shared: &'request Grants,
    pub(crate) rule: Option<&'request EntityModelRule>,
    pub(crate) max_recurse_depth: i64,
}

#[async_trait]
impl<Catalog, Grants> ModelGrant<Catalog> for RuleGrants<'_, Grants>
where
    Catalog: Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    type Error = ProxyException;

    async fn authorize(&self, request: &GrantRequest<'_, Catalog>) -> Result<(), ProxyException> {
        let Some(rule) = self.rule else {
            return self.shared.authorize(request).await;
        };
        // can_key_call_resolved_model over the routed model: key, team, member scope and project
        let context = ModelAccessContext {
            view: rule.view.as_deref(),
            global_model_aliases: &rule.global_model_aliases,
            compaction: None,
            provider: rule.provider.as_deref().unwrap_or(&UNRESOLVED_PROVIDER),
            max_recurse_depth: self.max_recurse_depth,
        };
        let admission = rule.member_checks.admission(&context);
        let deps = ResolvedDeps {
            teams: rule.teams.as_deref(),
            projects: rule.projects.as_deref(),
            admission: Some(&admission),
            now: (rule.now)(),
        };
        key_grant(rule.key.as_ref(), request.model, &context, &deps).await
    }
}

static EMPTY_ALIASES: BTreeMap<String, String> = BTreeMap::new();
static UNRESOLVED_PROVIDER: UnresolvedProviderInference = UnresolvedProviderInference;

fn key_context(max_recurse_depth: i64) -> ModelAccessContext<'static> {
    ModelAccessContext {
        view: None,
        global_model_aliases: &EMPTY_ALIASES,
        compaction: None,
        provider: &UNRESOLVED_PROVIDER,
        max_recurse_depth,
    }
}

// both grants end in the proxy's resolved-model check, which has nothing to check without a key
async fn key_grant(
    key: Option<&UserAPIKeyAuth>,
    model: &str,
    context: &ModelAccessContext<'_>,
    deps: &ResolvedDeps<'_>,
) -> Result<(), ProxyException> {
    let Some(token) = key else {
        return Ok(());
    };
    can_key_call_resolved_model(
        &RequestedModels::One(model.to_owned()),
        token,
        context,
        deps,
    )
    .await
    .map_err(|error| model_exception(&ModelAccessError::Authorize(error)))
}
