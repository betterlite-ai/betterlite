use betterlite_auth::auth_identity::roles::AuthMethod;

use super::support::{caller, hosted_store, row};
use crate::api::skills::wiring::lookup::{SkillLookup as _, SkillRow, skill_projection};

fn owned_row(user_id: &str) -> SkillRow {
    let mut skill = row("litellm_skill_a", Some("Use the skill."), None);
    skill.created_by = Some(user_id.to_owned());
    skill
}

#[tokio::test]
async fn lookup_store_returns_the_row_to_the_user_who_owns_it() {
    let skill = owned_row("alice");
    let store = hosted_store(vec![skill.clone()]);
    let found = store
        .fetch_skill("litellm_skill_a", &caller("alice"))
        .await
        .unwrap();
    assert_eq!(found, Some(skill));
}

#[tokio::test]
async fn lookup_store_hides_the_row_from_another_user() {
    let store = hosted_store(vec![owned_row("alice")]);
    let found = store
        .fetch_skill("litellm_skill_a", &caller("bob"))
        .await
        .unwrap();
    assert_eq!(found, None);
}

#[tokio::test]
async fn lookup_store_answers_a_missing_row_with_none() {
    let store = hosted_store(Vec::new());
    let found = store
        .fetch_skill("litellm_skill_missing", &caller("alice"))
        .await
        .unwrap();
    assert_eq!(found, None);
}

#[test]
fn lookup_projection_is_an_api_key_read_without_extra_identity() {
    let projection = skill_projection();
    assert_eq!(projection.auth_method, AuthMethod::ApiKey);
    assert_eq!(projection.issuer, None);
    assert_eq!(projection.subject_fallback, None);
    assert!(projection.scopes.is_empty());
    assert_eq!(projection.credential_ref, None);
    assert_eq!(projection.network, None);
}
