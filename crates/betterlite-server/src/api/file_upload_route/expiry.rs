use betterlite_bedrock::image_models::sizing::parse_python_int;
use betterlite_core::api::request_form::values::{FormParts, PartValue};
use betterlite_models::decisions::Json;
use betterlite_openai::files::records::ExpiresAfter;
use rust_decimal::Decimal;

use super::{Failure, internal};

const ANCHOR: &str = "created_at";
const SETTING: &str =
    "Server configuration error: team metadata field 'enforced_file_expires_after'";
const CONTACT: &str = "Contact your team or proxy admin to fix this setting.";

pub(super) fn detail(status: u16, text: &str) -> Failure {
    let quoted = if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{text}'")
    };
    Failure::Http {
        status,
        detail: format!("{{'error': {quoted}}}"),
    }
}

fn upload(field: &str) -> Failure {
    detail(
        400,
        &format!("expires_after[{field}] must be a string, not a file upload"),
    )
}
pub(super) fn client(form: &FormParts) -> Result<Option<ExpiresAfter>, Failure> {
    let part = |name: &str| {
        form.items
            .iter()
            .rev()
            .find(|field| field.name == name)
            .map(|field| &field.value)
    };
    let anchor_part = part("expires_after[anchor]");
    let seconds_part = part("expires_after[seconds]");
    if anchor_part.is_none() && seconds_part.is_none() {
        return Ok(None);
    }
    let Some((first, second)) = anchor_part.zip(seconds_part) else {
        const PAIR: &str = "Both expires_after[anchor] and expires_after[seconds] must be provided if expires_after is specified";
        return Err(detail(400, PAIR));
    };
    let PartValue::Text(anchor) = first else {
        return Err(upload("anchor"));
    };
    let PartValue::Text(seconds) = second else {
        return Err(upload("seconds"));
    };
    if anchor != ANCHOR {
        return Err(detail(
            400,
            &format!("expires_after[anchor] must be 'created_at', got '{anchor}'"),
        ));
    }
    let value = parse_python_int(seconds).map_err(|error| {
        detail(
            400,
            &format!("expires_after[seconds] must be a valid integer, got '{seconds}': {error}"),
        )
    })?;
    Ok(Some(ExpiresAfter { seconds: value }))
}

pub(super) fn enforce(
    team: Option<&Json>,
    client: Option<ExpiresAfter>,
) -> Result<Option<ExpiresAfter>, Failure> {
    let fields = match team {
        None | Some(Json::Null) => return Ok(client),
        Some(Json::Object(fields)) => Some(fields),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Text(_)) => None,
    };
    let Some((anchor, value)) = fields.and_then(|data| data.get("anchor").zip(data.get("seconds")))
    else {
        return Err(detail(
            500,
            &format!(
                "{SETTING} is malformed - must contain 'anchor' and 'seconds' keys. {CONTACT}"
            ),
        ));
    };
    if !matches!(anchor, Json::Text(text) if text == ANCHOR) {
        let given = serde_json::to_string(anchor).map_err(internal)?;
        let name = given.trim_matches('"');
        return Err(detail(
            500,
            &format!("{SETTING} has invalid anchor '{name}' - must be 'created_at'. {CONTACT}"),
        ));
    }
    let seconds = match value {
        Json::Bool(flag) => i64::from(*flag),
        Json::Number(number) => {
            let decimal = number.to_string().parse::<Decimal>().map_err(internal)?;
            i64::try_from(decimal.trunc()).map_err(internal)?
        }
        Json::Text(text) => parse_python_int(text).map_err(internal)?,
        Json::Null | Json::List(_) | Json::Object(_) => {
            return Err(internal("invalid team expiry seconds"));
        }
    };
    Ok(Some(ExpiresAfter { seconds }))
}
