#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "the database scenario seeds one database and reads every relation in it"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_analytics::daily_metrics::{DailySpendMetadata, DailySpendPage};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use chrono::{DateTime, FixedOffset};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::organization_activity::DailyActivityFailure;
use crate::tag_reads::decode::{decode_tag_list_query, decode_tag_query};
use crate::tag_reads::error::TagReadError;
use crate::tag_reads::ports::{TagDailyActivity, TagDailyActivityRequest, TagReadStore};
use crate::tag_reads::postgres::PostgresTagReadStore;
use crate::tag_reads::records::{
    DYNAMIC_TAG_DESCRIPTION, DynamicTagGroup, StoredTagRow, TagListEntry,
};
use crate::tag_reads::scope::{
    TagApiKeyFilter, TagReadCaller, daily_api_key_filter, tag_list_scope,
};
use crate::tag_reads::service::{info_tags, list_tags, tag_daily_activity};

#[derive(Default)]
struct FakeTagStore {
    tokens: BTreeMap<String, Vec<String>>,
    stored: Vec<StoredTagRow>,
    groups: Vec<DynamicTagGroup>,
    stored_filters: Mutex<Vec<Option<Vec<String>>>>,
    group_filters: Mutex<Vec<Option<Vec<String>>>>,
}

#[async_trait]
impl TagReadStore for FakeTagStore {
    async fn user_tokens(&self, user_id: &str) -> Result<Vec<String>, TagReadError> {
        Ok(self.tokens.get(user_id).cloned().unwrap_or_default())
    }

    async fn stored_tags(
        &self,
        names: Option<&[String]>,
    ) -> Result<Vec<StoredTagRow>, TagReadError> {
        self.stored_filters
            .lock()
            .unwrap()
            .push(names.map(<[String]>::to_vec));
        let rows = names.map_or_else(
            || self.stored.clone(),
            |wanted| {
                self.stored
                    .iter()
                    .filter(|row| wanted.contains(&row.tag_name))
                    .cloned()
                    .collect()
            },
        );
        Ok(rows)
    }

    async fn dynamic_tag_groups(
        &self,
        api_keys: Option<&[String]>,
        _start_date: Option<&str>,
        _end_date: Option<&str>,
    ) -> Result<Vec<DynamicTagGroup>, TagReadError> {
        self.group_filters
            .lock()
            .unwrap()
            .push(api_keys.map(<[String]>::to_vec));
        Ok(self.groups.clone())
    }
}

#[derive(Default)]
struct FakeActivity {
    failure: Mutex<Option<DailyActivityFailure>>,
    requests: Mutex<Vec<TagDailyActivityRequest>>,
}

#[async_trait]
impl TagDailyActivity for FakeActivity {
    async fn daily_activity(
        &self,
        request: TagDailyActivityRequest,
    ) -> Result<DailySpendPage, DailyActivityFailure> {
        let failure = self.failure.lock().unwrap().take();
        if let Some(error) = failure {
            return Err(error);
        }
        self.requests.lock().unwrap().push(request);
        Ok(empty_page())
    }
}

fn empty_page() -> DailySpendPage {
    DailySpendPage {
        results: Vec::new(),
        metadata: DailySpendMetadata::default(),
    }
}

fn timestamp(text: &str) -> Timestamp {
    Timestamp::Aware(DateTime::<FixedOffset>::parse_from_rfc3339(text).unwrap())
}

fn stored_row(name: &str) -> StoredTagRow {
    StoredTagRow {
        tag_name: String::from(name),
        description: Some(String::from("daily reports")),
        models: None,
        model_info: None,
        created_at: timestamp("2026-01-02T03:04:05Z"),
        updated_at: timestamp("2026-01-03T04:05:06Z"),
        created_by: Some(String::from("admin")),
        litellm_budget_table: None,
    }
}

fn dynamic_group(name: &str) -> DynamicTagGroup {
    DynamicTagGroup {
        tag: String::from(name),
        created_at: Some(timestamp("2026-01-05T00:00:00Z")),
        updated_at: Some(timestamp("2026-01-06T00:00:00Z")),
    }
}

// The kind, name and created_at of each listed entry, the parts the ordering tests read.
fn listed(entries: &[TagListEntry]) -> Vec<(&str, &str, Option<&str>)> {
    entries
        .iter()
        .map(|entry| match entry {
            TagListEntry::Stored(stored) => (
                "stored",
                stored.name.as_str(),
                Some(stored.created_at.as_str()),
            ),
            TagListEntry::Dynamic(dynamic) => (
                "dynamic",
                dynamic.name.as_str(),
                dynamic.created_at.as_deref(),
            ),
        })
        .collect()
}

fn internal_caller() -> TagReadCaller {
    TagReadCaller {
        user_id: Some(String::from("user-1")),
        current_api_key_hash: Some(String::from("sk-current")),
        user_role: Some(UserRole::InternalUser),
        admin_view: false,
    }
}

fn admin_caller() -> TagReadCaller {
    TagReadCaller {
        user_id: Some(String::from("admin-1")),
        current_api_key_hash: Some(String::from("sk-admin")),
        user_role: Some(UserRole::ProxyAdmin),
        admin_view: true,
    }
}

fn store_with_owned_key() -> FakeTagStore {
    let mut store = FakeTagStore::default();
    store.tokens.insert(
        String::from("user-1"),
        vec![String::from("sk-owned"), String::from("sk-current")],
    );
    store
}

#[test]
fn decode_applies_the_page_defaults_and_reports_a_non_integer() {
    let defaults = decode_tag_query(b"").unwrap();
    assert_eq!(defaults.page, 1);
    assert_eq!(defaults.page_size, 10);
    assert_eq!(defaults.tags, None);

    let issues = decode_tag_query(b"page=first").unwrap_err();
    assert_eq!(issues.0.len(), 1);
    assert_eq!(issues.0[0].kind, "int_parsing");
    assert_eq!(issues.0[0].loc, ["query", "page"]);
}

#[test]
fn decode_keeps_the_last_value_of_a_repeated_parameter() {
    let query = decode_tag_query(b"page=1&page=2&tags=alpha&tags=beta").unwrap();
    assert_eq!(query.page, 2);
    assert_eq!(query.tags, Some(String::from("beta")));

    let list = decode_tag_list_query(b"start_date=2026-01-01&start_date=2026-02-02");
    assert_eq!(list.start_date, Some(String::from("2026-02-02")));
}

#[test]
fn decode_reads_signed_and_fractional_integers_like_pydantic() {
    let signed = decode_tag_query(b"page=-2&page_size=%2B3").unwrap();
    assert_eq!(signed.page, -2);
    assert_eq!(signed.page_size, 3);

    let zero_fraction = decode_tag_query(b"page=4.0").unwrap();
    assert_eq!(zero_fraction.page, 4);

    let underscored = decode_tag_query(b"page=1_0").unwrap();
    assert_eq!(underscored.page, 10);

    let real_fraction = decode_tag_query(b"page=1.5").unwrap_err();
    assert_eq!(real_fraction.0[0].kind, "int_parsing");
    let mixed_fraction = decode_tag_query(b"page=1.50").unwrap_err();
    assert_eq!(mixed_fraction.0[0].kind, "int_parsing");
    let empty_fraction = decode_tag_query(b"page=4.").unwrap_err();
    assert_eq!(empty_fraction.0[0].kind, "int_parsing");
    let trailing_underscore = decode_tag_query(b"page=1_").unwrap_err();
    assert_eq!(trailing_underscore.0[0].kind, "int_parsing");
    let leading_underscore = decode_tag_query(b"page=_1").unwrap_err();
    assert_eq!(leading_underscore.0[0].kind, "int_parsing");
}

#[test]
fn decode_ignores_the_parameters_the_tag_list_route_does_not_declare() {
    let list = decode_tag_list_query(b"model=gpt&page=7");
    assert_eq!(list.start_date, None);
    assert_eq!(list.end_date, None);
}

#[tokio::test]
async fn info_answers_a_name_keyed_map_and_parses_json_model_info() {
    let mut store = FakeTagStore::default();
    let mut row = stored_row("team-alpha");
    row.model_info = Some(JsonData::String(String::from(r#"{"team": "sales"}"#)));
    store.stored.push(row);

    let tags = info_tags(&store, vec![String::from("team-alpha")])
        .await
        .unwrap();
    let entry = &tags["team-alpha"];
    let mut expected = BTreeMap::new();
    expected.insert(
        String::from("team"),
        JsonData::String(String::from("sales")),
    );
    assert_eq!(entry.model_info, JsonData::Object(expected));
}

#[tokio::test]
async fn info_reads_a_falsy_model_info_as_given_and_fails_a_bad_string() {
    let mut store = FakeTagStore::default();
    let mut row = stored_row("team-alpha");
    row.model_info = Some(JsonData::Bool(false));
    store.stored.push(row);
    let tags = info_tags(&store, vec![String::from("team-alpha")])
        .await
        .unwrap();
    assert_eq!(tags["team-alpha"].model_info, JsonData::Bool(false));

    let mut broken = FakeTagStore::default();
    let mut broken_row = stored_row("team-alpha");
    broken_row.model_info = Some(JsonData::String(String::new()));
    broken.stored.push(broken_row);
    let error = info_tags(&broken, vec![String::from("team-alpha")])
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn info_reports_every_missing_name_inside_its_catch_blocks_500() {
    let mut store = FakeTagStore::default();
    store.stored.push(stored_row("team-alpha"));

    let error = info_tags(
        &store,
        vec![
            String::from("team-alpha"),
            String::from("absent"),
            String::from("other"),
        ],
    )
    .await
    .unwrap_err();
    assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error.to_string(),
        "404: Tags not found: ['absent', 'other']"
    );
}

#[tokio::test]
async fn info_carries_the_linked_budget_record_with_zulu_dates() {
    let mut store = FakeTagStore::default();
    store.stored.push(budgeted_row());

    let tags = info_tags(&store, vec![String::from("budgeted")])
        .await
        .unwrap();
    let text = serde_json::to_string(&tags["budgeted"]).unwrap();
    assert!(text.contains(r#""budget_id":"budget-1""#));
    assert!(text.contains(r#""max_budget":10.5"#));
    assert!(text.contains(r#""created_at":"2025-12-01T00:00:00Z""#));
    assert!(text.contains(r#""updated_at":"2025-12-01T00:00:00.500000Z""#));
    assert!(text.contains(r#""budget_reset_at":"2025-11-01T00:00:00Z""#));
    assert!(text.contains(r#""temp_budget_expiry":"2025-11-02T00:00:00Z""#));
}

// to_jsonb writes the linked budget's times as plain text; the response carries them the way pydantic does.
fn budgeted_row() -> StoredTagRow {
    let text = r#"{"tag_name": "budgeted", "created_at": "2026-01-02T03:04:05Z", "updated_at": "2026-01-03T04:05:06Z", "litellm_budget_table": {"budget_id": "budget-1", "max_budget": 10.5, "budget_reset_at": "2025-11-01T00:00:00+00:00", "temp_budget_expiry": "2025-11-02T00:00:00", "created_at": "2025-12-01T00:00:00", "created_by": "admin", "updated_at": "2025-12-01T00:00:00.5", "updated_by": "admin"}}"#;
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn info_answers_500_when_a_stored_budget_time_is_unreadable() {
    let mut store = FakeTagStore::default();
    let text = r#"{"tag_name": "budgeted", "created_at": "2026-01-02T03:04:05Z", "updated_at": "2026-01-03T04:05:06Z", "litellm_budget_table": {"budget_id": "budget-1", "created_at": "soon", "created_by": "admin", "updated_at": "2025-12-01T00:00:00", "updated_by": "admin"}}"#;
    store.stored.push(serde_json::from_str(text).unwrap());

    let error = info_tags(&store, vec![String::from("budgeted")])
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        error
            .to_string()
            .starts_with("the stored time soon is not readable")
    );
}

#[tokio::test]
async fn errors_answer_their_status_and_envelope() {
    let plain = TagReadError::BadRequest {
        message: String::from("bad request"),
    }
    .into_response();
    assert_eq!(plain.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        &*to_bytes(plain.into_body(), usize::MAX).await.unwrap(),
        br#"{"detail":"bad request"}"#
    );
    let nested = TagReadError::ActivityFailed {
        message: String::from("failed"),
    }
    .into_response();
    assert_eq!(nested.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        &*to_bytes(nested.into_body(), usize::MAX).await.unwrap(),
        br#"{"detail":{"error":"failed"}}"#
    );
}

#[tokio::test]
async fn list_answers_stored_rows_then_the_dynamic_tags() {
    let mut store = FakeTagStore::default();
    store.stored.push(stored_row("team-alpha"));
    store.groups.push(dynamic_group("team-beta"));

    let entries = list_tags(&store, &admin_caller(), decode_tag_list_query(b""))
        .await
        .unwrap();
    assert_eq!(
        listed(&entries),
        vec![
            ("stored", "team-alpha", Some("2026-01-02T03:04:05+00:00")),
            ("dynamic", "team-beta", Some("2026-01-05T00:00:00.000Z")),
        ]
    );
    assert_eq!(*store.group_filters.lock().unwrap(), vec![None]);
    assert_eq!(*store.stored_filters.lock().unwrap(), vec![None]);
}

// The early empty answer belongs to a scoped caller with no spend rows; an unscoped caller still reads the stored table.
#[tokio::test]
async fn list_answers_stored_rows_when_no_dynamic_tag_exists() {
    let mut store = FakeTagStore::default();
    store.stored.push(stored_row("team-alpha"));

    let entries = list_tags(&store, &admin_caller(), decode_tag_list_query(b""))
        .await
        .unwrap();
    assert_eq!(
        listed(&entries),
        vec![("stored", "team-alpha", Some("2026-01-02T03:04:05+00:00"))]
    );
    assert_eq!(*store.stored_filters.lock().unwrap(), vec![None]);
}

#[tokio::test]
async fn dynamic_entries_carry_the_pinned_description_and_no_models() {
    let mut store = FakeTagStore::default();
    store.groups.push(dynamic_group("team-beta"));

    let entries = list_tags(&store, &admin_caller(), decode_tag_list_query(b""))
        .await
        .unwrap();
    let [TagListEntry::Dynamic(entry)] = entries.as_slice() else {
        panic!("one dynamic entry");
    };
    assert_eq!(entry.description, DYNAMIC_TAG_DESCRIPTION);
    assert_eq!(entry.models, None);
    assert_eq!(
        entry.updated_at.as_deref(),
        Some("2026-01-06T00:00:00.000Z")
    );
}

#[tokio::test]
async fn list_skips_a_dynamic_tag_a_stored_row_already_names() {
    let mut store = FakeTagStore::default();
    store.stored.push(stored_row("team-alpha"));
    store.groups.push(dynamic_group("team-alpha"));

    let entries = list_tags(&store, &admin_caller(), decode_tag_list_query(b""))
        .await
        .unwrap();
    assert_eq!(
        listed(&entries),
        vec![("stored", "team-alpha", Some("2026-01-02T03:04:05+00:00"))]
    );
}

#[tokio::test]
async fn list_keeps_a_dynamic_tag_whose_name_is_empty() {
    let mut store = FakeTagStore::default();
    store.groups.push(DynamicTagGroup {
        tag: String::new(),
        created_at: Some(timestamp("2026-01-05T00:00:00Z")),
        updated_at: Some(timestamp("2026-01-06T00:00:00Z")),
    });

    let entries = list_tags(&store, &admin_caller(), decode_tag_list_query(b""))
        .await
        .unwrap();
    assert_eq!(
        listed(&entries),
        vec![("dynamic", "", Some("2026-01-05T00:00:00.000Z"))]
    );
}

#[tokio::test]
async fn list_narrows_both_reads_to_the_internal_users_keys() {
    let mut store = store_with_owned_key();
    store.groups.push(dynamic_group("team-beta"));

    let entries = list_tags(&store, &internal_caller(), decode_tag_list_query(b""))
        .await
        .unwrap();
    assert_eq!(
        listed(&entries),
        vec![("dynamic", "team-beta", Some("2026-01-05T00:00:00.000Z"))]
    );
    assert_eq!(
        *store.group_filters.lock().unwrap(),
        vec![Some(vec![
            String::from("sk-current"),
            String::from("sk-owned")
        ])]
    );
    assert_eq!(
        *store.stored_filters.lock().unwrap(),
        vec![Some(vec![String::from("team-beta")])]
    );
}

#[tokio::test]
async fn list_skips_the_stored_lookup_when_a_scoped_caller_has_no_dynamic_tags() {
    let mut store = store_with_owned_key();
    store.stored.push(stored_row("team-alpha"));

    let entries = list_tags(&store, &internal_caller(), decode_tag_list_query(b""))
        .await
        .unwrap();
    assert!(entries.is_empty());
    assert!(store.stored_filters.lock().unwrap().is_empty());
}

#[tokio::test]
async fn list_rejects_a_lone_date_in_either_direction() {
    let store = FakeTagStore::default();
    let start_only = decode_tag_list_query(b"start_date=2026-01-01");
    let start_error = list_tags(&store, &admin_caller(), start_only)
        .await
        .unwrap_err();
    assert_eq!(start_error.status_code(), StatusCode::BAD_REQUEST);
    assert_eq!(
        start_error.to_string(),
        "start_date and end_date must be provided together"
    );

    let end_only = decode_tag_list_query(b"end_date=2026-01-01");
    let end_error = list_tags(&store, &admin_caller(), end_only)
        .await
        .unwrap_err();
    assert_eq!(
        end_error.to_string(),
        "start_date and end_date must be provided together"
    );
}

#[tokio::test]
async fn list_rejects_a_reversed_range_and_a_malformed_date() {
    let store = FakeTagStore::default();
    let reversed = decode_tag_list_query(b"start_date=2026-02-02&end_date=2026-01-01");
    let reversed_error = list_tags(&store, &admin_caller(), reversed)
        .await
        .unwrap_err();
    assert_eq!(reversed_error.status_code(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reversed_error.to_string(),
        "start_date must be on or before end_date"
    );

    let malformed = decode_tag_list_query(b"start_date=01/02/2026&end_date=01/02/2026");
    let malformed_error = list_tags(&store, &admin_caller(), malformed)
        .await
        .unwrap_err();
    assert!(malformed_error.to_string().contains("Invalid date format"));

    let short_year = decode_tag_list_query(b"start_date=999-01-01&end_date=999-01-02");
    let short_year_error = list_tags(&store, &admin_caller(), short_year)
        .await
        .unwrap_err();
    assert!(short_year_error.to_string().contains("Invalid date format"));
}

#[tokio::test]
async fn list_accepts_an_equal_range() {
    let store = FakeTagStore::default();
    let same_day = decode_tag_list_query(b"start_date=2026-01-01&end_date=2026-01-01");
    let entries = list_tags(&store, &admin_caller(), same_day).await.unwrap();
    assert!(entries.is_empty());
}

#[tokio::test]
async fn list_accepts_a_leap_day_and_single_digit_parts() {
    let leap_day = decode_tag_list_query(b"start_date=2024-02-29&end_date=2024-02-29");
    let leap_entries = list_tags(&FakeTagStore::default(), &admin_caller(), leap_day)
        .await
        .unwrap();
    assert!(leap_entries.is_empty());
    let short_parts = decode_tag_list_query(b"start_date=2026-1-2&end_date=2026-1-2");
    let short_entries = list_tags(&FakeTagStore::default(), &admin_caller(), short_parts)
        .await
        .unwrap();
    assert!(short_entries.is_empty());
}

#[rstest]
#[case::year_zero("0000-01-01", "0000-01-01")]
#[case::signed_month("2026-%2B1-01", "2026-01-01")]
#[case::three_digit_day("2026-01-001", "2026-01-01")]
#[tokio::test]
async fn list_rejects_the_dates_python_would_not_parse(#[case] start: &str, #[case] end: &str) {
    let query = format!("start_date={start}&end_date={end}");
    let error = list_tags(
        &FakeTagStore::default(),
        &admin_caller(),
        decode_tag_list_query(query.as_bytes()),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("Invalid date format"));
}

// CPython's %d takes a leading space; the documented YYYY-MM-DD form gives only digits, so betterlite rejects it.
#[tokio::test]
async fn list_rejects_a_day_with_a_leading_space() {
    let query = decode_tag_list_query(b"start_date=2026-01-%205&end_date=2026-01-01");
    let error = list_tags(&FakeTagStore::default(), &admin_caller(), query)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Invalid date format"));
}

#[rstest]
#[case(None, false, false)]
#[case(Some(UserRole::ProxyAdmin), false, false)]
#[case(Some(UserRole::OrgAdmin), false, false)]
#[case(Some(UserRole::InternalUser), true, false)]
#[case(Some(UserRole::InternalUser), false, true)]
#[case(Some(UserRole::InternalUserViewer), false, true)]
#[tokio::test]
async fn only_an_internal_role_without_admin_view_is_scoped(
    #[case] role: Option<UserRole>,
    #[case] admin_view: bool,
    #[case] scoped: bool,
) {
    let store = store_with_owned_key();
    let caller = TagReadCaller {
        user_id: Some(String::from("user-1")),
        current_api_key_hash: Some(String::from("sk-current")),
        user_role: role,
        admin_view,
    };
    let scope = tag_list_scope(&store, &caller).await.unwrap();
    assert_eq!(scope.is_some(), scoped);
}

#[tokio::test]
async fn internal_scope_is_the_current_key_and_the_owned_tokens_sorted_and_deduplicated() {
    let store = store_with_owned_key();
    let scope = tag_list_scope(&store, &internal_caller()).await.unwrap();
    assert_eq!(
        scope,
        Some(vec![String::from("sk-current"), String::from("sk-owned")])
    );
}

#[tokio::test]
async fn internal_scope_drops_an_empty_current_key() {
    let store = store_with_owned_key();
    let caller = TagReadCaller {
        current_api_key_hash: Some(String::new()),
        ..internal_caller()
    };
    let scope = tag_list_scope(&store, &caller).await.unwrap();
    assert_eq!(
        scope,
        Some(vec![String::from("sk-current"), String::from("sk-owned")])
    );
}

#[tokio::test]
async fn internal_scope_without_a_user_id_keeps_only_the_current_key() {
    let store = FakeTagStore::default();
    let caller = TagReadCaller {
        user_id: None,
        ..internal_caller()
    };
    let scope = tag_list_scope(&store, &caller).await.unwrap();
    assert_eq!(scope, Some(vec![String::from("sk-current")]));
}

#[tokio::test]
async fn daily_filter_honours_only_the_keys_an_internal_user_owns() {
    let store = store_with_owned_key();
    let caller = internal_caller();
    let owned = daily_api_key_filter(&store, &caller, Some("sk-owned"))
        .await
        .unwrap();
    assert_eq!(
        owned,
        TagApiKeyFilter::Requested(Some(String::from("sk-owned")))
    );

    let foreign = daily_api_key_filter(&store, &caller, Some("sk-foreign"))
        .await
        .unwrap();
    assert_eq!(foreign, TagApiKeyFilter::Keys(Vec::new()));

    let unscoped = daily_api_key_filter(&store, &admin_caller(), Some("sk-foreign"))
        .await
        .unwrap();
    assert_eq!(
        unscoped,
        TagApiKeyFilter::Requested(Some(String::from("sk-foreign")))
    );
}

#[tokio::test]
async fn daily_denies_every_row_before_querying_when_the_filter_is_empty() {
    let store = store_with_owned_key();
    let activity = FakeActivity::default();
    let query = decode_tag_query(b"api_key=sk-foreign").unwrap();
    let page = tag_daily_activity(&store, &internal_caller(), query, &activity)
        .await
        .unwrap();
    assert_eq!(page, empty_page());
    assert!(activity.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn daily_passes_the_split_tags_and_the_requested_page() {
    let store = store_with_owned_key();
    let activity = FakeActivity::default();
    let query =
        decode_tag_query(b"tags=alpha,beta,&page=2&page_size=5&api_key=sk-current").unwrap();
    let _page = tag_daily_activity(&store, &internal_caller(), query, &activity)
        .await
        .unwrap();
    let request = activity.requests.lock().unwrap()[0].clone();
    assert_eq!(
        request.tags,
        Some(vec![
            String::from("alpha"),
            String::from("beta"),
            String::new()
        ])
    );
    assert_eq!(
        request.api_key,
        TagApiKeyFilter::Requested(Some(String::from("sk-current")))
    );
    assert_eq!(request.page, 2);
    assert_eq!(request.page_size, 5);
}

#[tokio::test]
async fn daily_reports_the_activity_ports_date_range_failure_as_a_400() {
    let store = store_with_owned_key();
    let activity = FakeActivity {
        failure: Mutex::new(Some(DailyActivityFailure::InvalidDate {
            reason: String::from("start_date and end_date must be valid YYYY-MM-DD dates"),
        })),
        requests: Mutex::new(Vec::new()),
    };
    let query = decode_tag_query(b"").unwrap();
    let error = tag_daily_activity(&store, &internal_caller(), query, &activity)
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
    assert_eq!(
        error.to_string(),
        "start_date and end_date must be valid YYYY-MM-DD dates"
    );
}

#[rstest]
fn replays_the_tag_query_corpus(#[files("fuzz/corpus/tag_query/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    drop(decode_tag_query(&bytes));
}

const TAG_READ_SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_VerificationToken" (
    token TEXT PRIMARY KEY,
    user_id TEXT
);
CREATE TABLE "LiteLLM_BudgetTable" (
    budget_id TEXT PRIMARY KEY,
    created_at TIMESTAMP(3) NOT NULL DEFAULT '2025-12-01 00:00:00',
    created_by TEXT NOT NULL DEFAULT 'admin',
    updated_at TIMESTAMP(3) NOT NULL DEFAULT '2025-12-01 00:00:00',
    updated_by TEXT NOT NULL DEFAULT 'admin'
);
CREATE TABLE "LiteLLM_TagTable" (
    tag_name TEXT PRIMARY KEY,
    description TEXT,
    models TEXT[],
    model_info JSONB,
    created_at TIMESTAMP(3) NOT NULL,
    updated_at TIMESTAMP(3) NOT NULL,
    created_by TEXT,
    budget_id TEXT
);
CREATE TABLE "LiteLLM_DailyTagSpend" (
    tag TEXT,
    api_key TEXT,
    date TEXT,
    created_at TIMESTAMP(3),
    updated_at TIMESTAMP(3)
);
"#;

const TAG_READ_SEED: &str = r#"
INSERT INTO "LiteLLM_VerificationToken" (token, user_id) VALUES
    ('sk-a', 'user-1'),
    ('sk-b', 'user-1'),
    ('', 'user-1'),
    ('sk-c', 'user-2');
INSERT INTO "LiteLLM_BudgetTable" (budget_id) VALUES ('budget-1');
INSERT INTO "LiteLLM_TagTable" (tag_name, description, created_at, updated_at, created_by, budget_id) VALUES
    ('team-alpha', 'alpha', '2026-01-02 03:04:05', '2026-01-03 04:05:06', 'admin', 'budget-1'),
    ('team-beta', 'beta', '2026-01-02 03:04:05', '2026-01-03 04:05:06', 'admin', NULL);
INSERT INTO "LiteLLM_DailyTagSpend" (tag, api_key, date, created_at, updated_at) VALUES
    ('team-alpha', 'sk-a', '2026-01-01', '2026-01-05 00:00:00', '2026-01-06 00:00:00'),
    ('team-beta', 'sk-b', '2026-01-02', '2026-01-07 00:00:00', '2026-01-08 00:00:00'),
    ('team-gamma', 'sk-b', '2026-01-03', '2026-01-09 00:00:00', '2026-01-10 00:00:00'),
    (NULL, 'sk-b', '2026-01-04', '2026-01-09 00:00:00', '2026-01-10 00:00:00');
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[tokio::test]
async fn postgres_store_reads_the_tag_relations() {
    let url = Environment::parse_from(["tag-read-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(
        url.as_ref(),
        vec![String::from(TAG_READ_SCHEMA)],
    )
    .resolve()
    .await
    .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    {
        let client = pool.get().await.unwrap();
        client.batch_execute(TAG_READ_SEED).await.unwrap();
    };
    let store = PostgresTagReadStore {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
    };
    let mut tokens = store.user_tokens("user-1").await.unwrap();
    tokens.sort();
    assert_eq!(tokens, vec![String::from("sk-a"), String::from("sk-b")]);

    let all_tags = store.stored_tags(None).await.unwrap();
    assert_eq!(all_tags.len(), 2);
    let budget = all_tags
        .iter()
        .find(|row| row.tag_name == "team-alpha")
        .unwrap()
        .litellm_budget_table
        .as_ref()
        .unwrap();
    assert_eq!(budget.budget_id.as_deref(), Some("budget-1"));
    let only_beta = store
        .stored_tags(Some(&[String::from("team-beta")]))
        .await
        .unwrap();
    assert_eq!(only_beta.len(), 1);
    assert_eq!(only_beta[0].tag_name, "team-beta");
    assert!(only_beta[0].litellm_budget_table.is_none());

    let groups = store.dynamic_tag_groups(None, None, None).await.unwrap();
    let mut names: Vec<&str> = groups.iter().map(|group| group.tag.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, vec!["team-alpha", "team-beta", "team-gamma"]);
    let first = groups
        .iter()
        .find(|group| group.tag == "team-alpha")
        .unwrap();
    assert!(first.created_at.is_some());
    assert!(first.updated_at.is_some());

    let owned = [String::from("sk-b")];
    let scoped = store
        .dynamic_tag_groups(Some(&owned), None, None)
        .await
        .unwrap();
    let mut scoped_names: Vec<&str> = scoped.iter().map(|group| group.tag.as_str()).collect();
    scoped_names.sort_unstable();
    assert_eq!(scoped_names, vec!["team-beta", "team-gamma"]);
    let day = store
        .dynamic_tag_groups(Some(&owned), Some("2026-01-03"), Some("2026-01-03"))
        .await
        .unwrap();
    assert_eq!(day.len(), 1);
    assert_eq!(day[0].tag, "team-gamma");
    pool.close();
    fixture.close_async().await.unwrap();
}
