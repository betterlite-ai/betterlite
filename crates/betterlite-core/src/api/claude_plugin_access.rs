use betterlite_models::decisions::Json;
use serde::Serialize;

use crate::api::claude_plugin_policy::{PluginCaller, PluginRecord, skill_visibility};
use crate::api::claude_plugin_read::PluginManifestFields;

mod tests;

const MARKETPLACE_NAME: &str = "litellm";
const OWNER_NAME: &str = "LiteLLM";
const OWNER_EMAIL: &str = "support@litellm.ai";

// One stored plugin as the marketplace projection reads it; the manifest is already decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarketplacePluginRow {
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub enabled: bool,
    pub manifest: PluginManifestFields,
}

#[derive(Clone, Debug)]
pub struct ClaudePluginAccessInput {
    pub caller: Option<PluginCaller>,
    pub plugins: Vec<MarketplacePluginRow>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MarketplaceOwner {
    pub name: String,
    pub email: String,
}

// get_marketplace's _MarketplaceEntry: source is required and the rest are passed through when present
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MarketplaceEntry {
    pub name: String,
    pub source: Json,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub homepage: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keywords: Option<Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<Json>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MarketplaceCatalog {
    pub name: String,
    pub owner: MarketplaceOwner,
    pub plugins: Vec<MarketplaceEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedMarketplacePlugin {
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudePluginAccessResult {
    pub catalog: MarketplaceCatalog,
    pub skipped: Vec<SkippedMarketplacePlugin>,
}

impl ClaudePluginAccessInput {
    // the rows visibility refuses never reach the projection, and a manifest without source is skipped
    #[must_use]
    pub fn run(self) -> ClaudePluginAccessResult {
        let visibility = skill_visibility(self.caller.as_ref());
        let mut plugins = Vec::with_capacity(self.plugins.len());
        let mut skipped = Vec::new();
        for plugin in self.plugins {
            let record = PluginRecord {
                name: plugin.name.clone(),
                enabled: plugin.enabled,
            };
            if !visibility.allows(&record) {
                continue;
            }
            match marketplace_entry(plugin) {
                Ok(entry) => plugins.push(entry),
                Err(skipped_plugin) => skipped.push(skipped_plugin),
            }
        }
        ClaudePluginAccessResult {
            catalog: catalog(plugins),
            skipped,
        }
    }
}

// the manifest fields are passed through as they are, and a manifest without source skips the plugin
fn marketplace_entry(
    plugin: MarketplacePluginRow,
) -> Result<MarketplaceEntry, SkippedMarketplacePlugin> {
    let MarketplacePluginRow {
        name,
        version,
        description,
        manifest,
        ..
    } = plugin;
    let PluginManifestFields {
        source,
        author,
        homepage,
        keywords,
        category,
        ..
    } = manifest;
    let Some(plugin_source) = source else {
        return Err(SkippedMarketplacePlugin { name });
    };
    Ok(MarketplaceEntry {
        name,
        source: plugin_source,
        version,
        description,
        author,
        homepage,
        keywords,
        category,
    })
}

fn catalog(plugins: Vec<MarketplaceEntry>) -> MarketplaceCatalog {
    MarketplaceCatalog {
        name: MARKETPLACE_NAME.to_owned(),
        owner: MarketplaceOwner {
            name: OWNER_NAME.to_owned(),
            email: OWNER_EMAIL.to_owned(),
        },
        plugins,
    }
}
