use std::collections::BTreeMap;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup, parse_view};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, resolve_number, resolve_string};
use crate::sections::Section;

mod tests;

const PATH: &str = "router_settings.weights";
pub type Group = BTreeMap<String, f64>;
pub type Weights = BTreeMap<String, Group>;
pub type Settings = Option<Box<Weights>>;
type Input = BTreeMap<String, BTreeMap<String, RawNumber>>;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    router_settings: Option<Router>,
}

#[derive(Debug, Deserialize)]
struct Router {
    weights: Option<Source>,
    #[serde(default)]
    allowed_fails_policy: Option<CooldownPolicy>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CooldownPolicy {
    #[serde(rename = "ContentPolicyViolationErrorAllowedFails")]
    content_policy_violation: Option<IgnoredAny>,
    #[serde(rename = "BadRequestErrorAllowedFails")]
    bad_request: Option<IgnoredAny>,
    #[serde(rename = "AuthenticationErrorAllowedFails")]
    authentication: Option<IgnoredAny>,
    #[serde(rename = "TimeoutErrorAllowedFails")]
    timeout: Option<IgnoredAny>,
    #[serde(rename = "RateLimitErrorAllowedFails")]
    rate_limit: Option<IgnoredAny>,
    #[serde(rename = "InternalServerErrorAllowedFails")]
    internal_server: Option<IgnoredAny>,
    #[serde(rename = "ServiceUnavailableErrorAllowedFails")]
    service_unavailable: Option<IgnoredAny>,
    #[serde(rename = "BadGatewayErrorAllowedFails")]
    bad_gateway: Option<IgnoredAny>,
    #[serde(rename = "NotFoundErrorAllowedFails")]
    not_found: Option<IgnoredAny>,
}

impl CooldownPolicy {
    fn discard_values(self) {
        let _ = (
            self.content_policy_violation,
            self.bad_request,
            self.authentication,
            self.timeout,
            self.rate_limit,
            self.internal_server,
            self.service_unavailable,
            self.bad_gateway,
            self.not_found,
        );
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged, expecting = "a router_settings.weights mapping")]
enum Source {
    Inline(Input),
    Environment(String),
    Other(IgnoredAny),
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let Some(router) = self.router_settings else {
            return Ok(None);
        };
        if let Some(policy) = router.allowed_fails_policy {
            policy.discard_values();
        }
        let Some(source) = router.weights else {
            return Ok(None);
        };
        tracing::warn!(
            "Key 'weights' is not a valid argument for Router.__init__(). Ignoring this key."
        );
        let groups = match source_groups(source, lookup) {
            Ok(Some(groups)) => groups,
            Ok(None) => return Ok(None),
            Err(error) => {
                tracing::warn!(%error, "ignoring invalid router_settings.weights");
                return Ok(None);
            }
        };
        let mut weights = Weights::new();
        for (name, members) in groups {
            match resolve_group(&name, members, lookup) {
                Ok(group) => {
                    weights.insert(name, group);
                }
                Err(error) => {
                    tracing::warn!(%error, "ignoring invalid router_settings.weights");
                    return Ok(None);
                }
            }
        }
        Ok(Some(Box::new(weights)))
    }
}

// Router.__init__ ignores the key, so the boundary still resolves environment and numbers once here but never rejects startup.
fn source_groups<L>(source: Source, lookup: &L) -> Result<Option<Input>, ConfigError>
where
    L: EnvironmentLookup,
{
    let invalid = ConfigError::InvalidScalar {
        path: PATH.to_owned(),
        value: false,
    };
    match source {
        Source::Inline(groups) => Ok(Some(groups)),
        Source::Environment(reference) => {
            if !reference.starts_with("os.environ/") {
                return Err(invalid);
            }
            let text = resolve_string(reference, PATH, lookup)?;
            if text.is_empty() {
                return Ok(None);
            }
            Ok(Some(parse_view::<Input>(&text)?.0))
        }
        Source::Other(_) => Err(invalid),
    }
}

fn resolve_group(
    name: &str,
    members: BTreeMap<String, RawNumber>,
    lookup: &dyn EnvironmentLookup,
) -> Result<Group, ConfigError> {
    let path = format!("{PATH}.{name}");
    let invalid = ConfigError::InvalidScalar {
        path: path.clone(),
        value: false,
    };
    if name.trim().is_empty() {
        return Err(invalid);
    }
    let mut group = Group::new();
    for (id, number) in members {
        if id.trim().is_empty()
            || matches!(&number, RawNumber::Text(text) if !text.starts_with("os.environ/"))
        {
            return Err(invalid);
        }
        let Some(weight) =
            resolve_number(Some(number), &format!("{path}.{id}"), lookup, parse_float)?
        else {
            continue;
        };
        if !weight.is_finite() || weight < 0.0_f64 {
            return Err(invalid);
        }
        group.insert(id, weight);
    }
    if !group.is_empty() && group.values().all(|weight| *weight <= 0.0_f64) {
        return Err(invalid);
    }
    Ok(group)
}
