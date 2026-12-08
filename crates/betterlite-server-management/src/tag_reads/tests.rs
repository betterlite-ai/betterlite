#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_analytics::daily_metrics::{DailySpendMetadata, DailySpendPage};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use chrono::{DateTime, FixedOffset};
use rstest::rstest;

use crate::organization_activity::DailyActivityFailure;
use crate::tag_reads::decode::{decode_tag_list_query, decode_tag_query};
use crate::tag_reads::error::TagReadError;
use crate::tag_reads::ports::{TagDailyActivity, TagDailyActivityRequest, TagReadStore};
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
        let rows = match names {
            None => self.stored.clone(),
            Some(names) => self
                .stored
                .iter()
                .filter(|row| names.contains(&row.tag_name))
                .cloned()
                .collect(),
        };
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
    let entry = tags.get("team-alpha").unwrap();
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
    assert_eq!(
        tags.get("team-alpha").unwrap().model_info,
        JsonData::Bool(false)
    );

    let mut broken = FakeTagStore::default();
    let mut row = stored_row("team-alpha");
    row.model_info = Some(JsonData::String(String::new()));
    broken.stored.push(row);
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
    let text = serde_json::to_string(tags.get("budgeted").unwrap()).unwrap();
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
    assert_eq!(error.to_string(), "the stored time soon is not readable");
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
            ("dynamic", "team-beta", Some("2026-01-05T00:00:00+00:00")),
        ]
    );
    assert_eq!(*store.group_filters.lock().unwrap(), vec![None]);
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
        Some("2026-01-06T00:00:00+00:00")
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
        vec![("dynamic", "", Some("2026-01-05T00:00:00+00:00"))]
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
        vec![("dynamic", "team-beta", Some("2026-01-05T00:00:00+00:00"))]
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
    let error = list_tags(&store, &admin_caller(), start_only)
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
    assert_eq!(
        error.to_string(),
        "start_date and end_date must be provided together"
    );

    let end_only = decode_tag_list_query(b"end_date=2026-01-01");
    let error = list_tags(&store, &admin_caller(), end_only)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "start_date and end_date must be provided together"
    );
}

#[tokio::test]
async fn list_rejects_a_reversed_range_and_a_malformed_date() {
    let store = FakeTagStore::default();
    let reversed = decode_tag_list_query(b"start_date=2026-02-02&end_date=2026-01-01");
    let error = list_tags(&store, &admin_caller(), reversed)
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
    assert_eq!(
        error.to_string(),
        "start_date must be on or before end_date"
    );

    let malformed = decode_tag_list_query(b"start_date=01/02/2026&end_date=01/02/2026");
    let error = list_tags(&store, &admin_caller(), malformed)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Invalid date format"));

    let short_year = decode_tag_list_query(b"start_date=999-01-01&end_date=999-01-02");
    let error = list_tags(&store, &admin_caller(), short_year)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Invalid date format"));
}

#[tokio::test]
async fn list_accepts_an_equal_range() {
    let store = FakeTagStore::default();
    let same_day = decode_tag_list_query(b"start_date=2026-01-01&end_date=2026-01-01");
    let entries = list_tags(&store, &admin_caller(), same_day).await.unwrap();
    assert!(entries.is_empty());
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
    let requests = activity.requests.lock().unwrap();
    let request = &requests[0];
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
