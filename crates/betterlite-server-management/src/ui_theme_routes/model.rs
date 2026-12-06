use std::collections::BTreeMap;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::ui_theme::{
    FAVICON_URL, FIELD_ENV_VARS, LOGO_URL, LOGO_URL_DARK, UI_THEME_SETTING, UIThemeConfig,
};
use serde::Serialize;
use thiserror::Error;

use super::error::ThemeError;

pub const LITELLM_SETTINGS: &str = "litellm_settings";

pub const THEME_DESCRIPTION: &str = "Configuration for UI theme customization";
const LOGO_URL_DESCRIPTION: &str =
    "URL or path to custom logo image. Can be a local file path or HTTP/HTTPS URL";
const LOGO_URL_DARK_DESCRIPTION: &str = "URL or path to a custom logo image for dark mode. Can be a local file path or HTTP/HTTPS URL. Leave unset to reuse logo_url in dark mode";
const FAVICON_URL_DESCRIPTION: &str =
    "URL to custom favicon image. Must be an HTTP/HTTPS URL to a .ico, .png, or .svg file";

const THEME_FIELDS: [(&str, &str); 3] = [
    (LOGO_URL, LOGO_URL_DESCRIPTION),
    (LOGO_URL_DARK, LOGO_URL_DARK_DESCRIPTION),
    (FAVICON_URL, FAVICON_URL_DESCRIPTION),
];

#[derive(Debug, Error)]
pub enum ThemeDecodeError {
    #[error("the request body is not valid JSON")]
    Json(#[source] serde_json::Error),
    #[error("the request body must be a JSON object")]
    NotAnObject,
    #[error("the request field {field} is not a string or null")]
    Field {
        field: String,
        #[source]
        source: serde_path_to_error::Error<serde_json::Error>,
    },
}

// Pydantic ignores a request field the model does not declare and rejects a value that is not a string or null.
pub fn decode_ui_theme_request(bytes: &[u8]) -> Result<UIThemeConfig, ThemeDecodeError> {
    let parsed: JsonValue = serde_json::from_slice(bytes).map_err(ThemeDecodeError::Json)?;
    let JsonValue::Object(_) = parsed else {
        return Err(ThemeDecodeError::NotAnObject);
    };
    serde_path_to_error::deserialize::<_, UIThemeConfig>(parsed).map_err(|source| {
        ThemeDecodeError::Field {
            field: source.path().to_string(),
            source,
        }
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ThemePropertySchema {
    pub description: &'static str,
    #[serde(rename = "type")]
    pub kind: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ThemeFieldSchema {
    pub description: &'static str,
    pub properties: BTreeMap<&'static str, ThemePropertySchema>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UiThemeResponse {
    pub values: BTreeMap<String, JsonValue>,
    pub field_schema: ThemeFieldSchema,
}

pub const UPDATE_MESSAGE: &str = "UI theme settings updated successfully.";
pub const UPDATE_STATUS: &str = "success";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ThemeUpdateResponse {
    pub message: &'static str,
    pub status: &'static str,
    pub theme_config: BTreeMap<String, JsonValue>,
}

// UIThemeSettingsResponse: the same field_schema _get_settings_with_schema builds from the pydantic model
#[must_use]
pub fn theme_field_schema() -> ThemeFieldSchema {
    let properties = THEME_FIELDS
        .iter()
        .map(|(field, description)| {
            (
                *field,
                ThemePropertySchema {
                    description,
                    kind: "string",
                },
            )
        })
        .collect();
    ThemeFieldSchema {
        description: THEME_DESCRIPTION,
        properties,
    }
}

// _get_settings_with_schema's read of the stored block: absent or null reads as the model's defaults
pub fn stored_theme(values: &BTreeMap<String, JsonValue>) -> Result<UIThemeConfig, ThemeError> {
    let Some(litellm) = values.get(LITELLM_SETTINGS) else {
        return Ok(UIThemeConfig::default());
    };
    let JsonValue::Object(section) = litellm else {
        if litellm.is_null() {
            return Ok(UIThemeConfig::default());
        }
        return Err(ThemeError::Internal(
            "litellm_settings is not an object".to_owned(),
        ));
    };
    let Some(stored) = section.get(UI_THEME_SETTING) else {
        return Ok(UIThemeConfig::default());
    };
    stored_config(stored)
}

fn stored_config(value: &JsonValue) -> Result<UIThemeConfig, ThemeError> {
    match value {
        JsonValue::Null => Ok(UIThemeConfig::default()),
        JsonValue::Object(_) => serde_path_to_error::deserialize::<_, UIThemeConfig>(value.clone())
            .map_err(|error| {
                ThemeError::Internal(format!(
                    "the stored UI theme config is invalid at {}",
                    error.path()
                ))
            }),
        JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) | JsonValue::Array(_) => {
            Err(ThemeError::Internal(
                "the stored UI theme config is not an object".to_owned(),
            ))
        }
    }
}

// _resolve_ui_theme_field for every field: the stored value wins, and only the env fallback is filtered
pub fn ui_theme_values<L>(
    stored: &UIThemeConfig,
    environment: &L,
) -> Result<BTreeMap<String, JsonValue>, ThemeError>
where
    L: EnvironmentLookup + ?Sized,
{
    let mut values = BTreeMap::new();
    for (field, _) in FIELD_ENV_VARS {
        let resolved = resolve_ui_theme_field(stored, field, environment)?;
        values.insert(
            field.to_owned(),
            resolved.map_or(JsonValue::Null, JsonValue::String),
        );
    }
    Ok(values)
}

fn resolve_ui_theme_field<L>(
    stored: &UIThemeConfig,
    field: &str,
    environment: &L,
) -> Result<Option<String>, ThemeError>
where
    L: EnvironmentLookup + ?Sized,
{
    if let Some(text) = stored.field(field).filter(|text| !text.trim().is_empty()) {
        return Ok(Some(text.to_owned()));
    }
    let Some(environment_name) = environment_name(field) else {
        return Ok(None);
    };
    let Some(value) = environment.lookup(environment_name) else {
        return Ok(None);
    };
    let public =
        is_public_http_url(&value).map_err(|error| ThemeError::Internal(error.to_string()))?;
    Ok(public.then_some(value))
}

fn environment_name(field: &str) -> Option<&'static str> {
    FIELD_ENV_VARS
        .iter()
        .find_map(|(name, environment)| (*name == field).then_some(*environment))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("Invalid IPv6 URL")]
pub struct UrlSyntaxError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReferenceUrl<'value> {
    scheme: &'value str,
    netloc: &'value str,
}

impl ReferenceUrl<'_> {
    fn is_http(&self) -> bool {
        self.scheme.eq_ignore_ascii_case("http") || self.scheme.eq_ignore_ascii_case("https")
    }
}

// urlparse's scheme and netloc, including its invalid-bracket ValueError, for the checks here
fn parse_reference_url(value: &str) -> Result<ReferenceUrl<'_>, UrlSyntaxError> {
    let (scheme, rest) = split_scheme(value);
    let netloc = rest.strip_prefix("//").map_or("", |authority| {
        let end = authority
            .find(|character| matches!(character, '/' | '?' | '#'))
            .unwrap_or(authority.len());
        authority.get(..end).unwrap_or_default()
    });
    if netloc.contains('[') != netloc.contains(']') {
        return Err(UrlSyntaxError);
    }
    Ok(ReferenceUrl { scheme, netloc })
}

fn split_scheme(value: &str) -> (&str, &str) {
    let Some(colon) = value.find(':') else {
        return ("", value);
    };
    let (candidate, rest) = value.split_at(colon);
    let valid = candidate.starts_with(|character: char| character.is_ascii_alphabetic())
        && candidate.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
        });
    if !valid {
        return ("", value);
    }
    (candidate, rest.get(1..).unwrap_or_default())
}

// _is_public_http_url: a nonblank string, an http(s) scheme and a nonempty netloc
pub fn is_public_http_url(value: &str) -> Result<bool, UrlSyntaxError> {
    let parsed = parse_reference_url(value.trim())?;
    Ok(parsed.is_http() && !parsed.netloc.is_empty())
}

// _validate_public_image_url: null and blank are accepted, and everything else must pass the urlparse check
pub fn validate_public_image_url(field_name: &str, value: Option<&str>) -> Result<(), ThemeError> {
    let Some(text) = value.filter(|text| !text.trim().is_empty()) else {
        return Ok(());
    };
    let parsed = parse_reference_url(text.trim())
        .map_err(|error| ThemeError::Internal(error.to_string()))?;
    if parsed.is_http() && !parsed.netloc.is_empty() {
        return Ok(());
    }
    Err(ThemeError::InvalidUrl(format!(
        "Invalid {field_name}: must be an http(s) URL with a host. Local filesystem paths and non-http schemes are not allowed."
    )))
}

pub fn validate_ui_theme_urls(theme: &UIThemeConfig) -> Result<(), ThemeError> {
    for (field, _) in FIELD_ENV_VARS {
        validate_public_image_url(field, theme.field(field))?;
    }
    Ok(())
}

// PATCH's before_theme read, before anything validates or replaces the stored block
pub fn capture_stored_theme(
    values: &BTreeMap<String, JsonValue>,
) -> Result<Option<JsonValue>, ThemeError> {
    let Some(litellm) = values.get(LITELLM_SETTINGS) else {
        return Ok(None);
    };
    let JsonValue::Object(section) = litellm else {
        return Err(ThemeError::Internal(
            "litellm_settings is not an object".to_owned(),
        ));
    };
    Ok(section.get(UI_THEME_SETTING).cloned())
}

pub fn replace_theme_block(
    values: BTreeMap<String, JsonValue>,
    theme_data: BTreeMap<String, JsonValue>,
) -> Result<BTreeMap<String, JsonValue>, ThemeError> {
    let mut config = values;
    let mut section = match config.get(LITELLM_SETTINGS) {
        None => BTreeMap::new(),
        Some(JsonValue::Object(entries)) => entries
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_),
        ) => {
            return Err(ThemeError::Internal(
                "litellm_settings is not an object".to_owned(),
            ));
        }
    };
    section.insert(
        UI_THEME_SETTING.to_owned(),
        JsonValue::Object(theme_data.into_iter().collect()),
    );
    config.insert(
        LITELLM_SETTINGS.to_owned(),
        JsonValue::Object(section.into_iter().collect()),
    );
    Ok(config)
}

// save_config diffs the baseline, which must hold objects, so a null litellm_settings section is the empty one
pub fn normalize_baseline(baseline: &mut Option<BTreeMap<String, JsonValue>>) {
    let Some(baseline) = baseline else {
        return;
    };
    if baseline.get(LITELLM_SETTINGS) == Some(&JsonValue::Null) {
        baseline.insert(
            LITELLM_SETTINGS.to_owned(),
            JsonValue::Object(BTreeMap::new().into_iter().collect()),
        );
    }
}

// _clean: null, empty and whitespace-only values clear their environment name, anything else is kept as sent
#[must_use]
pub fn theme_environment_changes(theme: &UIThemeConfig) -> BTreeMap<String, Option<String>> {
    FIELD_ENV_VARS
        .iter()
        .map(|(field, environment)| {
            let value = theme
                .field(field)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned);
            ((*environment).to_owned(), value)
        })
        .collect()
}
