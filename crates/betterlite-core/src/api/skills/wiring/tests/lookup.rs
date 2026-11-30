use betterlite_auth::auth_identity::records::CredentialRef;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::resolved_key::credential::safe_hash_api_key;

use super::support::{caller, hosted_store, key_only, row};
use crate::api::skills::wiring::lookup::{SkillLookup as _, SkillRow, skill_projection};

fn owned_row(user_id: &str) -> SkillRow {
    let mut skill = row("litellm_skill_a", Some("Use the skill."), None);
    skill.created_by = Some(user_id.to_owned());
    skill
}

// the scope get_primary_owner_scope stamps for a key with no user, team or org
fn key_owned_row(api_key: &str) -> SkillRow {
    let token = safe_hash_api_key(api_key);
    let mut skill = row("litellm_skill_a", Some("Use the skill."), None);
    skill.created_by = Some(format!("key:{token}"));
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
async fn lookup_store_returns_a_key_owned_row_to_that_key() {
    let skill = key_owned_row("sk-key-only");
    let store = hosted_store(vec![skill.clone()]);
    let found = store
        .fetch_skill("litellm_skill_a", &key_only("sk-key-only"))
        .await
        .unwrap();
    assert_eq!(found, Some(skill));
}

#[tokio::test]
async fn lookup_store_hides_a_key_owned_row_from_another_key() {
    let store = hosted_store(vec![key_owned_row("sk-key-only")]);
    let found = store
        .fetch_skill("litellm_skill_a", &key_only("sk-key-other"))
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
fn lookup_projection_is_an_api_key_read_carrying_the_stored_token() {
    let projection = skill_projection(&key_only("sk-key-only"));
    assert_eq!(projection.auth_method, AuthMethod::ApiKey);
    assert_eq!(projection.issuer, None);
    assert_eq!(projection.subject_fallback, None);
    assert!(projection.scopes.is_empty());
    assert_eq!(
        projection.credential_ref,
        Some(CredentialRef {
            key_id: None,
            token_id: Some(safe_hash_api_key("sk-key-only")),
        })
    );
    assert_eq!(projection.network, None);
}
