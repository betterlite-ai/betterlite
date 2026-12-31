#![cfg(test)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::process;
use std::sync::Arc;
use std::time::Instant;

use betterlite_models::sandbox_dispatch::{SandboxToolConfig, SandboxToolEntry};
use betterlite_secret_managers::secret_contracts::SecretFuture;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::ports::{
    AzureOidcError, AzureOidcTokens, OidcClock, OidcHttp, OidcHttpError, OidcRequest, OidcResponse,
    OidcTokenCache,
};
use secrecy::{ExposeSecret as _, SecretString};
use tracing::Level;
use tracing::subscriber::with_default;

use super::{SandboxRegistryError, SandboxToolRegistry};

struct NoOidc;

impl OidcHttp for NoOidc {
    fn get(&self, _request: OidcRequest) -> SecretFuture<'_, OidcResponse, OidcHttpError> {
        Box::pin(async move {
            Err(OidcHttpError::Request {
                message: "no network in tests".to_owned(),
            })
        })
    }
}

impl AzureOidcTokens for NoOidc {
    fn token<'borrowed>(
        &'borrowed self,
        _scope: &'borrowed str,
    ) -> SecretFuture<'borrowed, Option<SecretString>, AzureOidcError> {
        Box::pin(async move { Ok(None) })
    }
}

impl OidcClock for NoOidc {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn unix_seconds(&self) -> i64 {
        0
    }
}

fn secrets() -> SecretLookup {
    SecretLookup {
        manager: Arc::default(),
        oidc_http: Arc::new(NoOidc),
        azure_tokens: Arc::new(NoOidc),
        clock: Arc::new(NoOidc),
        oidc_cache: OidcTokenCache::default(),
    }
}

fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn configured(
    name: Option<&str>,
    provider: Option<&str>,
    api_key: Option<&str>,
    api_base: Option<&str>,
) -> SandboxToolEntry {
    SandboxToolEntry::Configured(SandboxToolConfig {
        name: name.map(str::to_owned),
        provider: provider.map(str::to_owned),
        api_key: api_key.map(SecretString::from),
        api_base: api_base.map(str::to_owned),
    })
}

async fn register(
    entries: &[SandboxToolEntry],
    environment: &BTreeMap<String, String>,
) -> SandboxToolRegistry {
    let tools = SandboxToolRegistry::resolve_tool_entries(entries, &secrets(), environment)
        .await
        .unwrap();
    SandboxToolRegistry { tools }
}

fn warn_log<T, F>(label: &str, run: F) -> (T, String)
where
    F: FnOnce() -> T,
{
    let path = env::temp_dir().join(format!(
        "betterlite-sandbox-registry-{}-{label}.log",
        process::id()
    ));
    let log = fs::File::create(&path).unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(Level::WARN)
        .with_writer(Arc::new(log))
        .finish();
    let result = with_default(subscriber, run);
    let logged = fs::read_to_string(&path).unwrap();
    fs::remove_file(&path).unwrap();
    (result, logged)
}

#[tokio::test]
async fn resolves_a_configured_tool_by_name() {
    let registry = register(
        &[configured(
            Some("tools"),
            Some("e2b"),
            Some("plain-key"),
            Some("https://e2b.test"),
        )],
        &BTreeMap::new(),
    )
    .await;
    let tool = registry.tools.get("tools").expect("the tool registers");
    assert_eq!(tool.provider, "e2b");
    assert_eq!(
        tool.api_key
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned())
            .as_deref(),
        Some("plain-key")
    );
    assert_eq!(tool.api_base.as_deref(), Some("https://e2b.test"));
}

#[tokio::test]
async fn resolves_a_registered_name_and_returns_none_for_an_unknown_one() {
    let registry = register(
        &[configured(Some("tools"), Some("e2b"), None, None)],
        &BTreeMap::new(),
    )
    .await;
    assert!(registry.tools.contains_key("tools"));
    assert!(!registry.tools.contains_key("missing"));
}

#[tokio::test]
async fn resolves_os_environ_references_through_the_lookup() {
    let registry = register(
        &[configured(
            Some("tools"),
            Some("e2b"),
            Some("os.environ/E2B_API_KEY"),
            Some("os.environ/E2B_API_BASE"),
        )],
        &environment(&[
            ("E2B_API_KEY", "resolved-key"),
            ("E2B_API_BASE", "https://e2b.test"),
        ]),
    )
    .await;
    let tool = registry.tools.get("tools").expect("the tool registers");
    assert_eq!(
        tool.api_key
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned())
            .as_deref(),
        Some("resolved-key")
    );
    assert_eq!(tool.api_base.as_deref(), Some("https://e2b.test"));
}

#[tokio::test]
async fn a_missing_environment_variable_resolves_to_none() {
    let registry = register(
        &[configured(
            Some("tools"),
            Some("e2b"),
            Some("os.environ/MISSING"),
            None,
        )],
        &BTreeMap::new(),
    )
    .await;
    let tool = registry.tools.get("tools").expect("the tool registers");
    assert!(tool.api_key.is_none());
}

#[tokio::test]
async fn an_environment_value_that_reads_as_a_flag_resolves_to_none() {
    let registry = register(
        &[configured(
            Some("tools"),
            Some("e2b"),
            Some("os.environ/FLAG"),
            None,
        )],
        &environment(&[("FLAG", "true")]),
    )
    .await;
    let tool = registry.tools.get("tools").expect("the tool registers");
    assert!(tool.api_key.is_none());
}

#[tokio::test]
async fn an_empty_environment_value_resolves_to_empty_text() {
    let registry = register(
        &[configured(
            Some("tools"),
            Some("e2b"),
            Some("os.environ/EMPTY"),
            None,
        )],
        &environment(&[("EMPTY", "")]),
    )
    .await;
    let tool = registry.tools.get("tools").expect("the tool registers");
    assert_eq!(
        tool.api_key
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned())
            .as_deref(),
        Some("")
    );
}

#[tokio::test]
async fn a_value_without_the_os_environ_prefix_stays_as_written() {
    let registry = register(
        &[configured(
            Some("tools"),
            Some("e2b"),
            Some("aws_secret_manager/key"),
            Some("aws_secret_manager/base"),
        )],
        &BTreeMap::new(),
    )
    .await;
    let tool = registry.tools.get("tools").expect("the tool registers");
    assert_eq!(
        tool.api_key
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned())
            .as_deref(),
        Some("aws_secret_manager/key")
    );
    assert_eq!(tool.api_base.as_deref(), Some("aws_secret_manager/base"));
}

#[tokio::test]
async fn a_secret_lookup_failure_names_the_reference() {
    let error = SandboxToolRegistry::resolve_tool_entries(
        &[configured(
            Some("tools"),
            Some("e2b"),
            Some("os.environ/oidc/bogus/audience"),
            None,
        )],
        &secrets(),
        &BTreeMap::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        &error,
        SandboxRegistryError::Secret { reference, .. }
            if reference == "os.environ/oidc/bogus/audience"
    ));
}

#[tokio::test]
async fn skips_an_entry_missing_a_name() {
    let (registry, log) = warn_log("missing-name", || {
        register(
            &[
                configured(None, Some("e2b"), Some("key"), None),
                configured(Some(""), Some("e2b"), Some("key"), None),
                configured(Some("kept"), Some("e2b"), Some("key"), None),
            ],
            &BTreeMap::new(),
        )
        .await
    });
    assert!(registry.tools.contains_key("kept"));
    assert!(!registry.tools.contains_key(""));
    assert_eq!(
        log.matches("skipping entry missing 'sandbox_tool_name'")
            .count(),
        2,
        "{log}"
    );
}

#[tokio::test]
async fn skips_an_entry_missing_a_provider() {
    let (registry, log) = warn_log("missing-provider", || {
        register(
            &[
                configured(Some("no-provider"), None, Some("key"), None),
                configured(Some("empty-provider"), Some(""), Some("key"), None),
                configured(Some("kept"), Some("e2b"), Some("key"), None),
            ],
            &BTreeMap::new(),
        )
        .await
    });
    assert!(!registry.tools.contains_key("no-provider"));
    assert!(!registry.tools.contains_key("empty-provider"));
    assert!(registry.tools.contains_key("kept"));
    assert_eq!(
        log.matches("skipping entry missing 'sandbox_provider'")
            .count(),
        2,
        "{log}"
    );
}

#[tokio::test]
async fn skips_an_entry_that_is_not_an_object() {
    let (registry, log) = warn_log("not-an-object", || {
        register(
            &[
                SandboxToolEntry::NotAnObject,
                configured(Some("kept"), Some("e2b"), None, None),
            ],
            &BTreeMap::new(),
        )
        .await
    });
    assert!(registry.tools.contains_key("kept"));
    assert_eq!(log.matches("skipping non-dict entry").count(), 1, "{log}");
}

#[tokio::test]
async fn replaces_the_previous_registry_on_every_install_call() {
    let mut registry = register(
        &[
            configured(Some("first"), Some("e2b"), None, None),
            configured(Some("second"), Some("e2b"), None, None),
        ],
        &BTreeMap::new(),
    )
    .await;
    let resolved = SandboxToolRegistry::resolve_tool_entries(
        &[configured(Some("second"), Some("opensandbox"), None, None)],
        &secrets(),
        &BTreeMap::new(),
    )
    .await
    .unwrap();
    registry.tools = resolved;
    assert!(!registry.tools.contains_key("first"));
    let second = registry.tools.get("second").expect("the second tool stays");
    assert_eq!(second.provider, "opensandbox");
}

#[tokio::test]
async fn resolved_tools_install_as_registered() {
    let env_key = Some("os.environ/E2B_API_KEY");
    let env_base = Some("os.environ/E2B_API_BASE");
    let entries = [
        configured(
            Some("tools"),
            Some("e2b"),
            Some("plain-key"),
            Some("https://e2b.test"),
        ),
        configured(Some("env"), Some("opensandbox"), env_key, env_base),
        configured(Some("skipped"), Some(""), Some("key"), None),
        SandboxToolEntry::NotAnObject,
    ];
    let environment = environment(&[
        ("E2B_API_KEY", "resolved-key"),
        ("E2B_API_BASE", "https://env.test"),
    ]);
    let resolved = SandboxToolRegistry::resolve_tool_entries(&entries, &secrets(), &environment)
        .await
        .unwrap();
    let registry = SandboxToolRegistry { tools: resolved };
    let names: Vec<&str> = registry.tools.keys().map(String::as_str).collect();
    assert_eq!(names, ["env", "tools"]);
    assert_installed(&registry, "tools", "e2b", "plain-key", "https://e2b.test");
    assert_installed(
        &registry,
        "env",
        "opensandbox",
        "resolved-key",
        "https://env.test",
    );
}

fn assert_installed(
    registry: &SandboxToolRegistry,
    name: &str,
    provider: &str,
    api_key: &str,
    api_base: &str,
) {
    let tool = registry
        .tools
        .get(name)
        .expect("the resolved tool installs");
    assert_eq!(tool.provider, provider);
    assert_eq!(
        tool.api_key
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned())
            .as_deref(),
        Some(api_key)
    );
    assert_eq!(tool.api_base.as_deref(), Some(api_base));
}

#[tokio::test]
async fn keeps_the_last_entry_for_a_duplicate_name() {
    let registry = register(
        &[
            configured(Some("tools"), Some("e2b"), Some("first-key"), None),
            configured(Some("tools"), Some("opensandbox"), Some("second-key"), None),
        ],
        &BTreeMap::new(),
    )
    .await;
    let tool = registry.tools.get("tools").expect("the tool registers");
    assert_eq!(tool.provider, "opensandbox");
    assert_eq!(
        tool.api_key
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned())
            .as_deref(),
        Some("second-key")
    );
}
