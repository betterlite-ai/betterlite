use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::panw_prisma_airs::{
    Configured, ContentMaskSettings, FallbackAction as Fallback, MaskingSettings,
};
use betterlite_guardrails::guardrail_registry::classes::inspect_vendor_error::InspectVendorError;
use betterlite_guardrails::panw_prisma_airs::construct::ConstructError as PanwConstructError;
use betterlite_guardrails::third_party_init_b::panw::{PanwFolderArgs, SetParam};
use secrecy::{ExposeSecret as _, SecretString};
use serde::de::DeserializeOwned;
const DEFAULT_API_BASE: &str = "https://service.api.aisecurity.paloaltonetworks.com";
const API_KEY_VAR: &str = "PANW_PRISMA_AIRS_API_KEY";
const API_BASE_VAR: &str = "PANW_PRISMA_AIRS_API_BASE";
const FINITE: &str = "expected a finite number";
pub(crate) fn resolve(
    args: &PanwFolderArgs,
    env: &dyn EnvironmentLookup,
) -> Result<Configured, InspectVendorError> {
    let key = param::<String>(args, "api_key", "a string")?
        .filter(|value| !value.is_empty())
        .or_else(|| env.lookup(API_KEY_VAR))
        .filter(|api_key| !api_key.is_empty());
    let missing = InspectVendorError::Panw(PanwConstructError::MissingApiKey);
    let api_key = SecretString::from(key.ok_or(missing)?);
    let api_base = param::<String>(args, "api_base", "a string")?
        .filter(|base_value| !base_value.is_empty())
        .or_else(|| env.lookup(API_BASE_VAR))
        .filter(|api_base| !api_base.is_empty())
        .unwrap_or_else(|| DEFAULT_API_BASE.to_owned());
    let mask = param::<bool>(args, "mask_on_block", "a boolean")?.unwrap_or(false);
    let app_name = app_name(args)?;
    let request =
        param::<bool>(args, "mask_request_content", "a boolean")?.unwrap_or(false) || mask;
    let response =
        param::<bool>(args, "mask_response_content", "a boolean")?.unwrap_or(false) || mask;
    let template = param::<String>(args, "violation_message_template", "a string")?;
    let field = "experimental_use_latest_role_message_only";
    Ok(Configured {
        guardrail_name: args.name.clone(),
        api_key,
        api_base,
        profile_name: param::<String>(args, "profile_name", "a string")?,
        app_name,
        masking: MaskingSettings {
            mask_on_block: mask,
            content: ContentMaskSettings {
                request_content: request,
                response_content: response,
            },
        },
        fallback_on_error: param::<Fallback>(args, "fallback_on_error", "'block' or 'allow'")?
            .unwrap_or(Fallback::Block),
        timeout: timeout_param(args)?,
        violation_message_template: template,
        default_on: args.default_on,
        latest_role_message_only: param::<bool>(args, field, "a boolean")?,
    })
}
fn app_name(args: &PanwFolderArgs) -> Result<String, InspectVendorError> {
    Ok(param::<String>(args, "app_name", "a string")?
        .filter(|label| !label.is_empty())
        .map_or_else(|| "LiteLLM".to_owned(), |label| format!("LiteLLM-{label}")))
}
fn param<T>(
    args: &PanwFolderArgs,
    field: &'static str,
    expected: &'static str,
) -> Result<Option<T>, InspectVendorError>
where
    T: DeserializeOwned,
{
    let Some(raw) = args.set_params.get(field) else {
        return Ok(None);
    };
    let encoded = match raw {
        SetParam::Secret(secret) => serde_json::to_string(secret.expose_secret()),
        SetParam::Value(value) => serde_json::to_string(value),
    };
    encoded
        .ok()
        .and_then(|text| serde_json::from_str::<Option<T>>(&text).ok())
        .ok_or_else(|| invalid_param(field, expected, raw))
}
fn timeout_param(args: &PanwFolderArgs) -> Result<f64, InspectVendorError> {
    let value = match args.set_params.get("timeout") {
        Some(SetParam::Value(GuardrailValue::Text(text))) => text
            .trim()
            .parse::<f64>()
            .map_err(|_error| InspectVendorError::InvalidParam("timeout", FINITE.to_owned()))?,
        Some(_) => param::<f64>(args, "timeout", "a number")?.unwrap_or(10.0_f64),
        None => 10.0_f64,
    };
    if value.is_finite() {
        Ok(value)
    } else {
        Err(InspectVendorError::InvalidParam(
            "timeout",
            FINITE.to_owned(),
        ))
    }
}
fn invalid_param(key: &'static str, want: &'static str, raw: &SetParam) -> InspectVendorError {
    let found = match raw {
        SetParam::Secret(_) => "a secret string",
        SetParam::Value(GuardrailValue::Null) => "null",
        SetParam::Value(GuardrailValue::Boolean(_)) => "a boolean",
        SetParam::Value(
            GuardrailValue::SignedInteger(_)
            | GuardrailValue::UnsignedInteger(_)
            | GuardrailValue::Decimal(_),
        ) => "a number",
        SetParam::Value(GuardrailValue::Text(_)) => "a string",
        SetParam::Value(GuardrailValue::Array(_)) => "an array",
        SetParam::Value(GuardrailValue::Object(_)) => "an object",
    };
    InspectVendorError::InvalidParam(key, format!("expected {want}, got {found}"))
}
