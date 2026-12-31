use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::Arc;

use super::ports::{OpenCall, OpenFailure};
use crate::state::{request_setup, shared::Shared};
use async_trait::async_trait;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model};
use betterlite_auth::key_context::model_access::ModelAccessError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::{GrantRequest, ModelGrant};
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_core::api::model_credentials::ROW_SLOT;
use betterlite_core::api::model_credentials::trusted_snapshot;
use betterlite_core::api::vertex_service_bindings::SLOT;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_logging::python_json::dumps_object;
use betterlite_models::controls::call_params::TrustedCredentials as Trusted;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_credentials::params::CredentialParams;
use betterlite_router::deployment_credentials::resolve::{held_deployment, selected_credentials};
use betterlite_router::deployment_credentials::selection::SelectedDeployment;
use betterlite_router::deployment_credentials::selection::credential_deployment;
use betterlite_router::deployment_credentials::selection::is_deployment_blocked;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use secrecy::SecretString;

use crate::api::file_read_route::production::catalog::pinned_metadata;
use crate::auth::entity_model_access::EntityModelRule;
use crate::auth::key_context::errors::model_exception;

pub(crate) static NO_CREDENTIALS: CredentialSnapshot = CredentialSnapshot::new(Vec::new());

// The installed router as the content route's catalog; a row keeps its resolved key, and only provider_secret hands it out.
pub(crate) struct ConfigCatalog {
    pub(crate) router: Arc<ProxyRouter>,
}

impl CredentialSource for ConfigCatalog {
    type Error = ProxyException;

    // docs/deviations/B1033.yaml row 4: a credential never travels in the request data, so the fields drop what redact_deployment drops
    fn credentials_with_provider(
        &self,
        model_id: &str,
        team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, ProxyException> {
        let snapshot = self.router.catalog_snapshot();
        let found = credential_deployment(&snapshot, model_id, team_id);
        let selected = found.map_err(|error| failed(&error))?;
        let pinned = |row| pinned_metadata(&snapshot, model_id, &row).map(Some);
        selected.map_or(Ok(None), pinned)
    }

    fn provider_secret(&self, model_id: &str, team_id: Option<&str>) -> Option<SecretString> {
        let selected = credential_deployment(&self.router.catalog_snapshot(), model_id, team_id)
            .ok()
            .flatten()?;
        match selected.deployment.litellm_params.get("api_key")? {
            Json::Text(key) => Some(SecretString::from(key.clone())),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        }
    }
}

pub(super) fn resolve_call(shared: &Shared, call: &mut OpenCall) -> Result<(), OpenFailure> {
    if let Some(snapshot) = &mut call.trusted
        && file_pins(shared, snapshot).map_err(|error| OpenFailure::Failure(error.to_string()))?
    {
        call.data.shift_remove("api_key");
    }
    Ok(())
}

pub(crate) fn vertex_fields(shared: &Shared, id: &str) -> Result<JsonObject, Box<ProxyException>> {
    let unavailable = || Box::new(failed(&"Vertex deployment no longer active"));
    let router = shared.router.get().ok_or_else(unavailable)?;
    let catalog = router.catalog_snapshot();
    catalog.id_index.get(id).ok_or_else(unavailable)?;
    let selected = credential_deployment(&catalog, id, None).map_err(|error| failed(&error))?;
    selected_fields(shared, &selected.ok_or_else(unavailable)?)
}

// the very row the metadata selected, so a twin id elsewhere in the catalog never answers
fn row_fields(shared: &Shared, id: &str, index: &str) -> Result<JsonObject, Box<ProxyException>> {
    let live = shared.router.get().map(|router| router.catalog_snapshot());
    let place = live.as_deref().zip(index.parse::<usize>().ok());
    let row = place.and_then(|(catalog, at)| catalog.models.get(at));
    let Some(pinned) = row.filter(|held| held.id() == Some(id) && !is_deployment_blocked(held))
    else {
        return Err(Box::new(failed(&"Vertex deployment no longer active")));
    };
    let selected = held_deployment(pinned).map_err(|error| failed(&error))?;
    selected_fields(shared, &selected)
}

// the selected row's own credentials with the live named overlay, the account serialized as text
pub(crate) fn selected_fields(
    shared: &Shared,
    selected: &SelectedDeployment,
) -> Result<JsonObject, Box<ProxyException>> {
    let entries = request_setup::snapshot(&shared.credentials.credential_list());
    let resolved = selected_credentials(selected, &entries).map_err(|error| failed(&error))?;
    let mut fields = resolved.fields;
    if let Some(Json::Object(account)) = fields.get("vertex_credentials") {
        let document = dumps_object(account);
        fields.insert("vertex_credentials".to_owned(), Json::Text(document));
    }
    Ok(fields)
}

pub(crate) fn file_pins(shared: &Shared, pins: &mut Trusted) -> Result<bool, Box<ProxyException>> {
    const LEGACY: &str = "allow_legacy_cloud_file_ids";
    let Some(id) = pins.values.remove(SLOT) else {
        return Ok(false);
    };
    let mut fields = match pins.values.remove(ROW_SLOT) {
        Some(index) => row_fields(shared, id.expose_secret(), index.expose_secret())?,
        None => vertex_fields(shared, id.expose_secret())?,
    };
    CredentialParams::project(&fields).map_err(|error| failed(&error))?;
    for key in [
        "extra_headers",
        "custom_endpoint",
        LEGACY,
        "vertex_ai_credentials",
        "vertex_ai_project",
        "vertex_ai_location",
    ] {
        let Some(value) = fields.get_mut(key) else {
            continue;
        };
        let text = match (key, &*value) {
            ("extra_headers", Json::Null) => "{}".to_owned(),
            ("vertex_ai_credentials", Json::Object(map)) => dumps_object(map),
            ("extra_headers", Json::Object(map))
                if map.values().all(|header| matches!(header, Json::Text(_))) =>
            {
                dumps_object(map)
            }
            ("custom_endpoint" | LEGACY, Json::Bool(flag)) => flag.to_string(),
            ("extra_headers" | "custom_endpoint", Json::Text(_))
            | (_, Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                let error = format!("invalid Vertex file field {key}");
                return Err(Box::new(failed(&error)));
            }
            (_, Json::Null | Json::Text(_)) => continue,
        };
        *value = Json::Text(text);
    }
    fields.shift_remove("model");
    pins.values.retain(|name, _| name == "model");
    pins.values.extend(trusted_snapshot(&fields).values);
    Ok(true)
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
        let snapshot = self.router.catalog_snapshot();
        self.router
            .catalog_queries(&snapshot, &self.router.indexes_snapshot())
            .lookup
            .get_model_names(team_id)
            .map_err(|error| failed(&error))
    }

    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, ProxyException> {
        let snapshot = self.router.catalog_snapshot();
        let indexes = self.router.indexes_snapshot();
        let queries = self.router.catalog_queries(&snapshot, &indexes);
        queries
            .access_groups
            .get_model_access_groups(&queries.lookup, None, None, None)
            .map_err(|error| failed(&error))
    }

    fn deployments(&self) -> Result<Vec<DeploymentRow>, ProxyException> {
        Ok(self
            .router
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
        credential_deployment(&self.router.catalog_snapshot(), model_id, None)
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
