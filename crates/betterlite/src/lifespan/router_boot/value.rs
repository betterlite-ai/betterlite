use betterlite_env::EnvError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::structured::REDACTED;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

use super::RouterBootError;

pub(super) fn number_error(name: &str) -> RouterBootError {
    RouterBootError::Environment(EnvError::Number {
        name: name.to_owned(),
    })
}

#[derive(Clone, Copy)]
pub(super) enum Secrets {
    Visible,
    Redacted,
}

#[derive(Clone, Debug)]
pub(super) enum ResolvedValue {
    Null,
    Bool(bool),
    Number(Number),
    Text(String),
    Secret(SecretString),
    List(Vec<Self>),
    Object(Vec<(String, Self)>),
}

impl ResolvedValue {
    pub(super) fn render(&self, secrets: Secrets) -> Json {
        match self {
            Self::Null => Json::Null,
            Self::Bool(flag) => Json::Bool(*flag),
            Self::Number(number) => Json::Number(number.clone()),
            Self::Text(text) => Json::Text(text.clone()),
            Self::Secret(secret) => Json::Text(match secrets {
                Secrets::Visible => secret.expose_secret().to_owned(),
                Secrets::Redacted => REDACTED.to_owned(),
            }),
            Self::List(items) => {
                Json::List(items.iter().map(|item| item.render(secrets)).collect())
            }
            Self::Object(entries) => Json::Object(
                entries
                    .iter()
                    .map(|(key, value)| (key.clone(), value.render(secrets)))
                    .collect(),
            ),
        }
    }

    pub(super) fn render_object(&self, secrets: Secrets) -> JsonObject {
        match self.render(secrets) {
            Json::Object(entries) => entries,
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
                JsonObject::new()
            }
        }
    }
}
