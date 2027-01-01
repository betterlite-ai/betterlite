use std::collections::BTreeMap;
use std::num::ParseIntError;
use std::str::FromStr;

use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{resolve_number, resolve_string};
use crate::sections::Section;

mod tests;

// RouterConfig.routing_groups: absent or null means no group, an explicit empty list stays as given.
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    router_settings: RawRouter,
}

#[derive(Debug, Default, Deserialize)]
struct RawRouter {
    routing_groups: Option<Vec<RawGroup>>,
}

#[derive(Debug, Deserialize)]
struct RawGroup {
    group_name: String,
    models: Vec<String>,
    routing_strategy: String,
    routing_strategy_args: Option<IndexMap<String, Json>>,
    model_priorities: Option<BTreeMap<String, RawNumber>>,
}

// One typed entry of router_settings.routing_groups, with every os.environ/ value already resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoutingGroupSettings {
    pub group_name: String,
    pub models: Vec<String>,
    pub routing_strategy: String,
    pub routing_strategy_args: Option<IndexMap<String, Json>>,
    pub model_priorities: Option<BTreeMap<String, u64>>,
}

// boxed so the loaded Config stays small enough for futures that hold it across an await
pub type Settings = Option<Box<RoutingGroupsSettings>>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoutingGroupsSettings {
    pub groups: Vec<RoutingGroupSettings>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let Some(groups) = self.router_settings.routing_groups else {
            return Ok(None);
        };
        let mut converted = Vec::with_capacity(groups.len());
        for (index, group) in groups.into_iter().enumerate() {
            converted.push(group_settings(index, group, lookup)?);
        }
        Ok(Some(Box::new(RoutingGroupsSettings { groups: converted })))
    }
}

fn group_settings<L>(
    index: usize,
    group: RawGroup,
    lookup: &L,
) -> Result<RoutingGroupSettings, ConfigError>
where
    L: EnvironmentLookup,
{
    let path = |field: &str| format!("router_settings.routing_groups.{index}.{field}");
    let mut models = Vec::with_capacity(group.models.len());
    for (position, model) in group.models.into_iter().enumerate() {
        models.push(resolve_string(
            model,
            &format!("router_settings.routing_groups.{index}.models.{position}"),
            lookup,
        )?);
    }
    let group_name = resolve_string(group.group_name, &path("group_name"), lookup)?;
    let routing_strategy =
        resolve_string(group.routing_strategy, &path("routing_strategy"), lookup)?;
    let mut routing_strategy_args = group.routing_strategy_args;
    if routing_strategy == "usage-based-routing"
        && let Some(ttl) = routing_strategy_args
            .as_mut()
            .and_then(|args| args.get_mut("ttl"))
    {
        *ttl = usage_ttl(ttl, &path("routing_strategy_args.ttl"), lookup)?;
    }
    Ok(RoutingGroupSettings {
        group_name,
        models,
        routing_strategy,
        routing_strategy_args,
        model_priorities: priorities(index, group.model_priorities, lookup)?,
    })
}

// Resolve the group's RoutingArgs before YAML exports replace the loader's environment.
fn usage_ttl(
    value: &Json,
    path: &str,
    lookup: &dyn EnvironmentLookup,
) -> Result<Json, ConfigError> {
    let invalid = || ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    };
    let raw = match value {
        Json::Null => return Ok(Json::Null),
        Json::Number(number) => RawNumber::deserialize(number).map_err(|_error| invalid())?,
        Json::Text(text) => RawNumber::Text(text.clone()),
        Json::Bool(_) | Json::List(_) | Json::Object(_) => return Err(invalid()),
    };
    match resolve_number(Some(raw), path, lookup, integer::<i64>)? {
        Some(seconds) if seconds < 0 => Err(invalid()),
        Some(seconds) => Ok(Json::Number(Number::from(seconds))),
        None => Ok(Json::Null),
    }
}

fn priorities<L>(
    index: usize,
    priorities: Option<BTreeMap<String, RawNumber>>,
    lookup: &L,
) -> Result<Option<BTreeMap<String, u64>>, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(raw_priorities) = priorities else {
        return Ok(None);
    };
    let mut resolved = BTreeMap::new();
    for (model, priority) in raw_priorities {
        let path = format!("router_settings.routing_groups.{index}.model_priorities.{model}");
        // an empty variable counts as unset, so that model keeps no priority
        if let Some(value) = resolve_number(Some(priority), &path, lookup, integer::<u64>)? {
            resolved.insert(model, value);
        }
    }
    Ok(Some(resolved))
}

fn integer<T>(text: &str, path: &str) -> Result<T, ConfigError>
where
    T: FromStr<Err = ParseIntError>,
{
    text.parse::<T>()
        .map_err(|source| ConfigError::InvalidInteger {
            path: path.to_owned(),
            source,
        })
}
