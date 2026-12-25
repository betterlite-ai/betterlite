#![cfg(test)]

mod flow;

use super::custom::{CustomSso, HookError};
use super::policy::{ProviderResult, extract, verify_group};
use crate::python_hooks::PythonHooks;
use betterlite_auth::sso_types::identity::OpenIdIdentity;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_config::sso_browser_session::{Access, Policy};
use rstest::rstest;
use std::collections::BTreeMap;
use std::fs;

#[rstest]
#[case::names(None, Some("A"), Some("B"), Some("A@OK"), "AB")]
#[case::last(None, None, Some("B"), None, "B")]
#[case::email(None, None, None, Some("A@OK"), "a@ok")]
#[case::explicit_empty(Some(""), Some("A"), None, Some("A@OK"), "a@ok")]
#[case::id(Some("id"), Some("A"), None, None, "id")]
fn identity_fallbacks(
    #[case] id: Option<&str>,
    #[case] first: Option<&str>,
    #[case] last: Option<&str>,
    #[case] email: Option<&str>,
    #[case] expected: &str,
) {
    let identity = OpenIdIdentity {
        id: id.map(str::to_owned),
        email: email.map(str::to_owned),
        first_name: first.map(str::to_owned),
        last_name: last.map(str::to_owned),
        display_name: None,
        picture: None,
        provider: None,
        team_ids: Vec::new(),
        user_role: None,
        extra_fields: None,
    };
    let policy = Policy {
        domains: Some(vec!["ok".to_owned()]),
        role_attribute: "role".to_owned(),
        access: Access::All,
    };
    let parsed = extract(ProviderResult::Plain(&identity), &policy, None).unwrap();
    assert_eq!(parsed.user_id.as_deref(), Some(expected));
    assert_eq!(parsed.user_email, email.map(str::to_lowercase));
}

#[test]
fn attributes_and_groups() {
    let mut identity: OpenIdIdentity = serde_json::from_str(
        r#"{"team_ids":["ops"],"display_name":"internal_user","email":"a@ok@b"}"#,
    )
    .unwrap();
    let mut policy = Policy {
        domains: Some(vec!["ok".to_owned()]),
        role_attribute: "display_name".to_owned(),
        access: Access::Group(Some("ops".to_owned())),
    };
    let result = ProviderResult::Custom(&identity);
    verify_group(result, &policy.access).unwrap();
    assert_eq!(extract(result, &policy, None).unwrap().user_role, None);
    assert_eq!(
        extract(result, &policy, Some("client"))
            .unwrap()
            .user_role
            .as_deref(),
        Some("internal_user")
    );
    identity.user_role = Some(UserRole::ProxyAdmin);
    let admin = ProviderResult::Custom(&identity);
    assert_eq!(
        extract(admin, &policy, Some("client"))
            .unwrap()
            .user_role
            .as_deref(),
        Some("proxy_admin")
    );
    policy.domains = Some(vec![" ok".to_owned()]);
    assert_eq!(extract(admin, &policy, None).unwrap_err().code, "401");
    mapping_is_opaque(&policy);
}

fn mapping_is_opaque(policy: &Policy) {
    let mapping =
        serde_json::from_str(r#"{"email":"no@bad","id":"id","team_ids":["ops"]}"#).unwrap();
    let plain = ProviderResult::Mapping(&mapping);
    let parsed = extract(plain, policy, Some("client")).unwrap();
    assert_eq!(parsed.user_id.as_deref(), Some(""));
    assert_eq!(parsed.user_email, None);
    let denied = verify_group(plain, &policy.access).unwrap_err();
    assert_eq!(denied.code, "403");
    assert_eq!(denied.error_type, "auth_error");
    assert_eq!(denied.param.as_deref(), Some("restricted_sso_group"));
    verify_group(plain, &Access::Admin).unwrap();
    assert_eq!(
        extract(ProviderResult::Absent, policy, None)
            .unwrap()
            .user_id,
        None
    );
}

#[tokio::test]
async fn custom_hook_contract() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("config.yaml"), "model_list: []\n").unwrap();
    fs::write(
        dir.path().join("session_values.py"),
        r#"async def custom(result):
    return {"user_id": result.id, "user_role": "internal_user"}
async def mapping(result):
    return {"user_id": result["id"]}
async def empty(result):
    return None
def sync(result):
    raise RuntimeError("sync called")
async def fail(result):
    raise RuntimeError("secret-marker")
"#,
    )
    .unwrap();
    let hooks = PythonHooks::new(Some(dir.path().join("config.yaml")));
    let identity = serde_json::from_str(r#"{"id":"alice","team_ids":[]}"#).unwrap();
    let result = ProviderResult::Custom(&identity);
    let custom = configured(&hooks, "session_values.custom").await;
    let values = custom.call(result).await.unwrap().unwrap();
    assert_eq!(values.user_id, "alice");
    assert_eq!(values.user_role.as_deref(), Some("internal_user"));
    mapping_hook(&hooks).await;
    hook_failures(&hooks, result).await;
    hooks.shutdown().await;
}

async fn mapping_hook(hooks: &PythonHooks) {
    let plain = serde_json::from_str(r#"{"id":"bob"}"#).unwrap();
    let mapping = configured(hooks, "session_values.mapping").await;
    assert_eq!(
        mapping
            .call(ProviderResult::Mapping(&plain))
            .await
            .unwrap()
            .unwrap()
            .user_id,
        "bob"
    );
}

async fn hook_failures(hooks: &PythonHooks, result: ProviderResult<'_>) {
    let empty = configured(hooks, "session_values.empty").await;
    assert!(empty.call(result).await.unwrap().is_none());
    let sync = configured(hooks, "session_values.sync").await;
    assert!(matches!(
        sync.call(result).await,
        Err(HookError::Synchronous)
    ));
    let fail = configured(hooks, "session_values.fail").await;
    let error = fail.call(result).await.unwrap_err();
    assert!(!format!("{error:?} {error}").contains("secret-marker"));
    assert_eq!(format!("{error:?}"), "the SSO hook could not run");
}

#[rstest]
#[case::id("id", Some("subject"))]
#[case::email("email", Some("Alice@Example.org"))]
#[case::first("first_name", Some("Alice"))]
#[case::last("last_name", Some("Smith"))]
#[case::display("display_name", Some("Al"))]
#[case::provider("provider", Some("okta"))]
#[case::picture("picture", Some("photo"))]
#[case::nested_claim("role", None)]
fn generic_role_attributes(#[case] name: &str, #[case] expected: Option<&str>) {
    let identity = serde_json::from_str(
        r#"{
        "id":"subject","email":"Alice@Example.org","first_name":"Alice","last_name":"Smith",
        "display_name":"Al","provider":"okta","picture":"photo","team_ids":[],
        "extra_fields":{"role":"proxy_admin"}
    }"#,
    )
    .unwrap();
    let policy = Policy {
        domains: None,
        role_attribute: name.to_owned(),
        access: Access::All,
    };
    let parsed = extract(ProviderResult::Custom(&identity), &policy, Some("client")).unwrap();
    assert_eq!(parsed.user_role.as_deref(), expected);
}

async fn configured(hooks: &PythonHooks, name: &str) -> CustomSso {
    let mut store = SettingsStore::from(Section::GeneralSettings);
    store.load_yaml(BTreeMap::from([(
        "custom_sso".to_owned(),
        JsonValue::String(name.to_owned()),
    )]));
    CustomSso::load(hooks, &store).await.unwrap().unwrap()
}

#[tokio::test]
async fn optional_custom_sso() {
    let hooks = PythonHooks::new(None);
    let mut store = SettingsStore::from(Section::GeneralSettings);
    assert!(CustomSso::load(&hooks, &store).await.unwrap().is_none());
    store.load_yaml(BTreeMap::from([(
        "custom_sso".to_owned(),
        JsonValue::Bool(true),
    )]));
    assert!(matches!(
        CustomSso::load(&hooks, &store).await,
        Err(HookError::InvalidSetting)
    ));
}

#[test]
fn malformed_email_denied() {
    let policy = Policy {
        domains: Some(vec!["ok".to_owned()]),
        role_attribute: "role".to_owned(),
        access: Access::Group(None),
    };
    let identity = serde_json::from_str(r#"{"email":"no-domain","team_ids":[]}"#).unwrap();
    let result = ProviderResult::Custom(&identity);
    assert_eq!(extract(result, &policy, None).unwrap_err().code, "401");
    assert_eq!(
        verify_group(result, &policy.access).unwrap_err().code,
        "403"
    );
}
