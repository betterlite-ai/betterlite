#![cfg(test)]

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::Role;
use betterlite_models::decisions::Json;
use serde_json::Number;

use super::{
    ClaudePluginAccessInput, MarketplaceEntry, MarketplacePluginRow, SkippedMarketplacePlugin,
};
use crate::api::claude_plugin_policy::{PluginCaller, PluginObjectPermission};
use crate::api::claude_plugin_read::PluginManifestFields;

const ALPHA_MANIFEST: &str = r#"{"name":"plugin-alpha","source":{"source":"github","repo":"org/alpha"},"author":{"name":"Ada"},"homepage":"https://example.com/alpha","keywords":["one","two"],"category":"dev","domain":"Productivity","namespace":"workflows"}"#;
const BETA_MANIFEST: &str = r#"{"source":{"source":"url","url":"https://example.com/beta.git"}}"#;
const NULL_MANIFEST: &str =
    r#"{"source":null,"author":null,"homepage":7,"keywords":[],"category":{"nested":true}}"#;
const NO_SOURCE_MANIFEST: &str = r#"{"name":"plugin-gamma"}"#;

const PUBLIC_CATALOG: &str = r#"{"name":"litellm","owner":{"name":"LiteLLM","email":"support@litellm.ai"},"plugins":[{"name":"plugin-alpha","source":{"source":"github","repo":"org/alpha"},"version":"2.1.0","description":"First plugin","author":{"name":"Ada"},"homepage":"https://example.com/alpha","keywords":["one","two"],"category":"dev"},{"name":"plugin-null","source":null,"author":null,"homepage":7,"keywords":[],"category":{"nested":true}}]}"#;
const ADMIN_CATALOG: &str = r#"{"name":"litellm","owner":{"name":"LiteLLM","email":"support@litellm.ai"},"plugins":[{"name":"plugin-alpha","source":{"source":"github","repo":"org/alpha"},"version":"2.1.0","description":"First plugin","author":{"name":"Ada"},"homepage":"https://example.com/alpha","keywords":["one","two"],"category":"dev"},{"name":"plugin-beta","source":{"source":"url","url":"https://example.com/beta.git"},"version":"1.0.0"},{"name":"plugin-null","source":null,"author":null,"homepage":7,"keywords":[],"category":{"nested":true}}]}"#;
const GRANTED_CATALOG: &str = r#"{"name":"litellm","owner":{"name":"LiteLLM","email":"support@litellm.ai"},"plugins":[{"name":"plugin-alpha","source":{"source":"github","repo":"org/alpha"},"version":"2.1.0","description":"First plugin","author":{"name":"Ada"},"homepage":"https://example.com/alpha","keywords":["one","two"],"category":"dev"},{"name":"plugin-beta","source":{"source":"url","url":"https://example.com/beta.git"},"version":"1.0.0"},{"name":"plugin-null","source":null,"author":null,"homepage":7,"keywords":[],"category":{"nested":true}}]}"#;

fn manifest(source: &str) -> PluginManifestFields {
    let decoded: Json = serde_json::from_str(source).expect("the test manifest");
    PluginManifestFields::from_manifest(decoded).expect("the test manifest is an object")
}

fn row(
    name: &str,
    enabled: bool,
    version: Option<&str>,
    description: Option<&str>,
    source: &str,
) -> MarketplacePluginRow {
    MarketplacePluginRow {
        name: name.to_owned(),
        version: version.map(str::to_owned),
        description: description.map(str::to_owned),
        enabled,
        manifest: manifest(source),
    }
}

fn plugins() -> Vec<MarketplacePluginRow> {
    vec![
        row(
            "plugin-alpha",
            true,
            Some("2.1.0"),
            Some("First plugin"),
            ALPHA_MANIFEST,
        ),
        row("plugin-beta", false, Some("1.0.0"), None, BETA_MANIFEST),
        row("plugin-gamma", true, None, None, NO_SOURCE_MANIFEST),
        row("plugin-null", true, None, None, NULL_MANIFEST),
    ]
}

fn principal(roles: Vec<Role>) -> Principal {
    let mut identity: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"key-owner","auth_method":"api_key"}"#,
    )
    .expect("the test principal");
    identity.roles = roles;
    identity
}

fn caller(object_permission: Option<PluginObjectPermission>) -> PluginCaller {
    PluginCaller {
        principal: principal(Vec::new()),
        object_permission,
        team_object_permission: None,
    }
}

fn run(caller_input: Option<PluginCaller>) -> super::ClaudePluginAccessResult {
    ClaudePluginAccessInput {
        caller: caller_input,
        plugins: plugins(),
    }
    .run()
}

#[test]
fn public_catalog_holds_enabled_plugins() {
    let result = run(None);
    assert_eq!(
        serde_json::to_string(&result.catalog).expect("the catalog serializes"),
        PUBLIC_CATALOG
    );
    assert_eq!(
        result.skipped,
        vec![SkippedMarketplacePlugin {
            name: "plugin-gamma".to_owned(),
        }]
    );
}

#[test]
fn admin_sees_disabled_plugins() {
    let admin = PluginCaller {
        principal: principal(vec![Role::PlatformAdmin]),
        object_permission: None,
        team_object_permission: None,
    };
    let result = run(Some(admin));
    assert_eq!(
        serde_json::to_string(&result.catalog).expect("the catalog serializes"),
        ADMIN_CATALOG
    );
    assert_eq!(result.catalog.plugins.len(), 3);
}

#[test]
fn granted_key_sees_its_disabled_plugin() {
    let granted = caller(Some(PluginObjectPermission {
        skills: Some(vec!["plugin-beta".to_owned()]),
    }));
    let result = run(Some(granted));
    assert_eq!(
        serde_json::to_string(&result.catalog).expect("the catalog serializes"),
        GRANTED_CATALOG
    );
    assert_eq!(
        result
            .catalog
            .plugins
            .iter()
            .map(|plugin| plugin.name.as_str())
            .collect::<Vec<&str>>(),
        vec!["plugin-alpha", "plugin-beta", "plugin-null"]
    );
}

#[test]
fn entry_keeps_the_manifest_values_it_receives() {
    let entry = MarketplaceEntry {
        name: "plugin-null".to_owned(),
        source: Json::Null,
        version: None,
        description: None,
        author: Some(Json::Null),
        homepage: Some(Json::Number(Number::from(7_i32))),
        keywords: Some(Json::List(Vec::new())),
        category: None,
    };
    assert_eq!(
        serde_json::to_string(&entry).expect("the entry serializes"),
        r#"{"name":"plugin-null","source":null,"author":null,"homepage":7,"keywords":[]}"#
    );
}
