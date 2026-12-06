#![cfg(test)]

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_db::team_repository::decoder::TeamRecord;
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::{DateTime, Utc};

use crate::team_models::error::TeamModelsError;
use crate::team_models::request::TeamModelsRequest;
use crate::team_models::service::{team_model_add, team_model_delete};
use crate::team_models::store::{TeamModelStore, TeamModelStoreError};

use self::support::{FakeCache, FakeRow, FakeStore, access, caller, plain_user, proxy_admin};

mod postgres;
mod support;

fn now() -> DateTime<Utc> {
    Utc::now()
}

fn request(models: &[&str]) -> TeamModelsRequest {
    TeamModelsRequest {
        team_id: String::from("team-1"),
        models: models.iter().map(|model| String::from(*model)).collect(),
    }
}

fn strings(models: &[&str]) -> Vec<String> {
    models.iter().map(|model| String::from(*model)).collect()
}

async fn append(
    store: &FakeStore,
    cache: &FakeCache,
    caller: &TeamCaller,
    extra: &[&str],
) -> Vec<String> {
    let team = team_model_add(
        Some(store),
        Some(&access(None)),
        cache,
        caller,
        &request(extra),
        now(),
    )
    .await
    .unwrap();
    team.fields.base.models
}

#[tokio::test]
async fn database_then_target_then_scope() {
    let denied = plain_user();
    let cache = FakeCache::working();
    let absent = FakeStore::absent("team-1");
    let missing = team_model_add(
        None,
        Some(&access(None)),
        &cache,
        &denied,
        &request(&["gpt-4"]),
        now(),
    )
    .await
    .unwrap_err();
    assert!(matches!(missing, TeamModelsError::NoDatabase));
    assert_eq!(missing.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(missing.to_string(), "No db connected");

    // the target is read before the caller's scope, so a missing team is 404 even for a denied caller
    let not_found = team_model_add(
        Some(&absent),
        Some(&access(None)),
        &cache,
        &denied,
        &request(&["gpt-4"]),
        now(),
    )
    .await
    .unwrap_err();
    assert!(matches!(not_found, TeamModelsError::TeamNotFound { .. }));
    assert_eq!(not_found.status_code(), StatusCode::NOT_FOUND);
    assert_eq!(
        not_found.to_string(),
        "Team not found, passed team_id=team-1"
    );

    let present = FakeStore::with_models("team-1", Some(strings(&["existing"])));
    let forbidden = team_model_add(
        Some(&present),
        Some(&access(None)),
        &cache,
        &denied,
        &request(&["gpt-4"]),
        now(),
    )
    .await
    .unwrap_err();
    assert!(matches!(forbidden, TeamModelsError::Forbidden));
    assert_eq!(forbidden.status_code(), StatusCode::FORBIDDEN);
    assert_eq!(
        forbidden.to_string(),
        "Only proxy admin or team admin can modify team models"
    );
    assert_eq!(present.stored_models(), Some(strings(&["existing"])));
    assert!(cache.seen().is_none());
}

#[tokio::test]
async fn arbitrary_model_grants() {
    let store = FakeStore::with_models("team-1", Some(strings(&["existing"])));
    let cache = FakeCache::working();
    let stored = append(
        &store,
        &cache,
        &proxy_admin(),
        &["totally-unknown-model", "gpt-4"],
    )
    .await;
    assert_eq!(
        stored,
        strings(&["existing", "totally-unknown-model", "gpt-4"])
    );
    let seen = cache.seen().unwrap();
    assert_eq!(seen.team_id, "team-1");
    assert_eq!(seen.models, stored);
}

#[tokio::test]
async fn append_union() {
    let cache = FakeCache::working();
    let first = FakeStore::with_models("team-1", Some(strings(&["a", "b"])));
    assert_eq!(
        append(&first, &cache, &proxy_admin(), &["b", "c"]).await,
        strings(&["a", "b", "c"])
    );
    let second = FakeStore::with_models("team-1", Some(strings(&["b", "a"])));
    assert_eq!(
        append(&second, &cache, &proxy_admin(), &["a"]).await,
        strings(&["b", "a"])
    );
}

#[tokio::test]
async fn unrestricted_sentinel() {
    let cache = FakeCache::working();
    let null_empty = FakeStore::with_models("team-1", None);
    assert_eq!(
        append(&null_empty, &cache, &proxy_admin(), &[]).await,
        strings(&["all-proxy-models"])
    );
    let empty_empty = FakeStore::with_models("team-1", Some(Vec::new()));
    assert_eq!(
        append(&empty_empty, &cache, &proxy_admin(), &[]).await,
        strings(&["all-proxy-models"])
    );
    let null_grant = FakeStore::with_models("team-1", None);
    assert_eq!(
        append(&null_grant, &cache, &proxy_admin(), &["x"]).await,
        strings(&["all-proxy-models", "x"])
    );
    let empty_grant = FakeStore::with_models("team-1", Some(Vec::new()));
    assert_eq!(
        append(&empty_grant, &cache, &proxy_admin(), &["x"]).await,
        strings(&["all-proxy-models", "x"])
    );
}

#[tokio::test]
async fn admin_roles_can_modify() {
    let cache = FakeCache::working();
    let team_admin_row = FakeRow {
        models: Some(strings(&["existing"])),
        team_admin: Some(String::from("team-admin")),
        ..FakeRow::unrestricted()
    };
    let team_admin_store = FakeStore::with_row("team-1", team_admin_row);
    let team_admin = caller("team-admin", None);
    assert_eq!(
        append(&team_admin_store, &cache, &team_admin, &["gpt-4"]).await,
        strings(&["existing", "gpt-4"])
    );

    let org_admin_row = FakeRow {
        models: Some(strings(&["existing"])),
        organization_id: Some(String::from("org-1")),
        ..FakeRow::unrestricted()
    };
    let org_admin_store = FakeStore::with_row("team-1", org_admin_row);
    let org_admin = caller("org-admin", None);
    let allowed = access(Some(("org-admin", "org-1")));
    let team = team_model_add(
        Some(&org_admin_store),
        Some(&allowed),
        &cache,
        &org_admin,
        &request(&["gpt-4"]),
        now(),
    )
    .await
    .unwrap();
    assert_eq!(team.fields.base.models, strings(&["existing", "gpt-4"]));
}

#[tokio::test]
async fn cache_failure_after_write() {
    let store = FakeStore::with_models("team-1", Some(strings(&["a"])));
    let cache = FakeCache::failing();
    let error = team_model_add(
        Some(&store),
        Some(&access(None)),
        &cache,
        &proxy_admin(),
        &request(&["b"]),
        now(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, TeamModelsError::Refresh(_)));
    assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(store.stored_models(), Some(strings(&["a", "b"])));
    assert_eq!(store.touch_count(), 1_u32);
    assert!(cache.seen().is_none());

    // the delete writes its snapshot before the refresh too, and a failed refresh keeps it
    let deleted = team_model_delete(
        Some(&store),
        Some(&access(None)),
        &cache,
        &proxy_admin(),
        &request(&["a"]),
        now(),
    )
    .await
    .unwrap_err();
    assert!(matches!(deleted, TeamModelsError::Refresh(_)));
    assert_eq!(store.stored_models(), Some(strings(&["b"])));
}

#[tokio::test]
async fn delete_all_occurrences() {
    let store = FakeStore::with_models("team-1", Some(strings(&["a", "b", "a", "c"])));
    let cache = FakeCache::working();
    let team = team_model_delete(
        Some(&store),
        Some(&access(None)),
        &cache,
        &proxy_admin(),
        &request(&["a"]),
        now(),
    )
    .await
    .unwrap();
    assert_eq!(team.fields.base.models, strings(&["b", "c"]));
    assert_eq!(store.stored_models(), Some(strings(&["b", "c"])));
    let seen = cache.seen().unwrap();
    assert_eq!(seen.team_id, "team-1");
    assert_eq!(seen.models, strings(&["b", "c"]));
}

#[tokio::test]
async fn delete_last_grant() {
    let store = FakeStore::with_models("team-1", Some(strings(&["a"])));
    let cache = FakeCache::working();
    let team = team_model_delete(
        Some(&store),
        Some(&access(None)),
        &cache,
        &proxy_admin(),
        &request(&["a"]),
        now(),
    )
    .await
    .unwrap();
    assert!(team.fields.base.models.is_empty());
    assert_eq!(store.stored_models(), Some(Vec::new()));
    // the emptied list means unrestricted again, so the next append starts from the sentinel
    assert_eq!(
        append(&store, &cache, &proxy_admin(), &["x"]).await,
        strings(&["all-proxy-models", "x"])
    );
}

#[tokio::test]
async fn delete_preserves_remaining_order_and_duplicates() {
    let store = FakeStore::with_models("team-1", Some(strings(&["b", "a", "b", "c"])));
    let cache = FakeCache::working();
    let team = team_model_delete(
        Some(&store),
        Some(&access(None)),
        &cache,
        &proxy_admin(),
        &request(&["a"]),
        now(),
    )
    .await
    .unwrap();
    assert_eq!(team.fields.base.models, strings(&["b", "b", "c"]));
}

#[tokio::test]
async fn missing_team_on_delete_is_not_found() {
    let cache = FakeCache::working();
    let error = team_model_delete(
        Some(&FakeStore::absent("team-1")),
        Some(&access(None)),
        &cache,
        &proxy_admin(),
        &request(&["a"]),
        now(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, TeamModelsError::TeamNotFound { .. }));
}

#[tokio::test]
async fn access_lookup_without_a_lookup_is_internal() {
    let store = FakeStore::with_models("team-1", Some(strings(&["a"])));
    let cache = FakeCache::working();
    let error = team_model_add(
        Some(&store),
        None,
        &cache,
        &proxy_admin(),
        &request(&["b"]),
        now(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, TeamModelsError::AccessLookup));
}

#[test]
fn declared_failures_keep_their_status() {
    assert_eq!(
        TeamModelsError::NoDatabase.status_code(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        TeamModelsError::TeamNotFound {
            team_id: String::from("team-1"),
        }
        .status_code(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        TeamModelsError::Forbidden.status_code(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        TeamModelsError::AccessLookup.status_code(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[test]
fn detail_names_only_the_declared_failures() {
    assert_eq!(
        TeamModelsError::NoDatabase.detail().as_deref(),
        Some("No db connected")
    );
    assert_eq!(
        TeamModelsError::Forbidden.detail().as_deref(),
        Some("Only proxy admin or team admin can modify team models")
    );
    assert_eq!(
        TeamModelsError::TeamNotFound {
            team_id: String::from("team-1"),
        }
        .detail()
        .as_deref(),
        Some("Team not found, passed team_id=team-1")
    );
    assert!(TeamModelsError::AccessLookup.detail().is_none());
}

struct NoWrite<'a> {
    inner: &'a FakeStore,
}

#[async_trait]
impl TeamModelStore for NoWrite<'_> {
    async fn find_team(&self, team_id: &str) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        self.inner.find_team(team_id).await
    }

    async fn append_models(
        &self,
        team_id: &str,
        models: &[String],
    ) -> Result<(), TeamModelStoreError> {
        self.inner.append_models(team_id, models).await
    }

    async fn write_updated_at(
        &self,
        team_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        self.inner.write_updated_at(team_id, now).await
    }

    async fn write_models(
        &self,
        _team_id: &str,
        _models: &[String],
        _now: DateTime<Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        Ok(None)
    }
}

#[tokio::test]
async fn a_missing_delete_write_is_not_found() {
    let store = FakeStore::with_models("team-1", Some(strings(&["a"])));
    let cache = FakeCache::working();
    let error = team_model_delete(
        Some(&NoWrite { inner: &store }),
        Some(&access(None)),
        &cache,
        &proxy_admin(),
        &request(&["a"]),
        now(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, TeamModelsError::TeamNotFound { .. }));
    assert!(
        cache.seen().is_none(),
        "a failed write never reaches the cache"
    );
}
