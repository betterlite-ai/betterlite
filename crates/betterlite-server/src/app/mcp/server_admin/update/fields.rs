use std::str::FromStr;

use betterlite_db::mcp_stored_contracts::{
    MCPAuth, MCPTokenEndpointAuthMethod, MCPTransport, MCPUpstreamProtocol,
};
use betterlite_prompts::arguments::json::Json;

use super::scalar::Scalar;
use super::{Issue, IssueKind, Location};

enum Rule {
    RequiredText,
    Text,
    Scalar(Scalar),
    Transport,
    Auth,
    Flow,
    Method,
    Scope,
    Optional(&'static Self),
    List(&'static Self),
    StringMap,
    Model(&'static [Field]),
    Credentials,
    Metadata,
}

type Field = (&'static str, Rule);
const FLAG: Rule = Rule::Scalar(Scalar::Flag);
const TEXT: Rule = Rule::Optional(&Rule::Text);
const STRINGS: Rule = Rule::List(&Rule::Text);
const MAP: Rule = Rule::Optional(&Rule::StringMap);

// FastAPI reports failures in declaration order, even when the caller sends keys in reverse.
const UPDATE: &[Field] = &[
    ("server_id", Rule::RequiredText),
    ("server_name", TEXT),
    ("alias", TEXT),
    ("description", TEXT),
    ("transport", Rule::Transport),
    ("auth_type", Rule::Optional(&Rule::Auth)),
    ("credentials", Rule::Optional(&Rule::Credentials)),
    ("url", TEXT),
    ("spec_path", TEXT),
    ("mcp_info", Rule::Optional(&Rule::Metadata)),
    ("mcp_access_groups", STRINGS),
    ("allowed_tools", Rule::Optional(&STRINGS)),
    ("tool_name_to_display_name", MAP),
    ("tool_name_to_description", MAP),
    ("extra_headers", Rule::Optional(&STRINGS)),
    ("static_headers", MAP),
    (
        "env_vars",
        Rule::Optional(&Rule::List(&Rule::Model(ENV_VAR))),
    ),
    ("instructions", TEXT),
    ("command", TEXT),
    ("args", STRINGS),
    ("env", Rule::StringMap),
    ("issuer", TEXT),
    ("authorization_url", TEXT),
    ("token_url", TEXT),
    ("registration_url", TEXT),
    ("oauth2_flow", Rule::Optional(&Rule::Flow)),
    ("token_exchange_endpoint", TEXT),
    ("audience", TEXT),
    ("subject_token_type", TEXT),
    ("token_exchange_profile", TEXT),
    ("allow_all_keys", FLAG),
    ("available_on_public_internet", FLAG),
    ("delegate_auth_to_upstream", FLAG),
    ("oauth_passthrough", FLAG),
    ("dcr_bridge", Rule::Optional(&FLAG)),
    ("per_server_oauth_discovery", FLAG),
    ("is_byok", FLAG),
    ("byok_description", STRINGS),
    ("byok_api_key_help_url", TEXT),
    ("source_url", TEXT),
    ("timeout", Rule::Optional(&Rule::Scalar(Scalar::Float))),
    (
        "max_concurrent_requests",
        Rule::Optional(&Rule::Scalar(Scalar::Integer)),
    ),
];

const ENV_VAR: &[Field] = &[
    ("name", Rule::RequiredText),
    ("value", Rule::Text),
    ("scope", Rule::Scope),
    ("description", TEXT),
];

const CREDENTIALS: &[Field] = &[
    ("auth_value", TEXT),
    ("client_id", TEXT),
    ("client_secret", TEXT),
    ("scopes", Rule::Optional(&STRINGS)),
    ("aws_access_key_id", TEXT),
    ("aws_secret_access_key", TEXT),
    ("aws_session_token", TEXT),
    ("aws_region_name", TEXT),
    ("aws_service_name", TEXT),
    ("aws_role_name", TEXT),
    ("aws_session_name", TEXT),
    ("audience", TEXT),
    ("token_exchange_endpoint", TEXT),
    ("subject_token_type", TEXT),
    ("id_jag_resource_token_endpoint", TEXT),
    ("id_jag_resource", TEXT),
    ("upstream_resource", TEXT),
    ("upstream_token_header", TEXT),
    ("client_private_key", TEXT),
    ("client_private_key_id", TEXT),
    ("client_assertion_signing_alg", TEXT),
    ("token_endpoint_auth_method", Rule::Optional(&Rule::Method)),
    ("redirect_uris", Rule::Optional(&STRINGS)),
    ("token_exchange_profile", TEXT),
];

pub(super) fn validate(value: &mut Json, loc: &mut Vec<Location>) -> Vec<Issue> {
    let mut issues = Vec::new();
    Rule::Model(UPDATE).check(value, loc, &mut issues);
    // Pydantic accepts NaN and infinities. Standard JSON cannot carry them to the writer.
    if issues.is_empty()
        && let Some(timeout) = value.as_object().and_then(|object| object.get("timeout"))
    {
        let non_finite = match timeout {
            Json::Text(_) => true,
            Json::Number(number) => number.as_f64().is_none(),
            Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => false,
        };
        if non_finite {
            loc.push(Location::Field("timeout".to_owned()));
            report(IssueKind::FiniteNumber, loc, &mut issues);
            loc.pop();
        }
    }
    issues
}

fn report(kind: IssueKind, loc: &[Location], issues: &mut Vec<Issue>) {
    issues.push(Issue {
        kind,
        loc: loc.to_vec(),
        msg: kind.to_string(),
    });
}

impl Rule {
    fn check(&self, value: &mut Json, loc: &mut Vec<Location>, issues: &mut Vec<Issue>) {
        let result = match self {
            Self::Optional(inner) => {
                if !matches!(value, Json::Null) {
                    inner.check(value, loc, issues);
                }
                return;
            }
            Self::Model(fields) => model(value, fields, loc, issues),
            Self::Credentials if value.as_object().is_none() => Err(IssueKind::DictType),
            Self::Credentials => model(value, CREDENTIALS, loc, issues),
            Self::Metadata => metadata(value, loc, issues),
            Self::List(item) => item.list(value, loc, issues),
            Self::StringMap => string_map(value, loc, issues),
            Self::Scalar(kind) => kind.coerce(value),
            Self::Text | Self::RequiredText if value.as_str().is_none() => {
                Err(IssueKind::StringType)
            }
            Self::Text | Self::RequiredText => Ok(()),
            Self::Auth => literal::<MCPAuth>(value, IssueKind::Auth),
            Self::Transport => literal::<MCPTransport>(value, IssueKind::Transport),
            Self::Method => literal::<MCPTokenEndpointAuthMethod>(value, IssueKind::Method),
            Self::Flow => match value.as_str() {
                Some("client_credentials" | "authorization_code") => Ok(()),
                Some(_) | None => Err(IssueKind::Flow),
            },
            Self::Scope => match value.as_str() {
                Some("global" | "user") => Ok(()),
                Some(_) | None => Err(IssueKind::Enum),
            },
        };
        if let Err(kind) = result {
            report(kind, loc, issues);
        }
    }

    fn list(
        &self,
        value: &mut Json,
        loc: &mut Vec<Location>,
        issues: &mut Vec<Issue>,
    ) -> Result<(), IssueKind> {
        let Json::List(items) = value else {
            return Err(IssueKind::ListType);
        };
        for (index, item) in items.iter_mut().enumerate() {
            loc.push(Location::Index(index));
            self.check(item, loc, issues);
            loc.pop();
        }
        Ok(())
    }
}

fn literal<T>(value: &Json, error: IssueKind) -> Result<(), IssueKind>
where
    T: FromStr,
{
    value
        .as_str()
        .ok_or(error)?
        .parse::<T>()
        .map(drop)
        .map_err(|_source| error)
}

fn model(
    value: &mut Json,
    fields: &[Field],
    loc: &mut Vec<Location>,
    issues: &mut Vec<Issue>,
) -> Result<(), IssueKind> {
    let Json::Object(object) = value else {
        return Err(IssueKind::ModelAttributesType);
    };
    for (name, rule) in fields {
        loc.push(Location::Field((*name).to_owned()));
        if let Some(item) = object.get_mut(*name) {
            rule.check(item, loc, issues);
        } else if matches!(rule, Rule::RequiredText) {
            report(IssueKind::Missing, loc, issues);
        }
        loc.pop();
    }
    Ok(())
}

fn string_map(
    value: &mut Json,
    loc: &mut Vec<Location>,
    issues: &mut Vec<Issue>,
) -> Result<(), IssueKind> {
    let Json::Object(entries) = value else {
        return Err(IssueKind::DictType);
    };
    for (key, entry) in entries {
        loc.push(Location::Field(key.clone()));
        Rule::Text.check(entry, loc, issues);
        loc.pop();
    }
    Ok(())
}

fn metadata(
    value: &Json,
    loc: &mut Vec<Location>,
    issues: &mut Vec<Issue>,
) -> Result<(), IssueKind> {
    let fields = value.as_object().ok_or(IssueKind::DictType)?;
    if let Some(version) = fields.get("protocol_version")
        && !version
            .as_str()
            .is_some_and(|text| text.parse::<MCPUpstreamProtocol>().is_ok())
    {
        for (branch, kind) in [
            (
                "literal['2024-11-05','2025-03-26','2025-06-18','2025-11-25']",
                IssueKind::Legacy,
            ),
            ("literal['auto']", IssueKind::Auto),
        ] {
            loc.push(Location::Field(branch.to_owned()));
            report(kind, loc, issues);
            loc.pop();
        }
    }
    Ok(())
}
