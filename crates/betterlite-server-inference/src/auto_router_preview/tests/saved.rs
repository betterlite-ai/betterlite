#![cfg(test)]
use super::catalog::{ROUTER, lookup};
use super::{Error, rstest};
const VALID: &str = r#"{"id":"id","team_id":"t","team_public_model_name":"allowed"}"#;
const FOREIGN: &str = r#"{"id":"id","team_id":"b","team_public_model_name":"allowed"}"#;
const ADMIN: &str = r#"{"user_role":"proxy_admin"}"#;
const USER: &str = r#"{"user_role":"internal_user","models":["allowed"]}"#;
const CONFIG: &str = r#"{"tiers":{"SIMPLE":"saved"}}"#;

#[rstest]
#[case::inline(None, VALID, ROUTER, USER, 200)]
#[case::public_name(Some("id"), VALID, ROUTER, USER, 200)]
#[case::missing(Some("other"), VALID, ROUTER, ADMIN, 404)]
#[case::blocked(Some("id"), r#"{"id":"id","blocked":true}"#, ROUTER, ADMIN, 404)]
#[case::foreign(Some("id"), FOREIGN, ROUTER, USER, 403)]
#[case::proxy(Some("id"), FOREIGN, ROUTER, ADMIN, 200)]
#[case::denied(Some("id"), r#"{"id":"id","team_id":"t"}"#, ROUTER, USER, 403)]
#[case::no_config(Some("generated-id"), VALID, ROUTER, ADMIN, 400)]
#[case::wrong_kind(Some("id"), VALID, "openai/gpt-4o", USER, 400)]
#[tokio::test]
async fn auto_router_preview_boundaries(
    #[case] id: Option<&str>,
    #[case] info: &str,
    #[case] model: &str,
    #[case] actor: &str,
    #[case] status: u16,
) {
    let (result, router, fallback, settings) = lookup(id, info, model, actor).await;
    if let Err(refusal) = result {
        if let Error::Invalid(error) = refusal {
            assert_eq!(error.rejection().status.as_u16(), status);
        } else {
            let expected = matches!(
                (refusal, status),
                (Error::Foreign, 403) | (Error::WrongKind, 400)
            );
            assert!(expected);
        }
        return;
    }
    assert_eq!(status, 200);
    let (name, default, config) = if id.is_some() {
        ("stored", "backup", CONFIG)
    } else {
        ("draft", "new", "{}")
    };
    assert_eq!(router, name);
    assert_eq!(fallback.as_deref(), Some(default));
    assert_eq!(settings, config);
}
