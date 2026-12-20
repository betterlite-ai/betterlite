use std::collections::BTreeMap;
use std::fmt::Display;

use async_trait::async_trait;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model};
use betterlite_auth::key_context::model_access::ModelAccessError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::deployment_construction::ResolveError;
use betterlite_config::types::Config;
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::{GrantRequest, ModelGrant};
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_credentials::resolve::credentials_with_provider as resolve_credentials;
use betterlite_router::deployment_credentials::selection::credential_deployment;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router_ports::proxy_router::error::ProxyRouterError;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::auth::entity_model_access::EntityModelRule;
use crate::auth::key_context::errors::model_exception;

const ENTRY_KEY: &str = "__betterlite_config_entry";
static NO_CREDENTIALS: CredentialSnapshot = CredentialSnapshot::new(Vec::new());

#[derive(Debug, thiserror::Error)]
pub(super) enum CatalogError {
    #[error(transparent)]
    ModelInfo(ResolveError),
    #[error(transparent)]
    Router(ProxyRouterError),
}

pub(crate) struct ConfigCatalog {
    pub(super) router: Result<ProxyRouter, CatalogError>,
    pub(super) secrets: Vec<Option<SecretString>>,
}

impl ConfigCatalog {
    pub(crate) fn from_config(
        config: &Config,
        lookup: &SecretLookup,
        environment: &BTreeMap<String, String>,
    ) -> Self {
        let mut parts = match RouterParts::from_shared(config, false, lookup, environment) {
            Ok(parts) => parts,
            Err(error) => {
                return Self {
                    router: Err(CatalogError::ModelInfo(error)),
                    secrets: Vec::new(),
                };
            }
        };
        for (index, entry) in parts.entries.iter_mut().enumerate() {
            if !entry.model_info.contains_key("id") {
                let id = generate_model_id(&entry.model_name, &entry.litellm_params);
                entry.model_info.insert("id".to_owned(), Json::Text(id));
            }
            entry.litellm_params.shift_remove("api_key");
            entry
                .extra
                .insert(ENTRY_KEY.to_owned(), Json::Text(index.to_string()));
        }
        parts.drop_generated_ptu_ids(config);
        let router = ProxyRouter::build(parts).map_err(CatalogError::Router);
        let secrets = config
            .model_list
            .iter()
            .map(|deployment| deployment.litellm_params.api_key.clone())
            .collect();
        Self { router, secrets }
    }
}

impl CredentialSource for ConfigCatalog {
    type Error = ProxyException;

    fn credentials_with_provider(
        &self,
        model_id: &str,
        team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, ProxyException> {
        let router = self.router.as_ref().map_err(|error| failed(error))?;
        resolve_credentials(
            &router.catalog_snapshot(),
            model_id,
            team_id,
            &NO_CREDENTIALS,
        )
        .map(|credentials| credentials.map(|entry| entry.fields))
        .map_err(|error| failed(&error))
    }

    fn provider_secret(&self, model_id: &str, team_id: Option<&str>) -> Option<SecretString> {
        let selected = credential_deployment(
            &self.router.as_ref().ok()?.catalog_snapshot(),
            model_id,
            team_id,
        )
        .ok()
        .flatten()?;
        let Some(Json::Text(entry)) = selected.deployment.extra.get(ENTRY_KEY) else {
            return None;
        };
        let index: usize = entry.parse().ok()?;
        self.secrets.get(index)?.clone()
    }
}

pub(crate) fn failed(error: &dyn Display) -> ProxyException {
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
    fn model_names(&self, team_id: Option<&str>) -> Result<Vec<String>, ProxyException> {
        let router = self.router.as_ref().map_err(|error| failed(error))?;
        let snapshot = router.catalog_snapshot();
        router
            .catalog_queries(&snapshot)
            .lookup
            .get_model_names(team_id)
            .map_err(|error| failed(&error))
    }

    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, ProxyException> {
        let router = self.router.as_ref().map_err(|error| failed(error))?;
        let snapshot = router.catalog_snapshot();
        let queries = router.catalog_queries(&snapshot);
        queries
            .access_groups
            .get_model_access_groups(&queries.lookup, None, None, None)
            .map_err(|error| failed(&error))
    }

    fn deployments(&self) -> Result<Vec<DeploymentRow>, ProxyException> {
        Ok(self
            .router
            .as_ref()
            .map_err(|error| failed(error))?
            .catalog_snapshot()
            .models
            .iter()
            .map(|deployment| DeploymentRow {
                model_name: deployment.model_name.clone(),
                model_info: deployment.model_info.clone(),
            })
            .collect())
    }

    fn resolved_model_info(&self, model_id: &str) -> Result<Option<JsonObject>, ProxyException> {
        let router = self.router.as_ref().map_err(|error| failed(error))?;
        credential_deployment(&router.catalog_snapshot(), model_id, None)
            .map(|selected| selected.map(|entry| entry.deployment.model_info))
            .map_err(|error| failed(&error))
    }
}

pub(crate) enum ContentGrants<'request, Catalog> {
    Configured {
        max_recurse_depth: i64,
    },
    Entity {
        rule: &'request EntityModelRule,
        max_recurse_depth: i64,
    },
    Shared(&'request (dyn ModelGrant<Catalog, Error = ProxyException> + Sync)),
}

#[async_trait]
impl<Catalog: Sync> ModelGrant<Catalog> for ContentGrants<'_, Catalog> {
    type Error = ProxyException;

    async fn authorize(&self, request: &GrantRequest<'_, Catalog>) -> Result<(), ProxyException> {
        let (rule, depth) = match self {
            Self::Configured { max_recurse_depth } => (None, *max_recurse_depth),
            Self::Entity {
                rule,
                max_recurse_depth,
            } => (Some(*rule), *max_recurse_depth),
            Self::Shared(shared) => return shared.authorize(request).await,
        };
        let key = rule.map_or_else(
            || request.principal.source_key.0.as_ref(),
            |entry| entry.key.as_ref(),
        );
        key_grant(rule, key, request.model, depth)
            .await
            .map_err(|error| *error)
    }
}

static EMPTY_ALIASES: BTreeMap<String, String> = BTreeMap::new();
static UNRESOLVED_PROVIDER: UnresolvedProviderInference = UnresolvedProviderInference;

async fn key_grant(
    rule: Option<&EntityModelRule>,
    key: Option<&UserAPIKeyAuth>,
    model: &str,
    max_recurse_depth: i64,
) -> Result<(), Box<ProxyException>> {
    let context = ModelAccessContext {
        view: rule.and_then(|entry| entry.view.as_deref()),
        global_model_aliases: rule.map_or(&EMPTY_ALIASES, |entry| &entry.global_model_aliases),
        compaction: None,
        provider: rule
            .and_then(|entry| entry.provider.as_deref())
            .unwrap_or(&UNRESOLVED_PROVIDER),
        max_recurse_depth,
    };
    let admission = rule.map(|entry| entry.member_checks.admission(&context));
    let deps = ResolvedDeps {
        teams: rule.and_then(|entry| entry.teams.as_deref()),
        projects: rule.and_then(|entry| entry.projects.as_deref()),
        admission: admission.as_ref(),
        now: rule.map_or(0.0_f64, |entry| (entry.now)()),
    };
    let Some(token) = key else {
        return Ok(());
    };
    can_key_call_resolved_model(
        &RequestedModels::One(model.to_owned()),
        token,
        &context,
        &deps,
    )
    .await
    .map_err(|error| Box::new(model_exception(&ModelAccessError::Authorize(error))))
}
