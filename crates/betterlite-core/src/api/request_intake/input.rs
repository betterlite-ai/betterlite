use std::collections::BTreeMap;
use std::fmt;

use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::Deserialize;

use crate::api::request_destination::RequestData;
use crate::api::request_headers::SpanContext;
use crate::api::request_headers::backend_call::BackendCallArguments;
use crate::api::request_headers::provider_headers::ProviderHeaders;
use crate::api::request_metadata_safety::metadata::MetadataField;
use crate::api::request_principal_metadata::PrincipalFacts;
use crate::api::request_setup_options::SetupDiagnostic;

use super::json_ext::{as_object, as_text};
use super::settings::IntakeEvent;

// the request facts this callable reads off the HTTP request instead of the decoded body
#[derive(Debug, Clone, Default)]
pub struct RequestFacts {
    pub method: String,
    pub url: String,
    pub route: String,
    pub query: Vec<(String, String)>,
    // a query_params conversion that raises in LiteLLM is an empty query, never a request error
    pub query_unavailable: bool,
    pub headers: IndexMap<String, String>,
    pub client_host: Option<String>,
    pub received_at: Option<f64>,
    pub parent_span: Option<SpanContext>,
}

// UserAPIKeyAuth serialized into the fields this slice projects; the proxy-only markers are set by the adapter
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct IntakePrincipal {
    #[serde(flatten, default)]
    pub facts: PrincipalFacts,
    pub aliases: Option<Json>,
    pub team_model_aliases: Option<Json>,
    pub model_max_budget: Option<Json>,
    pub team_model_max_budget: Option<Json>,
    pub end_user_model_max_budget: Option<Json>,
    pub user_model_max_budget: Option<Json>,
    pub object_permission_id: Option<String>,
    pub team_object_permission_id: Option<String>,
    pub allowed_model_region: Option<String>,
    pub parent_otel_span: Option<Json>,
    // the proxy sets this when the presented key came through the virtual-key path; never caller data
    pub via_virtual_key: bool,
}

impl IntakePrincipal {
    #[must_use]
    pub fn aliases(&self) -> IndexMap<String, String> {
        text_map(self.aliases.as_ref())
    }

    #[must_use]
    pub fn team_model_aliases(&self) -> IndexMap<String, String> {
        text_map(self.team_model_aliases.as_ref())
    }

    #[must_use]
    pub fn team_model_aliases_tree(&self) -> BTreeMap<String, String> {
        self.team_model_aliases().into_iter().collect()
    }
}

fn text_map(value: Option<&Json>) -> IndexMap<String, String> {
    let mut map = IndexMap::new();
    for (key, entry) in value.and_then(as_object).into_iter().flatten() {
        if let Some(text) = as_text(entry) {
            map.insert(key.clone(), text.to_owned());
        }
    }
    map
}

// data["secret_fields"]: the raw header values stay readable in the record and print redacted
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretFields {
    pub raw_headers: IndexMap<String, String>,
}

impl SecretFields {
    #[must_use]
    pub const fn new(raw_headers: IndexMap<String, String>) -> Self {
        Self { raw_headers }
    }

    #[must_use]
    pub fn to_json(&self) -> Json {
        Json::Object(IndexMap::from([(
            String::from("raw_headers"),
            Json::Object(
                self.raw_headers
                    .iter()
                    .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
                    .collect(),
            ),
        )]))
    }
}

impl fmt::Display for SecretFields {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RedactedDict(REDACTED)")
    }
}

impl fmt::Debug for SecretFields {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RedactedDict(REDACTED)")
    }
}

#[derive(Debug, Clone)]
pub struct RequestIntakeInput {
    pub data: RequestData,
    pub request: RequestFacts,
    pub principal: IntakePrincipal,
    pub version: Option<String>,
    // carried_budget_metadata's fields, resolved from the key's private budget snapshots by the adapter
    pub carried_budget: IndexMap<String, Json>,
}

#[derive(Debug, Clone)]
pub struct RequestIntakeResult {
    pub data: RequestData,
    pub metadata_variable_name: MetadataField,
    pub backend: BackendCallArguments,
    pub provider: ProviderHeaders,
    pub user: Option<String>,
    pub internal_user_id: Option<String>,
    pub diagnostics: Vec<SetupDiagnostic>,
    pub excluded_policies: Vec<String>,
    pub event: IntakeEvent,
    pub secret_fields: SecretFields,
}
