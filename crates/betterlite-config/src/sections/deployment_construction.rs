use std::collections::BTreeMap;
use std::fmt::Display;
use std::io;
use std::str::FromStr;
use std::thread;

use betterlite_models::decisions::Json;
use betterlite_models::savings_evidence::billed_at::decode_billed_at;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::Number;
use tracing::Span;
use tracing::dispatcher::{get_default, with_default};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::ptu_pricing::{PTU_COST_ATTRIBUTION_ENV_VAR, load_ptu_cost_flag};
use crate::sections::Section;

pub const LITELLM_ENVIRONMENT_ENV_VAR: &str = "LITELLM_ENVIRONMENT";

const REFERENCE_PREFIX: &str = "os.environ/";

const OIDC_CONTEXT: [&str; 6] = [
    "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_URL",
    "AZURE_FEDERATED_TOKEN_FILE",
    "CIRCLE_OIDC_TOKEN",
    "CIRCLE_OIDC_TOKEN_V2",
    "LITELLM_OIDC_ALLOWED_CREDENTIAL_DIRS",
];

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    model_info: DeferredInfo,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DeferredInfo {
    ptu_count: Option<Declared<i64>>,
    cost_per_ptu_per_hour: Option<Declared<Decimal>>,
    ptu_effective_from: Option<Declared<String>>,
    ptu_effective_to: Option<Declared<String>>,
    db_model: Option<Declared<YamlBool>>,
    team_id: Option<Declared<String>>,
    team_public_model_name: Option<Declared<String>>,
}

// The spellings PyYAML's safe_load resolves as booleans.
#[derive(Debug, Clone, Copy)]
struct YamlBool(bool);

impl FromStr for YamlBool {
    type Err = ResolveError;

    fn from_str(text: &str) -> Result<Self, ResolveError> {
        match text {
            "true" | "True" | "TRUE" | "yes" | "Yes" | "YES" | "on" | "On" | "ON" => Ok(Self(true)),
            "false" | "False" | "FALSE" | "no" | "No" | "NO" | "off" | "Off" | "OFF" => {
                Ok(Self(false))
            }
            _ => Err(ResolveError::Invalid("db_model")),
        }
    }
}

// One model_info value: an os.environ reference, or a literal of the field's type read from the scalar's YAML text, so a long fractional rate reaches Decimal without passing through f64.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "String", bound(deserialize = ""))]
enum Declared<T: FromStr<Err: Display>> {
    Reference(String),
    Literal(T),
}

impl<T: FromStr<Err: Display>> TryFrom<String> for Declared<T> {
    type Error = T::Err;

    fn try_from(text: String) -> Result<Self, T::Err> {
        if text.starts_with(REFERENCE_PREFIX) {
            return Ok(Self::Reference(text));
        }
        text.parse().map(Self::Literal)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub environment: Option<String>,
    pub flag_environment: BTreeMap<String, String>,
    pub deployments: Vec<DeferredInfo>,
    pub reference_environment: BTreeMap<String, SecretString>,
}

#[derive(Debug, Clone, Default)]
pub struct RouterConstruction {
    pub environment: Option<String>,
    pub ptu_cost_attribution: bool,
}

impl RouterConstruction {
    // Router(...) reads both after get_config selected the manager and applied environment_variables.
    #[must_use]
    pub fn read(secrets: &SecretLookup, environment: &BTreeMap<String, String>) -> Self {
        Self {
            environment: environment.get(LITELLM_ENVIRONMENT_ENV_VAR).cloned(),
            ptu_cost_attribution: load_ptu_cost_flag(secrets, environment),
        }
    }
}

fn reference<T: FromStr<Err: Display>>(field: Option<&Declared<T>>) -> Option<&str> {
    match field {
        Some(Declared::Reference(text)) => text.strip_prefix(REFERENCE_PREFIX),
        Some(Declared::Literal(_)) | None => None,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("could not start a secret reader")]
    Start(#[from] io::Error),
    #[error("the secret reader stopped without a result")]
    Stopped,
    #[error("could not read a model_info secret")]
    Lookup(#[from] SecretLookupError),
    #[error("invalid model_info.{0}")]
    Invalid(&'static str),
    #[error("could not represent cost_per_ptu_per_hour")]
    Rate(#[from] serde_json::Error),
}

// Vault and CyberArk reject blocking HTTP inside Tokio, including its blocking pool.
pub fn off_runtime<Work, Output>(work: Work) -> Result<Output, ResolveError>
where
    Work: FnOnce() -> Output + Send,
    Output: Send,
{
    let dispatch = get_default(Clone::clone);
    let span = Span::current();
    thread::scope(|scope| {
        let reader = thread::Builder::new()
            .spawn_scoped(scope, || with_default(&dispatch, || span.in_scope(work)))?;
        reader.join().map_err(|_panic| ResolveError::Stopped)
    })
}

struct Resolver<'env> {
    secrets: &'env SecretLookup,
    environment: BTreeMap<String, String>,
    fields: Vec<(&'static str, Json)>,
}

impl Resolver<'_> {
    fn insert<T: FromStr<Err: Display> + Clone>(
        &mut self,
        key: &'static str,
        field: Option<&Declared<T>>,
        render: fn(T) -> Result<Json, ResolveError>,
    ) -> Result<(), ResolveError> {
        let Some(declared) = field else { return Ok(()) };
        let value = match declared {
            Declared::Literal(value) => render(value.clone())?,
            Declared::Reference(name) => {
                let text = match self.secrets.get_secret(&self.environment, name, None)? {
                    Some(SecretValue::Text(secret)) => secret,
                    Some(SecretValue::Bool(flag)) => SecretString::from(flag.to_string()),
                    None => SecretString::default(),
                };
                let raw = text.expose_secret().trim();
                if raw.is_empty() {
                    Json::Null
                } else {
                    // A parser's error can include the secret text.
                    render(raw.parse().map_err(|_error| ResolveError::Invalid(key))?)?
                }
            }
        };
        if matches!(key, "ptu_effective_from" | "ptu_effective_to")
            && let Json::Text(text) = &value
            && decode_billed_at(text).is_none()
        {
            return Err(ResolveError::Invalid(key));
        }
        self.fields.push((key, value));
        Ok(())
    }
}

impl DeferredInfo {
    fn references(&self) -> Vec<&str> {
        let mut names = Vec::new();
        for name in [
            reference(self.ptu_count.as_ref()),
            reference(self.cost_per_ptu_per_hour.as_ref()),
            reference(self.ptu_effective_from.as_ref()),
            reference(self.ptu_effective_to.as_ref()),
            reference(self.db_model.as_ref()),
            reference(self.team_id.as_ref()),
            reference(self.team_public_model_name.as_ref()),
        ]
        .into_iter()
        .flatten()
        {
            if name.starts_with("oidc/") {
                names.extend(OIDC_CONTEXT);
            }
            // oidc/env/NAME and oidc/env_path/NAME read NAME itself
            let audience = name
                .strip_prefix("oidc/env/")
                .or_else(|| name.strip_prefix("oidc/env_path/"));
            names.extend([Some(name), audience].into_iter().flatten());
        }
        names
    }

    pub fn resolve(
        &self,
        secrets: &SecretLookup,
        captured: &BTreeMap<String, SecretString>,
    ) -> Result<Vec<(&'static str, Json)>, ResolveError> {
        let mut environment = BTreeMap::new();
        for name in self.references() {
            if let Some(value) = captured.get(name) {
                environment.insert(name.to_owned(), value.expose_secret().to_owned());
            }
        }
        let mut resolver = Resolver {
            secrets,
            environment,
            fields: Vec::new(),
        };
        let text = |value| Ok(Json::Text(value));
        resolver.insert("ptu_count", self.ptu_count.as_ref(), |count| {
            Ok(Json::Number(Number::from(count)))
        })?;
        resolver.insert(
            "cost_per_ptu_per_hour",
            self.cost_per_ptu_per_hour.as_ref(),
            |rate| Ok(Json::Number(rate.to_string().parse()?)),
        )?;
        resolver.insert("ptu_effective_from", self.ptu_effective_from.as_ref(), text)?;
        resolver.insert("ptu_effective_to", self.ptu_effective_to.as_ref(), text)?;
        resolver.insert("db_model", self.db_model.as_ref(), |flag| {
            Ok(Json::Bool(flag.0))
        })?;
        resolver.insert("team_id", self.team_id.as_ref(), text)?;
        resolver.insert(
            "team_public_model_name",
            self.team_public_model_name.as_ref(),
            text,
        )?;
        Ok(resolver.fields)
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // Only the names the flag reads go into its map, since the loader's lookup answers one name at a time.
        let mut environment = BTreeMap::new();
        for name in [LITELLM_ENVIRONMENT_ENV_VAR, PTU_COST_ATTRIBUTION_ENV_VAR] {
            if let Some(value) = lookup.lookup(name) {
                environment.insert(name.to_owned(), value);
            }
        }
        let deployments: Vec<DeferredInfo> = self
            .model_list
            .into_iter()
            .map(|deployment| deployment.model_info)
            .collect();
        let references = deployments
            .iter()
            .flat_map(DeferredInfo::references)
            .filter_map(|name| Some((name.to_owned(), SecretString::from(lookup.lookup(name)?))))
            .collect();
        Ok(Settings {
            environment: lookup.lookup(LITELLM_ENVIRONMENT_ENV_VAR),
            flag_environment: environment,
            deployments,
            reference_environment: references,
        })
    }
}
