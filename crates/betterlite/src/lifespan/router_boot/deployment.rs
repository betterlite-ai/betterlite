use std::collections::BTreeMap;
use std::fmt;
use std::pin::Pin;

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
const PTU_COUNT: &str = "ptu_count";
const PTU_RATE: &str = "cost_per_ptu_per_hour";

#[derive(Clone, Copy)]
pub(super) enum Context {
    Plain,
    Params,
    Secret,
    Root,
}

pub(super) struct Deployment {
    pub(super) entry: ResolvedValue,
    pub(super) identity_entry: ResolvedValue,
    pub(super) pinned_id: Option<String>,
    pub(super) implicit_id: Option<String>,
}

// The deployment keeps secrets in SecretString fields; its debug view renders them redacted.
impl fmt::Debug for Deployment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Deployment")
            .field("entry", &self.entry.render(Secrets::Redacted))
            .field("pinned_id", &self.pinned_id)
            .field("implicit_id", &self.implicit_id)
            .finish_non_exhaustive()
    }
}

impl Deployment {
    // LiteLLM's complexity pin writes the config row, so only the pinned id joins model_info; a generated one goes back beside the entry
    pub(super) fn into_entry(self) -> (ModelEntry, Option<String>) {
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
        let generated = match self.pinned_id {
            Some(pinned) => {
                info.insert("id".to_owned(), Json::Text(pinned));
                None
            }
            None => self.implicit_id,
        };
        let entry = ModelEntry {
            model_name,
            litellm_params: params,
            model_info: info,
            extra: fields,
        };
        (entry, generated)
    }
}

pub(super) struct Resolver<'secrets> {
    pub(super) secrets: &'secrets SecretLookup,
    pub(super) references: &'secrets BTreeMap<String, String>,
    pub(super) masker: SensitiveDataMasker,
}

impl Resolver<'_> {
    fn implicit_id(source: &ConfigObject, resolved: &ResolvedValue) -> Option<String> {
        if matches!(source.get(MODEL_INFO), Some(ConfigValue::Object(info))
            if matches!(info.get("id"), Some(value) if !matches!(value, ConfigValue::Null)))
        {
            return None;
        }
        let fields = resolved.render_object(Secrets::Visible);
        let Some(Json::Text(model_name)) = fields.get(MODEL_NAME) else {
            return None;
        };
        let Some(Json::Object(params)) = fields.get(LITELLM_PARAMS) else {
            return None;
        };
        Some(generate_model_id(model_name, params))
    }

    pub(super) async fn resolve_deployment(
        &self,
        source: &ConfigObject,
    ) -> Result<Deployment, RouterBootError> {
        let identity_entry = self.resolve_object(source, Context::Root).await?;
        let implicit_id = Self::implicit_id(source, &identity_entry);
        let mut entry = identity_entry.clone();
        Self::convert_numeric_params(source, &mut entry)?;
        Ok(Deployment {
            entry,
            identity_entry,
            pinned_id: None,
            implicit_id,
        })
    }

    pub(super) fn convert_numeric_params(
        source: &ConfigObject,
        resolved: &mut ResolvedValue,
    ) -> Result<(), RouterBootError> {
        let ResolvedValue::Object(fields) = resolved else {
            return Ok(());
        };
        for (section, values) in fields {
            if let Some(ConfigValue::Object(given)) = source.get(section) {
                convert_section(section, given, values)?;
            }
        }
        Ok(())
    }

    // resolve and resolve_object recurse through each other, so this level is boxed
    fn resolve<'call>(
        &'call self,
        value: &'call ConfigValue,
        context: Context,
    ) -> ValueFuture<'call> {
        Box::pin(async move {
            match value {
                ConfigValue::Null => Ok(ResolvedValue::Null),
                ConfigValue::Bool(flag) => Ok(ResolvedValue::Bool(*flag)),
                ConfigValue::Number(number) => Ok(ResolvedValue::Number(number.clone())),
                ConfigValue::Text(text) => {
                    let sensitive = matches!(context, Context::Secret);
                    raw::resolve_text(text, sensitive, self.secrets, self.references).await
                }
                // LiteLLM leaves non-mapping list members untouched, including os.environ/ strings.
                ConfigValue::List(items) => {
                    let mut output = Vec::with_capacity(items.len());
                    let sensitive = matches!(context, Context::Secret);
                    for item in items {
                        let member = match item {
                            ConfigValue::Object(entries) => {
                                self.resolve_object(entries, context).await?
                            }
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
                ConfigValue::Object(entries) => self.resolve_object(entries, context).await,
            }
        })
    }

    pub(super) async fn resolve_object(
        &self,
        entries: &ConfigObject,
        context: Context,
    ) -> Result<ResolvedValue, RouterBootError> {
        let mut output = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            let child = self
                .resolve(value, self.child_context(context, key))
                .await?;
            output.push((key.clone(), child));
        }
        Ok(ResolvedValue::Object(output))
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

type ValueFuture<'call> =
    Pin<Box<dyn Future<Output = Result<ResolvedValue, RouterBootError>> + Send + 'call>>;

#[derive(Clone, Copy)]
enum NumberKind {
    Signed,
    Count,
    Float,
}

fn convert_section(
    section: &str,
    given: &ConfigObject,
    values: &mut ResolvedValue,
) -> Result<(), RouterBootError> {
    let ResolvedValue::Object(entries) = values else {
        return Ok(());
    };
    for (key, value) in entries {
        let Some(source) = given.get(key) else {
            continue;
        };
        if let Some(kind) = number_kind(section, key, source) {
            numeric_value(kind, key, source, value)?;
        }
    }
    Ok(())
}

// get_config resolves model_info references to text, and ModelInfo(**model_info) reads its PTU count and rate back as numbers.
fn number_kind(section: &str, key: &str, source: &ConfigValue) -> Option<NumberKind> {
    if section == MODEL_INFO {
        let reference =
            matches!(source, ConfigValue::Text(text) if text.starts_with(raw::ENVIRONMENT_PREFIX));
        return match key {
            PTU_COUNT if reference => Some(NumberKind::Signed),
            PTU_RATE if reference => Some(NumberKind::Float),
            _ => None,
        };
    }
    if section != LITELLM_PARAMS {
        return None;
    }
    if IO_LIMIT_PARAMS.contains(&key) {
        Some(NumberKind::Signed)
    } else if INTEGER_PARAMS.contains(&key) {
        Some(NumberKind::Count)
    } else if FLOAT_PARAMS.contains(&key) {
        Some(NumberKind::Float)
    } else {
        None
    }
}

fn numeric_value(
    kind: NumberKind,
    key: &str,
    source: &ConfigValue,
    resolved: &mut ResolvedValue,
) -> Result<(), RouterBootError> {
    let ResolvedValue::Text(text) = resolved else {
        return Ok(());
    };
    let name = raw::source_name(key, source);
    let converted = match kind {
        NumberKind::Signed => number::<i64>(name, text)?.map(Number::from),
        NumberKind::Count => number::<u32>(name, text)?.map(Number::from),
        NumberKind::Float => number::<f64>(name, text)?
            .map(|value| Number::from_f64(value).ok_or_else(|| number_error(name)))
            .transpose()?,
    };
    *resolved = converted.map_or(ResolvedValue::Null, ResolvedValue::Number);
    Ok(())
}
