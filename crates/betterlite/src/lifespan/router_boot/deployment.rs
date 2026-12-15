use std::collections::BTreeMap;
use std::fmt;

use betterlite_env::number;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use serde_json::Number;

use super::RouterBootError;
use super::raw;
use super::value::{ResolvedValue, Secrets, number_error};

const MODEL_NAME: &str = "model_name";
const LITELLM_PARAMS: &str = "litellm_params";
const MODEL_INFO: &str = "model_info";
const INTEGER_PARAMS: [&str; 4] = ["max_retries", "rpm", "tpm", "weight"];
const IO_LIMIT_PARAMS: [&str; 2] = ["itpm", "otpm"];
const FLOAT_PARAMS: [&str; 2] = ["timeout", "stream_timeout"];

#[derive(Clone, Copy)]
pub(super) enum Context {
    Plain,
    NumericParams,
    Params,
    Secret,
    Root,
}

pub(super) struct Deployment {
    pub(super) entry: ResolvedValue,
    pub(super) pinned_id: Option<String>,
    pub(super) implicit_id: Option<String>,
}

// The deployment keeps secrets in SecretString fields; its debug view renders them redacted.
impl fmt::Debug for Deployment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Deployment")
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
        } else if let Some(id) = self.implicit_id {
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
    pub(super) secrets: &'secrets SecretLookup,
    pub(super) environment: &'secrets BTreeMap<String, String>,
    pub(super) masker: SensitiveDataMasker,
}

impl Resolver<'_> {
    pub(super) fn implicit_id(
        &self,
        source: &ConfigObject,
    ) -> Result<Option<String>, RouterBootError> {
        if matches!(source.get(MODEL_INFO), Some(ConfigValue::Object(info)) if matches!(info.get("id"), Some(ConfigValue::Text(_))))
        {
            return Ok(None);
        }
        let Some(ConfigValue::Text(model_name)) = source.get(MODEL_NAME) else {
            return Ok(None);
        };
        let Some(ConfigValue::Object(params)) = source.get(LITELLM_PARAMS) else {
            return Ok(None);
        };
        let resolved = self.resolve_object(params, Context::Params)?;
        let Json::Object(resolved_params) = resolved.render(Secrets::Visible) else {
            return Ok(None);
        };
        Ok(Some(generate_model_id(model_name, &resolved_params)))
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
            // LiteLLM leaves non-mapping list members untouched, including os.environ/ strings.
            ConfigValue::List(items) => {
                let mut output = Vec::with_capacity(items.len());
                let sensitive = matches!(context, Context::Secret);
                for item in items {
                    let member = match item {
                        ConfigValue::Object(entries) => self.resolve_object(entries, context)?,
                        ConfigValue::Null
                        | ConfigValue::Bool(_)
                        | ConfigValue::Number(_)
                        | ConfigValue::Text(_)
                        | ConfigValue::List(_) => raw::config_to_resolved(item, sensitive),
                    };
                    output.push(member);
                }
                Ok(ResolvedValue::List(output))
            }
            ConfigValue::Object(entries) => self.resolve_object(entries, context),
        }
    }

    pub(super) fn resolve_object(
        &self,
        entries: &ConfigObject,
        context: Context,
    ) -> Result<ResolvedValue, RouterBootError> {
        let mut output = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            let child = self.resolve(value, self.child_context(context, key))?;
            let mapped = if matches!(context, Context::NumericParams) {
                numeric_param(key, value, child)?
            } else {
                child
            };
            output.push((key.clone(), mapped));
        }
        Ok(ResolvedValue::Object(output))
    }

    fn child_context(&self, context: Context, key: &str) -> Context {
        match context {
            Context::Plain => Context::Plain,
            Context::Secret => Context::Secret,
            Context::Root => {
                if key == LITELLM_PARAMS {
                    Context::NumericParams
                } else {
                    Context::Plain
                }
            }
            Context::NumericParams | Context::Params => {
                if self.masker.is_sensitive_key(key, &[]) {
                    Context::Secret
                } else {
                    Context::Params
                }
            }
        }
    }
}

fn numeric_param(
    key: &str,
    source: &ConfigValue,
    resolved: ResolvedValue,
) -> Result<ResolvedValue, RouterBootError> {
    let numeric = INTEGER_PARAMS.contains(&key)
        || IO_LIMIT_PARAMS.contains(&key)
        || FLOAT_PARAMS.contains(&key);
    if !numeric {
        return Ok(resolved);
    }
    let text = match resolved {
        ResolvedValue::Text(text) => text,
        other @ (ResolvedValue::Null
        | ResolvedValue::Bool(_)
        | ResolvedValue::Number(_)
        | ResolvedValue::Secret(_)
        | ResolvedValue::List(_)
        | ResolvedValue::Object(_)) => return Ok(other),
    };
    let name = raw::source_name(key, source);
    if IO_LIMIT_PARAMS.contains(&key) {
        let Some(integer) = number::<i64>(name, &text)? else {
            return Ok(ResolvedValue::Null);
        };
        return Ok(ResolvedValue::Number(Number::from(integer)));
    }
    if INTEGER_PARAMS.contains(&key) {
        let Some(integer) = number::<u32>(name, &text)? else {
            return Ok(ResolvedValue::Null);
        };
        return Ok(ResolvedValue::Number(Number::from(integer)));
    }
    let Some(seconds) = number::<f64>(name, &text)? else {
        return Ok(ResolvedValue::Null);
    };
    Number::from_f64(seconds).map_or_else(
        || Err(number_error(name)),
        |converted| Ok(ResolvedValue::Number(converted)),
    )
}
