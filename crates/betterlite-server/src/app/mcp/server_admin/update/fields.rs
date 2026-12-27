use betterlite_prompts::arguments::json::{Json, Object};

use super::{IssueKind, Location, UpdateError};

fn oversized_integer(value: &str) -> bool {
    // Pydantic counts the minus sign and stops at the first digit past the limit.
    const MAX_INTEGER_BYTES: usize = 4_300;
    let Some(prefix) = value.get(..=MAX_INTEGER_BYTES) else {
        return false;
    };
    let digits = prefix.strip_prefix('-').unwrap_or(prefix);
    !digits.starts_with('0') && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn field_kind(field: &str, input: Option<&Json>) -> IssueKind {
    let text = input.and_then(Json::as_str);
    let is_float = matches!(input, Some(Json::Number(number)) if number.is_f64());
    match field {
        "credentials"
        | "env"
        | "static_headers"
        | "tool_name_to_display_name"
        | "tool_name_to_description"
        | "mcp_info" => IssueKind::DictType,
        "mcp_access_groups" | "allowed_tools" | "extra_headers" | "env_vars" | "args"
        | "byok_description" => IssueKind::ListType,
        "transport" | "auth_type" | "oauth2_flow" => IssueKind::LiteralError,
        "allow_all_keys"
        | "available_on_public_internet"
        | "delegate_auth_to_upstream"
        | "oauth_passthrough"
        | "dcr_bridge"
        | "per_server_oauth_discovery"
        | "is_byok" => {
            let integral = matches!(input, Some(Json::Number(number))
                if number.as_f64().is_some_and(|value| value.fract() == 0.0_f64));
            if text.is_some() || integral {
                IssueKind::BoolParsing
            } else {
                IssueKind::BoolType
            }
        }
        "max_concurrent_requests" if text.is_some_and(oversized_integer) => {
            IssueKind::IntParsingSize
        }
        "max_concurrent_requests" if text.is_some() => IssueKind::IntParsing,
        "max_concurrent_requests" if is_float => IssueKind::IntFromFloat,
        "max_concurrent_requests" => IssueKind::IntType,
        "timeout" if text.is_some() => IssueKind::FloatParsing,
        "timeout" => IssueKind::FloatType,
        _ => IssueKind::StringType,
    }
}

// Serde reports a missing field at the enclosing object. Only append a declared field name.
fn model_issue(loc: &mut Vec<Location>, name: &str, source: &serde_json::Error) -> IssueKind {
    if source
        .to_string()
        .starts_with(&format!("missing field `{name}`"))
    {
        loc.push(Location::Field(name.to_owned()));
        IssueKind::Missing
    } else {
        IssueKind::ModelAttributesType
    }
}

// Serde accepts positional arrays for structs, but the MCP wire models require named fields.
pub(super) fn check_objects(fields: &Object) -> Result<(), UpdateError> {
    if matches!(fields.get("credentials"), Some(Json::List(_))) {
        return Err(UpdateError::Positional {
            kind: IssueKind::DictType,
            loc: vec![
                Location::Field("body".to_owned()),
                Location::Field("credentials".to_owned()),
            ],
        });
    }
    if let Some(Json::List(items)) = fields.get("env_vars")
        && let Some(index) = items.iter().position(|item| matches!(item, Json::List(_)))
    {
        return Err(UpdateError::Positional {
            kind: IssueKind::ModelAttributesType,
            loc: vec![
                Location::Field("body".to_owned()),
                Location::Field("env_vars".to_owned()),
                Location::Index(index),
            ],
        });
    }
    Ok(())
}

pub(super) fn typed_failure(
    mut loc: Vec<Location>,
    source: serde_json::Error,
    fields: Option<&Object>,
) -> UpdateError {
    let kind = match loc.as_slice() {
        [_] => model_issue(&mut loc, "server_id", &source),
        [_, Location::Field(field)] => {
            let input = fields.and_then(|values| values.get(field));
            // MCPInfo validates protocol_version after decoding the metadata map.
            if field == "mcp_info" && matches!(input, Some(Json::Object(_))) {
                return UpdateError::Protocol(source);
            }
            field_kind(field, input)
        }
        [_, Location::Field(list), Location::Index(_)] if list == "env_vars" => {
            model_issue(&mut loc, "name", &source)
        }
        [
            _,
            Location::Field(list),
            Location::Index(_),
            Location::Field(field),
        ] if list == "env_vars" && field == "scope" => IssueKind::Enum,
        [_, Location::Field(parent), Location::Field(field)] if parent == "credentials" => {
            match field.as_str() {
                "scopes" | "redirect_uris" => IssueKind::ListType,
                "token_endpoint_auth_method" => IssueKind::LiteralError,
                _ => IssueKind::StringType,
            }
        }
        _ => IssueKind::StringType,
    };
    UpdateError::Invalid { kind, loc, source }
}
