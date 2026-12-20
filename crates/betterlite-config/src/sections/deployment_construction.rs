use std::collections::BTreeMap;
use std::fmt::Display;
use std::str::FromStr;

use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::{SecretLookup, SecretValue};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::Number;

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

// The PTU and team model_info fields as written: the router validates them, and a reference resolves once the manager exists.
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
pub struct YamlBool(bool);

#[derive(Debug, thiserror::Error)]
#[error("{0:?} is not a YAML boolean")]
pub struct NotYamlBool(String);

impl FromStr for YamlBool {
    type Err = NotYamlBool;

    fn from_str(text: &str) -> Result<Self, NotYamlBool> {
        match text {
            "true" | "True" | "TRUE" | "yes" | "Yes" | "YES" | "on" | "On" | "ON" => Ok(Self(true)),
            "false" | "False" | "FALSE" | "no" | "No" | "NO" | "off" | "Off" | "OFF" => {
                Ok(Self(false))
            }
            _ => Err(NotYamlBool(text.to_owned())),
        }
    }
}

// One model_info value: an os.environ reference, or a literal of the field's type read from the scalar's YAML text, so a long fractional rate reaches Decimal without passing through f64.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "String")]
pub enum Declared<T: FromStr<Err: Display>> {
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

// The router reads the PTU flag and resolves model_info references when it is built, so convert reads no lookup.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub environment: Option<String>,
    pub flag_environment: BTreeMap<String, String>,
    pub deployments: Vec<DeferredInfo>,
    pub reference_environment: BTreeMap<String, SecretString>,
}

// What Router(...) reads while it registers deployments: the LITELLM_ENVIRONMENT name and the PTU attribution flag.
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

impl<T: FromStr<Err: Display> + Clone> Declared<T> {
    // A resolved value its type can't read stays text, so ptu_terms declines it as LiteLLM's int() and float() do.
    fn resolve(
        &self,
        secrets: &SecretLookup,
        environment: &BTreeMap<String, String>,
        json: fn(T) -> Json,
    ) -> Json {
        let name = match self {
            Self::Literal(value) => return json(value.clone()),
            Self::Reference(written) => written,
        };
        let text = match secrets.get_secret(environment, name, None) {
            Ok(Some(SecretValue::Text(secret))) => secret.expose_secret().to_owned(),
            Ok(Some(SecretValue::Bool(flag))) => flag.to_string(),
            Ok(None) | Err(_) => return Json::Null,
        };
        text.parse().map_or(Json::Text(text), json)
    }
}

impl DeferredInfo {
    fn references(&self) -> [Option<&str>; 7] {
        [
            reference(self.ptu_count.as_ref()),
            reference(self.cost_per_ptu_per_hour.as_ref()),
            reference(self.ptu_effective_from.as_ref()),
            reference(self.ptu_effective_to.as_ref()),
            reference(self.db_model.as_ref()),
            reference(self.team_id.as_ref()),
            reference(self.team_public_model_name.as_ref()),
        ]
    }

    #[must_use]
    pub fn resolve(
        &self,
        secrets: &SecretLookup,
        captured: &BTreeMap<String, SecretString>,
    ) -> Vec<(&'static str, Json)> {
        let environment: BTreeMap<String, String> = captured
            .iter()
            .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
            .collect();
        let text = |declared: Option<&Declared<String>>| {
            declared.map(|field| field.resolve(secrets, &environment, Json::Text))
        };
        let count = self.ptu_count.as_ref().map(|field| {
            field.resolve(secrets, &environment, |value| {
                Json::Number(Number::from(value))
            })
        });
        // A Decimal's plain text is always a JSON number, and arbitrary_precision keeps every digit of it.
        let rate = self.cost_per_ptu_per_hour.as_ref().map(|field| {
            field.resolve(secrets, &environment, |value| {
                value.to_string().parse().map_or(Json::Null, Json::Number)
            })
        });
        let database = self
            .db_model
            .as_ref()
            .map(|field| field.resolve(secrets, &environment, |flag| Json::Bool(flag.0)));
        [
            ("ptu_count", count),
            ("cost_per_ptu_per_hour", rate),
            ("ptu_effective_from", text(self.ptu_effective_from.as_ref())),
            ("ptu_effective_to", text(self.ptu_effective_to.as_ref())),
            ("db_model", database),
            ("team_id", text(self.team_id.as_ref())),
            (
                "team_public_model_name",
                text(self.team_public_model_name.as_ref()),
            ),
        ]
        .into_iter()
        .filter_map(|(name, value)| value.map(|resolved| (name, resolved)))
        .collect()
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // Only the names the router reads go into these maps, since the loader's lookup answers one name at a time.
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
        let mut names = Vec::from(OIDC_CONTEXT);
        for name in deployments
            .iter()
            .flat_map(DeferredInfo::references)
            .flatten()
        {
            // oidc/env/NAME and oidc/env_path/NAME read NAME itself
            let audience = name
                .strip_prefix("oidc/env/")
                .or_else(|| name.strip_prefix("oidc/env_path/"));
            names.extend([Some(name), audience].into_iter().flatten());
        }
        let references = names
            .into_iter()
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
