use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

const ENABLE_TAG_FILTERING_PATH: &str = "router_settings.enable_tag_filtering";
const MATCH_ANY_PATH: &str = "router_settings.tag_filtering_match_any";
const ROUTING_PREFIX_PATH: &str = "router_settings.tag_routing_prefix";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    router_settings: RawRouterSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawRouterSettings {
    enable_tag_filtering: Option<RawFlag>,
    tag_filtering_match_any: Option<RawFlag>,
    tag_routing_prefix: Option<RawText>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Boolean(bool),
    Text(String),
}

#[derive(Debug, Deserialize)]
#[serde(untagged, expecting = "a string in router_settings.tag_routing_prefix")]
enum RawText {
    Text(String),
}

// RouterSettings declares the two optional keys unset, and Router.enable_tag_filtering's own default is off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub enable_tag_filtering: Option<bool>,
    pub tag_filtering_match_any: bool,
    pub tag_routing_prefix: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enable_tag_filtering: None,
            tag_filtering_match_any: true,
            tag_routing_prefix: None,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let router = self.router_settings;
        Ok(Settings {
            enable_tag_filtering: configured_flag(
                router.enable_tag_filtering,
                ENABLE_TAG_FILTERING_PATH,
                lookup,
            )?,
            tag_filtering_match_any: configured_flag(
                router.tag_filtering_match_any,
                MATCH_ANY_PATH,
                lookup,
            )?
            .unwrap_or(true),
            tag_routing_prefix: configured_text(router.tag_routing_prefix, lookup)?,
        })
    }
}

fn configured_flag<L>(
    value: Option<RawFlag>,
    path: &str,
    lookup: &L,
) -> Result<Option<bool>, ConfigError>
where
    L: EnvironmentLookup,
{
    match value {
        None => Ok(None),
        Some(RawFlag::Boolean(flag)) => Ok(Some(flag)),
        Some(RawFlag::Text(text)) => {
            let name = text.strip_prefix("os.environ/").unwrap_or(path).to_owned();
            let resolved = resolve_string(text, path, lookup)?;
            Ok(betterlite_env::flag(&name, &resolved)?)
        }
    }
}

fn configured_text<L>(value: Option<RawText>, lookup: &L) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(RawText::Text(text)) = value else {
        return Ok(None);
    };
    let from_environment = text.starts_with("os.environ/");
    let resolved = resolve_string(text, ROUTING_PREFIX_PATH, lookup)?;
    // an empty environment variable counts as unset; a literal "" is the explicit value
    if from_environment && resolved.is_empty() {
        return Ok(None);
    }
    Ok(Some(resolved))
}

mod tests;
