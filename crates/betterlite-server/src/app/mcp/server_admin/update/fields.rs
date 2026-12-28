use std::str::FromStr;

use betterlite_db::mcp_stored_contracts::{
    MCPAuth, MCPTokenEndpointAuthMethod, MCPTransport, MCPUpstreamProtocol,
};
use betterlite_prompts::arguments::json::{Json, Object};

use super::scalar::Scalar;
use super::{Issue, IssueKind, Location, UpdateError};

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
    Nested(Container),
}

enum Container {
    List(&'static Rule),
    StringMap,
    Model(&'static [Field], IssueKind),
    Metadata,
}

type Field = (&'static str, Rule);
const FLAG: Rule = Rule::Scalar(Scalar::Flag);
const TEXT: Rule = Rule::Optional(&Rule::Text);
const STRINGS: Rule = Rule::Nested(Container::List(&Rule::Text));
const OPT_STRINGS: Rule = Rule::Optional(&STRINGS);
const STRING_MAP: Rule = Rule::Nested(Container::StringMap);
const MAP: Rule = Rule::Optional(&STRING_MAP);
const METADATA: Rule = Rule::Optional(&Rule::Nested(Container::Metadata));
const REQUEST_LIMIT: Rule = Rule::Optional(&Rule::Scalar(Scalar::Integer));
const CREDENTIAL_FIELDS: Rule = Rule::Nested(Container::Model(CREDENTIALS, IssueKind::DictType));
const VARIABLE: Rule = Rule::Nested(Container::Model(ENV_VAR, IssueKind::ModelAttributesType));
const VARIABLES: Rule = Rule::Nested(Container::List(&VARIABLE));

// FastAPI reports failures in declaration order, even when the caller sends keys in reverse.
const UPDATE: &[Field] = &[
    ("server_id", Rule::RequiredText),
    ("server_name", TEXT),
    ("alias", TEXT),
    ("description", TEXT),
    ("transport", Rule::Transport),
    ("auth_type", Rule::Optional(&Rule::Auth)),
    ("credentials", Rule::Optional(&CREDENTIAL_FIELDS)),
    ("url", TEXT),
    ("spec_path", TEXT),
    ("mcp_info", METADATA),
    ("mcp_access_groups", STRINGS),
    ("allowed_tools", OPT_STRINGS),
    ("tool_name_to_display_name", MAP),
    ("tool_name_to_description", MAP),
    ("extra_headers", OPT_STRINGS),
    ("static_headers", MAP),
    ("env_vars", Rule::Optional(&VARIABLES)),
    ("instructions", TEXT),
    ("command", TEXT),
    ("args", STRINGS),
    ("env", STRING_MAP),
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
    ("max_concurrent_requests", REQUEST_LIMIT),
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
    ("scopes", OPT_STRINGS),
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
    ("redirect_uris", OPT_STRINGS),
    ("token_exchange_profile", TEXT),
];

struct Validation {
    loc: Vec<Location>,
    issues: Vec<Issue>,
    unsupported: Option<Vec<Location>>,
}

pub(super) fn validate(value: &mut Json, loc: Vec<Location>) -> Result<Vec<Issue>, UpdateError> {
    let mut state = Validation {
        loc,
        issues: Vec::new(),
        unsupported: None,
    };
    let root = Container::Model(UPDATE, IssueKind::ModelAttributesType);
    Rule::Nested(root).check(value, &mut state);
    state.finish(value.as_object().and_then(|object| object.get("timeout")))
}

impl Validation {
    // Pydantic accepts NaN and infinities. Only enforce standard JSON after model validation.
    fn finish(mut self, timeout: Option<&Json>) -> Result<Vec<Issue>, UpdateError> {
        let non_finite = match timeout {
            Some(Json::Text(_)) => true,
            Some(Json::Number(number)) => number.as_f64().is_none(),
            Some(Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_)) | None => false,
        };
        if self.issues.is_empty() && non_finite {
            self.loc.push(Location::Field("timeout".to_owned()));
            self.report(IssueKind::FiniteNumber);
        }
        if self.issues.is_empty()
            && let Some(loc) = self.unsupported
        {
            return Err(UpdateError::Unsupported { loc });
        }
        Ok(self.issues)
    }

    fn report(&mut self, kind: IssueKind) {
        self.issues.push(Issue {
            kind,
            loc: self.loc.clone(),
            msg: kind.to_string(),
        });
    }

    fn member(&mut self, at: Location, rule: &Rule, value: Option<&mut Json>) {
        self.loc.push(at);
        match value {
            Some(item) => rule.check(item, self),
            None if matches!(rule, Rule::RequiredText) => self.report(IssueKind::Missing),
            None => {}
        }
        self.loc.pop();
    }

    fn walk(&mut self, shape: &Container, value: &mut Json) -> Result<(), IssueKind> {
        match shape {
            Container::List(rule) => {
                let Json::List(items) = value else {
                    return Err(IssueKind::ListType);
                };
                for (index, item) in items.iter_mut().enumerate() {
                    self.member(Location::Index(index), rule, Some(item));
                }
            }
            Container::Model(fields, mismatch) => {
                let Json::Object(object) = value else {
                    return Err(*mismatch);
                };
                self.model(fields, object);
            }
            Container::StringMap => {
                let Json::Object(entries) = value else {
                    return Err(IssueKind::DictType);
                };
                for (key, entry) in entries {
                    self.member(Location::Field(key.clone()), &Rule::Text, Some(entry));
                }
            }
            Container::Metadata => {
                let fields = value.as_object().ok_or(IssueKind::DictType)?;
                if let Some(version) = fields.get("protocol_version") {
                    self.protocol(version);
                }
            }
        }
        Ok(())
    }

    fn model(&mut self, fields: &[Field], object: &mut Object) {
        for (name, rule) in fields {
            let at = Location::Field((*name).to_owned());
            self.member(at, rule, object.get_mut(*name));
        }
        if self.unsupported.is_none()
            && let Some(key) = object
                .keys()
                .find(|key| !fields.iter().any(|(name, _)| key.as_str() == *name))
        {
            let mut loc = self.loc.clone();
            loc.push(Location::Field(key.clone()));
            self.unsupported = Some(loc);
        }
    }

    fn protocol(&mut self, version: &Json) {
        if version
            .as_str()
            .is_some_and(|text| text.parse::<MCPUpstreamProtocol>().is_ok())
        {
            return;
        }
        // The union reports each alternative under mcp_info, without a protocol_version segment.
        for (branch, kind) in [
            (
                "literal['2024-11-05','2025-03-26','2025-06-18','2025-11-25']",
                IssueKind::Legacy,
            ),
            ("literal['auto']", IssueKind::Auto),
        ] {
            self.loc.push(Location::Field(branch.to_owned()));
            self.report(kind);
            self.loc.pop();
        }
    }
}

impl Rule {
    fn check(&self, value: &mut Json, state: &mut Validation) {
        let result = match self {
            Self::Optional(inner) => {
                if !matches!(value, Json::Null) {
                    inner.check(value, state);
                }
                return;
            }
            Self::Nested(shape) => state.walk(shape, value),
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
            state.report(kind);
        }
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
