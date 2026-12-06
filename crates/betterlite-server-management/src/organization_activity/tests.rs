#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::mem::replace;
use std::sync::Mutex;
use std::sync::PoisonError;

use betterlite_analytics::daily_metrics::DailySpendMetadata;
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_db::postgres_store::errors::DbError;

use super::DailyActivityFailure;
use super::DailyActivityRequest;
use super::DailyActivityService;
use super::OrganizationActivityQuery;
use super::error::OrganizationActivityError;
use super::organization_daily_activity;
use super::query::decode;
use super::scope::{
    OrganizationActivityCaller, OrganizationActivityStore, OrganizationMembershipRow,
    OrganizationMetadataRow, resolve_daily_activity_scope,
};
use super::split_ids;

mod postgres;

struct FakeStore {
    membership_read: Mutex<Result<Vec<OrganizationMembershipRow>, OrganizationActivityError>>,
    organization_read: Mutex<Result<Vec<OrganizationMetadataRow>, OrganizationActivityError>>,
    calls: Mutex<Vec<StoreCall>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum StoreCall {
    Memberships(String),
    Organizations(Option<Vec<String>>),
}

impl FakeStore {
    const fn new() -> Self {
        Self {
            membership_read: Mutex::new(Ok(Vec::new())),
            organization_read: Mutex::new(Ok(Vec::new())),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn with_rows(
        self,
        memberships: &[(&str, Option<&str>)],
        organizations: &[(&str, Option<&str>)],
    ) -> Self {
        let mut membership_rows = Vec::new();
        for (organization_id, user_role) in memberships {
            membership_rows.push(OrganizationMembershipRow {
                organization_id: (*organization_id).to_owned(),
                user_role: (*user_role).map(str::to_owned),
            });
        }
        *self.membership_read.lock().unwrap() = Ok(membership_rows);
        let mut organization_rows = Vec::new();
        for (organization_id, organization_alias) in organizations {
            organization_rows.push(OrganizationMetadataRow {
                organization_id: Some((*organization_id).to_owned()),
                organization_alias: (*organization_alias).map(str::to_owned),
            });
        }
        *self.organization_read.lock().unwrap() = Ok(organization_rows);
        self
    }

    fn fail_memberships(&self) {
        *self.membership_read.lock().unwrap() =
            Err(OrganizationActivityError::Database(DbError::NoDbConnected));
    }

    fn fail_organizations(&self) {
        *self.organization_read.lock().unwrap() = Err(OrganizationActivityError::Organizations(
            DbError::NoDbConnected,
        ));
    }

    fn record(&self, call: StoreCall) {
        self.calls.lock().unwrap().push(call);
    }

    fn read_memberships(
        &self,
        user_id: &str,
    ) -> Result<Vec<OrganizationMembershipRow>, OrganizationActivityError> {
        self.record(StoreCall::Memberships(user_id.to_owned()));
        take(&self.membership_read)
    }

    fn read_organizations(
        &self,
        organization_ids: Option<&[String]>,
    ) -> Result<Vec<OrganizationMetadataRow>, OrganizationActivityError> {
        self.record(StoreCall::Organizations(
            organization_ids.map(<[String]>::to_vec),
        ));
        take(&self.organization_read)
    }

    fn calls(&self) -> Vec<StoreCall> {
        self.calls.lock().unwrap().clone()
    }
}

fn take<Row>(
    slot: &Mutex<Result<Vec<Row>, OrganizationActivityError>>,
) -> Result<Vec<Row>, OrganizationActivityError> {
    let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    replace(&mut *guard, Ok(Vec::new()))
}

impl OrganizationActivityStore for FakeStore {
    fn memberships(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<Vec<OrganizationMembershipRow>, OrganizationActivityError>> + Send
    {
        ready(self.read_memberships(user_id))
    }

    fn organizations(
        &self,
        organization_ids: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<OrganizationMetadataRow>, OrganizationActivityError>> + Send
    {
        ready(self.read_organizations(organization_ids))
    }
}

#[derive(Clone, Copy)]
enum ActivityOutcome {
    Page,
    InvalidDate,
    Failed,
}

struct FakeActivity {
    outcome: ActivityOutcome,
    calls: Mutex<Vec<DailyActivityRequest>>,
}

impl FakeActivity {
    const fn new(outcome: ActivityOutcome) -> Self {
        Self {
            outcome,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn request(&self) -> DailyActivityRequest {
        self.calls.lock().unwrap().first().unwrap().clone()
    }
}

impl DailyActivityService for FakeActivity {
    fn daily_activity(
        &self,
        request: DailyActivityRequest,
    ) -> impl Future<Output = Result<DailySpendPage, DailyActivityFailure>> + Send {
        self.calls.lock().unwrap().push(request);
        let outcome = match self.outcome {
            ActivityOutcome::Page => Ok(DailySpendPage {
                results: Vec::new(),
                metadata: DailySpendMetadata::default(),
            }),
            ActivityOutcome::InvalidDate => Err(DailyActivityFailure::InvalidDate {
                reason: "Invalid date range: end_date must be on or after start_date".to_owned(),
            }),
            ActivityOutcome::Failed => Err(DailyActivityFailure::Failed {
                message: "the daily activity read failed".to_owned(),
            }),
        };
        ready(outcome)
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

const fn default_query() -> OrganizationActivityQuery {
    OrganizationActivityQuery {
        organization_ids: None,
        exclude_organization_ids: None,
        start_date: None,
        end_date: None,
        model: None,
        api_key: None,
        page: 1,
        page_size: 10,
    }
}

const fn admin_caller() -> OrganizationActivityCaller<'static> {
    OrganizationActivityCaller {
        user_id: Some("admin-user"),
        admin_view: true,
    }
}

const fn user_caller(user_id: &'static str) -> OrganizationActivityCaller<'static> {
    OrganizationActivityCaller {
        user_id: Some(user_id),
        admin_view: false,
    }
}

async fn run(
    store: &FakeStore,
    caller: OrganizationActivityCaller<'_>,
    query: OrganizationActivityQuery,
    outcome: ActivityOutcome,
) -> (
    Result<DailySpendPage, OrganizationActivityError>,
    FakeActivity,
) {
    let activity = FakeActivity::new(outcome);
    let result = organization_daily_activity(Some(store), caller, query, &activity).await;
    (result, activity)
}

async fn error_of(
    store: &FakeStore,
    caller: OrganizationActivityCaller<'_>,
    query: OrganizationActivityQuery,
    outcome: ActivityOutcome,
) -> OrganizationActivityError {
    run(store, caller, query, outcome).await.0.unwrap_err()
}

#[tokio::test]
async fn database_required_before_scope() {
    let activity = FakeActivity::new(ActivityOutcome::Page);
    let error = organization_daily_activity::<FakeStore, FakeActivity>(
        None,
        admin_caller(),
        default_query(),
        &activity,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        OrganizationActivityError::DatabaseNotConnected
    ));
    assert_eq!(activity.call_count(), 0);
}

#[tokio::test]
async fn query_defaults_and_passthrough() {
    let defaults = decode(None).unwrap();
    assert_eq!(defaults.organization_ids, None);
    assert_eq!(defaults.exclude_organization_ids, None);
    assert_eq!(defaults.start_date, None);
    assert_eq!(defaults.end_date, None);
    assert_eq!(defaults.model, None);
    assert_eq!(defaults.api_key, None);
    assert_eq!(defaults.page, 1);
    assert_eq!(defaults.page_size, 10);

    let raw = "organization_ids=org-a&exclude_organization_ids=org-b&start_date=2025-01-02&end_date=2025-01-03&model=gpt-4o&api_key=sk-test&page=7&page_size=3";
    let query = decode(Some(raw)).unwrap();
    assert_eq!(query.organization_ids.as_deref(), Some("org-a"));
    assert_eq!(query.exclude_organization_ids.as_deref(), Some("org-b"));
    assert_eq!(query.start_date.as_deref(), Some("2025-01-02"));
    assert_eq!(query.end_date.as_deref(), Some("2025-01-03"));
    assert_eq!(query.model.as_deref(), Some("gpt-4o"));
    assert_eq!(query.api_key.as_deref(), Some("sk-test"));
    assert_eq!(query.page, 7);
    assert_eq!(query.page_size, 3);

    let store = FakeStore::new().with_rows(&[], &[("org-a", Some("Alpha"))]);
    let activity = FakeActivity::new(ActivityOutcome::Page);
    let admin = OrganizationActivityCaller {
        user_id: None,
        admin_view: true,
    };
    organization_daily_activity(Some(&store), admin, query, &activity)
        .await
        .unwrap();
    let request = activity.request();
    assert_eq!(request.start_date.as_deref(), Some("2025-01-02"));
    assert_eq!(request.end_date.as_deref(), Some("2025-01-03"));
    assert_eq!(request.model.as_deref(), Some("gpt-4o"));
    assert_eq!(request.api_key.as_deref(), Some("sk-test"));
    assert_eq!(request.page, 7);
    assert_eq!(request.page_size, 3);
}

#[test]
fn pydantic_integer_forms_are_parsed() {
    // pydantic ints accept underscores, a sign and a zero fraction; everything else is int_parsing
    assert_eq!(decode(Some("page=007")).unwrap().page, 7);
    assert_eq!(decode(Some("page=-7")).unwrap().page, -7);
    assert_eq!(decode(Some("page=%2B7")).unwrap().page, 7);
    assert_eq!(decode(Some("page=1_0")).unwrap().page, 10);
    assert_eq!(decode(Some("page=7.0")).unwrap().page, 7);
    assert!(decode(Some("page=7.5")).is_err());
    assert!(decode(Some("page=7.")).is_err());
    assert!(decode(Some("page=_7")).is_err());
    assert!(decode(Some("page=7_")).is_err());
}

#[test]
fn pagination_outside_the_64_bit_range_is_refused() {
    // the page and page size travel as i64, narrower than LiteLLM's Python int
    let Err(invalid) = decode(Some("page=9223372036854775808")) else {
        panic!("a page above the signed 64-bit range is refused");
    };
    assert_eq!(invalid.issues.len(), 1);
    assert_eq!(invalid.issues[0].parameter, "page");
    assert_eq!(invalid.issues[0].input, "9223372036854775808");
    let Err(invalid) = decode(Some("page_size=-9223372036854775809")) else {
        panic!("a page size below the signed 64-bit range is refused");
    };
    assert_eq!(invalid.issues.len(), 1);
    assert_eq!(invalid.issues[0].parameter, "page_size");
}

#[test]
fn invalid_pagination_parameters_are_reported_together_in_signature_order() {
    let Err(invalid) = decode(Some("page_size=eight&page=seven")) else {
        panic!("both invalid pagination parameters are refused together");
    };
    let names: Vec<&str> = invalid.issues.iter().map(|issue| issue.parameter).collect();
    assert_eq!(names, vec!["page", "page_size"]);
    let inputs: Vec<&str> = invalid
        .issues
        .iter()
        .map(|issue| issue.input.as_str())
        .collect();
    assert_eq!(inputs, vec!["seven", "eight"]);
}

#[test]
fn a_repeated_parameter_keeps_its_last_value() {
    let query = decode(Some("page=1&page=2&model=first&model=second")).unwrap();
    assert_eq!(query.page, 2);
    assert_eq!(query.model.as_deref(), Some("second"));
}

#[tokio::test]
async fn comma_ids_preserve_spaces_empty_segments_duplicates() {
    let mut query = default_query();
    query.organization_ids = Some("org-a, org-b,,org-a, org-a".to_owned());
    query.exclude_organization_ids = Some("exclude-a, exclude-b,,".to_owned());
    let ids = split_ids(query.organization_ids.as_deref()).unwrap();
    assert_eq!(ids, strings(&["org-a", " org-b", "", "org-a", " org-a"]));
    assert_eq!(split_ids(Some("")), None);
    assert_eq!(split_ids(None), None);

    let store = FakeStore::new();
    let (result, activity) = run(&store, admin_caller(), query, ActivityOutcome::Page).await;
    result.unwrap();
    let expected = strings(&["org-a", " org-b", "", "org-a", " org-a"]);
    assert_eq!(
        store.calls(),
        vec![StoreCall::Organizations(Some(expected.clone()))]
    );
    let request = activity.request();
    assert_eq!(request.entity_ids.as_deref(), Some(expected.as_slice()));
    assert_eq!(
        request.exclude_entity_ids.as_slice(),
        strings(&["exclude-a", " exclude-b", "", ""]).as_slice()
    );
}

#[tokio::test]
async fn admin_view_skips_memberships() {
    let store = FakeStore::new().with_rows(&[], &[("org-a", Some("Alpha"))]);
    store.fail_memberships();
    let (result, activity) = run(
        &store,
        admin_caller(),
        default_query(),
        ActivityOutcome::Page,
    )
    .await;
    result.unwrap();
    assert_eq!(store.calls(), vec![StoreCall::Organizations(None)]);
    assert!(activity.request().entity_ids.is_none());
}

#[tokio::test]
async fn only_org_admin_memberships_count() {
    let store = FakeStore::new().with_rows(
        &[
            ("org-a", Some("org_admin")),
            ("org-b", Some("internal_user")),
            ("org-c", None),
            ("org-d", Some("org_admin")),
            ("org-e", Some("ORG_ADMIN")),
        ],
        &[],
    );
    let (result, activity) = run(
        &store,
        user_caller("user-1"),
        default_query(),
        ActivityOutcome::Page,
    )
    .await;
    result.unwrap();
    let expected = strings(&["org-a", "org-d"]);
    assert_eq!(
        store.calls(),
        vec![
            StoreCall::Memberships("user-1".to_owned()),
            StoreCall::Organizations(Some(expected.clone())),
        ]
    );
    let request = activity.request();
    assert_eq!(request.entity_ids.as_deref(), Some(expected.as_slice()));
}

#[tokio::test]
async fn first_foreign_id403_exact_detail() {
    let store = FakeStore::new().with_rows(
        &[("org-a", Some("org_admin")), ("org-b", Some("org_admin"))],
        &[],
    );
    let mut query = default_query();
    query.organization_ids = Some("org-a,org-b,org-c,org-d".to_owned());
    let (result, activity) = run(&store, user_caller("user-1"), query, ActivityOutcome::Page).await;
    let error = result.unwrap_err();
    let OrganizationActivityError::Forbidden { organization_id } = &error else {
        panic!("expected the first foreign organization to be refused");
    };
    assert_eq!(organization_id.as_str(), "org-c");
    assert_eq!(
        error.to_string(),
        "User is not org_admin for Organization= org-c."
    );
    assert_eq!(
        store.calls(),
        vec![StoreCall::Memberships("user-1".to_owned())]
    );
    assert_eq!(activity.call_count(), 0);
}

#[tokio::test]
async fn absent_ids_empty_memberships_never_all() {
    let store = FakeStore::new().with_rows(&[], &[("org-a", Some("Alpha"))]);
    let (result, activity) = run(
        &store,
        user_caller("user-1"),
        default_query(),
        ActivityOutcome::Page,
    )
    .await;
    result.unwrap();
    assert_eq!(
        store.calls(),
        vec![
            StoreCall::Memberships("user-1".to_owned()),
            StoreCall::Organizations(Some(Vec::new())),
        ]
    );
    let request = activity.request();
    assert!(request.entity_ids.as_ref().is_some_and(Vec::is_empty));
}

#[tokio::test]
async fn explicit_empty_tuple_helper_scope() {
    let store = FakeStore::new().with_rows(&[], &[("org-a", Some("Alpha"))]);
    let scope = resolve_daily_activity_scope(&store, admin_caller(), Some(&[]))
        .await
        .unwrap();
    assert_eq!(scope.organization_ids, Some(Vec::new()));
    assert!(scope.organization_metadata.is_empty());
    assert_eq!(
        store.calls(),
        vec![StoreCall::Organizations(Some(Vec::new()))]
    );
}

#[tokio::test]
async fn admin_absent_ids_all_rows() {
    let store = FakeStore::new().with_rows(&[], &[("org-a", Some("Alpha")), ("org-b", None)]);
    let (result, activity) = run(
        &store,
        admin_caller(),
        default_query(),
        ActivityOutcome::Page,
    )
    .await;
    result.unwrap();
    assert_eq!(store.calls(), vec![StoreCall::Organizations(None)]);
    let request = activity.request();
    assert!(request.entity_ids.is_none());
    assert_eq!(
        request.organization_metadata.get("org-a"),
        Some(&Some("Alpha".to_owned()))
    );
    assert_eq!(request.organization_metadata.get("org-b"), Some(&None));
}

#[tokio::test]
async fn metadata_alias_null_and_missing_row() {
    let store = FakeStore::new().with_rows(&[], &[("org-a", Some("Alpha")), ("org-b", None)]);
    let mut query = default_query();
    query.organization_ids = Some("org-a,org-b,org-missing".to_owned());
    let (result, activity) = run(&store, admin_caller(), query, ActivityOutcome::Page).await;
    result.unwrap();
    let request = activity.request();
    assert_eq!(
        request.entity_ids.as_deref(),
        Some(strings(&["org-a", "org-b", "org-missing"]).as_slice())
    );
    let expected: BTreeMap<String, Option<String>> = [
        ("org-a".to_owned(), Some("Alpha".to_owned())),
        ("org-b".to_owned(), None),
    ]
    .into_iter()
    .collect();
    assert_eq!(request.organization_metadata, expected);
    assert!(!request.organization_metadata.contains_key("org-missing"));
}

#[tokio::test]
async fn activity_table_entity_exclusions_and_pagination() {
    // the caller administers org-b too, so the explicit tuple, not the membership tuple, is the scope
    let store = FakeStore::new().with_rows(
        &[("org-a", Some("org_admin")), ("org-b", Some("org_admin"))],
        &[("org-a", Some("One"))],
    );
    let mut query = default_query();
    query.organization_ids = Some("org-a".to_owned());
    query.exclude_organization_ids = Some("org-x, org-y,,".to_owned());
    query.start_date = Some("2025-02-01".to_owned());
    query.end_date = Some("2025-02-28".to_owned());
    query.model = Some("gpt-4o-mini".to_owned());
    query.api_key = Some("sk-live".to_owned());
    query.page = 4;
    query.page_size = 25;
    let (result, activity) = run(&store, user_caller("user-1"), query, ActivityOutcome::Page).await;
    result.unwrap();
    let request = activity.request();
    assert_eq!(request.table, DailyActivityTable::Organization);
    assert_eq!(request.entity_id_field, "organization_id");
    assert_eq!(
        request.entity_ids.as_deref(),
        Some(strings(&["org-a"]).as_slice())
    );
    assert_eq!(
        request.exclude_entity_ids.as_slice(),
        strings(&["org-x", " org-y", "", ""]).as_slice()
    );
    assert_eq!(request.start_date.as_deref(), Some("2025-02-01"));
    assert_eq!(request.end_date.as_deref(), Some("2025-02-28"));
    assert_eq!(request.model.as_deref(), Some("gpt-4o-mini"));
    assert_eq!(request.api_key.as_deref(), Some("sk-live"));
    assert_eq!(request.page, 4);
    assert_eq!(request.page_size, 25);
}

async fn admin_error(store: &FakeStore, outcome: ActivityOutcome) -> OrganizationActivityError {
    error_of(store, admin_caller(), default_query(), outcome).await
}

async fn member_error(store: &FakeStore) -> OrganizationActivityError {
    error_of(
        store,
        user_caller("user-1"),
        default_query(),
        ActivityOutcome::Page,
    )
    .await
}

#[tokio::test]
async fn repository_and_activity_errors_propagate() {
    let organizations_store = FakeStore::new();
    organizations_store.fail_organizations();
    assert!(matches!(
        admin_error(&organizations_store, ActivityOutcome::Page).await,
        OrganizationActivityError::Organizations(_)
    ));

    let memberships_store = FakeStore::new();
    memberships_store.fail_memberships();
    assert!(matches!(
        member_error(&memberships_store).await,
        OrganizationActivityError::Database(_)
    ));

    let activity_store = FakeStore::new();
    assert!(matches!(
        admin_error(&activity_store, ActivityOutcome::Failed).await,
        OrganizationActivityError::Activity(DailyActivityFailure::Failed { .. })
    ));
    assert!(matches!(
        admin_error(&activity_store, ActivityOutcome::InvalidDate).await,
        OrganizationActivityError::Activity(DailyActivityFailure::InvalidDate { .. })
    ));
}

#[tokio::test]
async fn membership_revocation_effective_next_request() {
    let store =
        FakeStore::new().with_rows(&[("org-a", Some("org_admin"))], &[("org-a", Some("One"))]);
    let activity = FakeActivity::new(ActivityOutcome::Page);
    let mut query = default_query();
    query.organization_ids = Some("org-a".to_owned());
    organization_daily_activity(Some(&store), user_caller("user-1"), query, &activity)
        .await
        .unwrap();

    *store.membership_read.lock().unwrap() = Ok(Vec::new());
    let mut revoked_query = default_query();
    revoked_query.organization_ids = Some("org-a".to_owned());
    let error = organization_daily_activity(
        Some(&store),
        user_caller("user-1"),
        revoked_query,
        &activity,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        OrganizationActivityError::Forbidden { organization_id } if organization_id == "org-a"
    ));
}

#[tokio::test]
async fn no_writes() {
    let store =
        FakeStore::new().with_rows(&[("org-a", Some("org_admin"))], &[("org-a", Some("One"))]);
    let activity = FakeActivity::new(ActivityOutcome::Page);
    let mut query = default_query();
    query.organization_ids = Some("org-a".to_owned());
    organization_daily_activity(Some(&store), user_caller("user-1"), query, &activity)
        .await
        .unwrap();
    // the request performs one membership read, one organization read and one page read, and no write
    assert_eq!(
        store.calls(),
        vec![
            StoreCall::Memberships("user-1".to_owned()),
            StoreCall::Organizations(Some(strings(&["org-a"]))),
        ]
    );
    assert_eq!(activity.call_count(), 1);
}
