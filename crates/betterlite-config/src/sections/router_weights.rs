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

// This sibling is owned by cooldown_decisions; validating its keys here keeps this section's
// router_settings view from hiding an unknown nested policy key from the config loader.
type CooldownPolicy = BTreeMap<CooldownPolicyField, IgnoredAny>;

#[derive(Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
enum CooldownPolicyField {
    #[serde(rename = "ContentPolicyViolationErrorAllowedFails")]
    ContentPolicyViolation,
    #[serde(rename = "BadRequestErrorAllowedFails")]
    BadRequest,
    #[serde(rename = "AuthenticationErrorAllowedFails")]
    Authentication,
    #[serde(rename = "TimeoutErrorAllowedFails")]
    Timeout,
    #[serde(rename = "RateLimitErrorAllowedFails")]
    RateLimit,
    #[serde(rename = "InternalServerErrorAllowedFails")]
    InternalServer,
    #[serde(rename = "ServiceUnavailableErrorAllowedFails")]
    ServiceUnavailable,
    #[serde(rename = "BadGatewayErrorAllowedFails")]
    BadGateway,
    #[serde(rename = "NotFoundErrorAllowedFails")]
    NotFound,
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
        let _known_cooldown_policy = router.allowed_fails_policy;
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
