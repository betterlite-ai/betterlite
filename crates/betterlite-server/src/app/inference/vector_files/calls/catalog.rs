use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_openai::vector_stores::Headers;
use betterlite_router::deployment_credentials::resolve::selected_credentials;
use betterlite_router::deployment_credentials::selection::credential_deployment;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use indexmap::IndexMap;
use opentelemetry::{Context, context::FutureExt as _};
use secrecy::SecretString;

use super::{public_argument, selected_credential};
use crate::api::file_content_route::catalog::{ConfigCatalog, failed};
use crate::credentials::registry::CredentialRegistry;
use crate::state::ServerState;
use crate::state::request_setup::snapshot;

pub(super) const SELECTION: &str = "_vector_file_selection";

pub struct FileCatalog {
    content: ConfigCatalog,
    credentials: Arc<CredentialRegistry>,
}

pub(crate) struct ModelHint {
    pub(crate) target: String,
    pub(crate) concrete_model: Option<String>,
    pub(super) base: Option<String>,
    pub(super) key: Option<SecretString>,
    pub(super) headers: Option<Headers>,
}

pub(super) struct Resolution {
    pub(super) state: Arc<ServerState>,
    pub(super) store_id: String,
    pending: Mutex<Option<(String, ModelHint)>>,
}

impl Resolution {
    pub(super) fn take_applied(&self, token: &str) -> Option<ModelHint> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let (candidate, hint) = pending.take()?;
        (candidate == token).then_some(hint)
    }
}

pub async fn with_resolution<Work>(state: &Arc<ServerState>, id: &str, work: Work) -> Work::Output
where
    Work: Future,
{
    let scope = Resolution {
        state: Arc::clone(state),
        store_id: id.to_owned(),
        pending: Mutex::default(),
    };
    work.with_context(Context::current_with_value(scope)).await
}

impl FileCatalog {
    #[must_use]
    pub fn from_state(state: &ServerState) -> Option<Self> {
        let router = state.shared.router.get()?;
        Some(Self {
            content: ConfigCatalog { router },
            credentials: Arc::clone(&state.shared.credentials),
        })
    }
}

impl CredentialSource for FileCatalog {
    type Error = ProxyException;

    fn credentials_with_provider(
        &self,
        model_id: &str,
        team_id: Option<&str>,
    ) -> Result<Option<RequestMap>, ProxyException> {
        let catalog = self.content.router.catalog_snapshot();
        let Some(selected) =
            credential_deployment(&catalog, model_id, team_id).map_err(|error| failed(&error))?
        else {
            return Ok(None);
        };
        let row = &selected.deployment;
        let item = text(&row.litellm_params, "litellm_credential_name")
            .and_then(|name| selected_credential(&self.credentials, name));
        let credentials = selected_credentials(&selected, &snapshot(item.as_slice()))
            .map_err(|error| failed(&error))?;
        let key = credentials.secret("api_key");
        let mut fields = credentials.fields;
        let headers = serde_json::to_value(fields.get("extra_headers"))
            .and_then(serde_json::from_value)
            // serde names the offending value, and a header value can be a secret
            .map_err(|error| failed(&format!("invalid extra_headers: {:?}", error.classify())))?;
        fields.retain(|name, value| public_argument(name, value));
        // Team fallback can inspect two candidates and apply neither. Only an applied projection carries its token.
        if text(&fields, "custom_llm_provider") == Some("openai") {
            let context = Context::current();
            let scope = context
                .get::<Resolution>()
                .ok_or_else(|| failed(&"missing vector file resolution scope"))?;
            let id = row.id().ok_or_else(|| failed(&"missing deployment id"))?;
            let hint = ModelHint {
                target: id.to_owned(),
                concrete_model: Some(selected.model),
                base: text(&fields, "api_base").map(str::to_owned),
                key,
                headers,
            };
            let token = (scope.state.executor.next_id)().to_string();
            fields.insert(SELECTION.to_owned(), Json::Text(token.clone()));
            *scope.pending.lock().unwrap_or_else(PoisonError::into_inner) = Some((token, hint));
        }
        Ok(Some(fields))
    }
}

impl CredentialCatalog for FileCatalog {
    fn model_names(&self, team_id: Option<&str>) -> Result<Vec<String>, ProxyException> {
        self.content.model_names(team_id)
    }

    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, ProxyException> {
        self.content.model_access_groups()
    }

    fn deployments(&self) -> Result<Vec<DeploymentRow>, ProxyException> {
        self.content.deployments()
    }

    fn resolved_model_info(&self, model_id: &str) -> Result<Option<RequestMap>, ProxyException> {
        self.content.resolved_model_info(model_id)
    }
}
