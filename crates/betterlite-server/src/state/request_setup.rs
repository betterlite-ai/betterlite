use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use betterlite_auth::auth_model_lists::credential::{CredentialEntry, CredentialSnapshot};
use betterlite_config::credentials::{CredentialItem, CredentialValue};
use betterlite_config::sections::request_setup::Settings as RequestSetupSettings;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_model_overrides::RequestModelOverridesService;
use betterlite_core::api::request_setup::error::RequestSetupError;
use betterlite_core::api::request_setup::finish::RequestSetup;
use betterlite_core::api::request_setup::input::{RequestSetupInput, RequestSetupResult};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;

use crate::db_row_decrypt;
use crate::state::shared::Shared;

// the tail's resolved settings and repositories; the registries stay replaceable while requests run
pub struct Slot {
    settings: RequestSetupSettings,
    overrides: RequestModelOverridesService,
    policies: RwLock<PolicyRegistry>,
    attachments: RwLock<AttachmentRegistry>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        let credentials = snapshot(db_row_decrypt::credential_list(config));
        Self {
            settings: config.sections.request_setup,
            overrides: RequestModelOverridesService::new(
                config.sections.request_model_overrides.clone(),
                None,
                Arc::new(credentials),
            ),
            policies: RwLock::new(PolicyRegistry::default()),
            attachments: RwLock::new(AttachmentRegistry::default()),
        }
    }

    pub fn run(&self, input: RequestSetupInput) -> Result<RequestSetupResult, RequestSetupError> {
        let policies = self.policies.read().unwrap_or_else(PoisonError::into_inner);
        let attachments = self
            .attachments
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        RequestSetup {
            settings: &self.settings,
            overrides: &self.overrides,
            policies: &policies,
            attachments: &attachments,
            limits: ApiLimits::default(),
        }
        .run(input)
    }

    pub fn set_policies(&self, policies: PolicyRegistry) {
        *self
            .policies
            .write()
            .unwrap_or_else(PoisonError::into_inner) = policies;
    }

    pub fn set_attachments(&self, attachments: AttachmentRegistry) {
        *self
            .attachments
            .write()
            .unwrap_or_else(PoisonError::into_inner) = attachments;
    }
}

// the request tail reads credentials through the auth check's snapshot type, so the config rows become one
fn snapshot(credentials: Vec<CredentialItem>) -> CredentialSnapshot {
    CredentialSnapshot::new(
        credentials
            .iter()
            .map(|item| CredentialEntry {
                credential_name: item.credential_name.clone(),
                credential_values: json_object(&item.credential_values.0),
            })
            .collect(),
    )
}

fn json_object(values: &BTreeMap<String, CredentialValue>) -> JsonObject {
    values
        .iter()
        .map(|(name, value)| (name.clone(), json(value.expose_json())))
        .collect()
}

fn json(value: JsonData) -> Json {
    match value {
        JsonData::Null => Json::Null,
        JsonData::Bool(flag) => Json::Bool(flag),
        JsonData::Number(number) => Json::Number(number),
        JsonData::String(text) => Json::Text(text),
        JsonData::Array(items) => Json::List(items.into_iter().map(json).collect()),
        JsonData::Object(fields) => Json::Object(
            fields
                .into_iter()
                .map(|(name, item)| (name, json(item)))
                .collect(),
        ),
    }
}
