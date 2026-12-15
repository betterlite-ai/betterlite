use std::collections::BTreeMap;
use std::fmt;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_secret_managers::secret_lookup::SecretLookup;

use super::RouterBootError;
use super::raw;
use super::value::{ResolvedValue, Secrets};

const MODEL_NAME: &str = "model_name";
const LITELLM_PARAMS: &str = "litellm_params";
const MODEL_INFO: &str = "model_info";

#[derive(Clone, Copy)]
enum Context {
    Plain,
    Params,
    Secret,
    Root,
}

pub(super) struct Deployment {
    pub(super) entry: ResolvedValue,
    pub(super) pinned_id: Option<String>,
}

// The deployment keeps secrets in SecretString fields; its debug view renders them redacted.
impl fmt::Debug for Deployment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Deployment")
            .field("entry", &self.entry.render(Secrets::Redacted))
            .field("pinned_id", &self.pinned_id)
            .finish()
    }
}

impl Deployment {
    pub(super) fn into_entry(self) -> ModelEntry {
        let mut fields = self.entry.render_object(Secrets::Visible);
        let model_name = match fields.shift_remove(MODEL_NAME) {
            Some(Json::Text(name)) => name,
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => String::new(),
        };
        let params = match fields.shift_remove(LITELLM_PARAMS) {
            Some(Json::Object(params)) => params,
            Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
            | None => JsonObject::new(),
        };
        let mut info = match fields.shift_remove(MODEL_INFO) {
            Some(Json::Object(info)) => info,
            Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
            | None => JsonObject::new(),
        };
        if let Some(id) = self.pinned_id {
            info.insert("id".to_owned(), Json::Text(id));
        }
        ModelEntry {
            model_name,
            litellm_params: params,
            model_info: info,
            extra: fields,
        }
    }
}

pub(super) struct Resolver<'secrets> {
    secrets: &'secrets SecretLookup,
    environment: &'secrets BTreeMap<String, String>,
    masker: SensitiveDataMasker,
}

impl<'secrets> Resolver<'secrets> {
    pub(super) fn new(
        secrets: &'secrets SecretLookup,
        environment: &'secrets BTreeMap<String, String>,
    ) -> Self {
        Self {
            secrets,
            environment,
            masker: SensitiveDataMasker::default(),
        }
    }

    pub(super) fn resolve_entry(
        &self,
        object: &ConfigObject,
    ) -> Result<ResolvedValue, RouterBootError> {
        self.resolve_object(object, Context::Root)
    }

    fn resolve(
        &self,
        value: &ConfigValue,
        context: Context,
    ) -> Result<ResolvedValue, RouterBootError> {
        match value {
            ConfigValue::Null => Ok(ResolvedValue::Null),
            ConfigValue::Bool(flag) => Ok(ResolvedValue::Bool(*flag)),
            ConfigValue::Number(number) => Ok(ResolvedValue::Number(number.clone())),
            ConfigValue::Text(text) => {
                let sensitive = matches!(context, Context::Secret);
                raw::resolve_text(text, sensitive, self.secrets, self.environment)
            }
            ConfigValue::List(items) => {
                let mut resolved = Vec::with_capacity(items.len());
                for item in items {
                    resolved.push(self.resolve(item, context)?);
                }
                Ok(ResolvedValue::List(resolved))
            }
            ConfigValue::Object(entries) => self.resolve_object(entries, context),
        }
    }

    fn resolve_object(
        &self,
        entries: &ConfigObject,
        context: Context,
    ) -> Result<ResolvedValue, RouterBootError> {
        let mut resolved = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            let child = self.child_context(context, key);
            resolved.push((key.clone(), self.resolve(value, child)?));
        }
        Ok(ResolvedValue::Object(resolved))
    }

    fn child_context(&self, context: Context, key: &str) -> Context {
        match context {
            Context::Plain => Context::Plain,
            Context::Secret => Context::Secret,
            Context::Root => {
                if key == LITELLM_PARAMS {
                    Context::Params
                } else {
                    Context::Plain
                }
            }
            Context::Params => {
                if self.masker.is_sensitive_key(key, &[]) {
                    Context::Secret
                } else {
                    Context::Params
                }
            }
        }
    }
}
