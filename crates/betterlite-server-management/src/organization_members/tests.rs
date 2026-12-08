#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "each name states one LiteLLM behavior and asserts it end to end"
)]

mod postgres;

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::member_row_write::Settings as MemberRowWriteSettings;
use betterlite_db::team_rows::member::MemberBase;
use betterlite_models::decisions::Json;
use rust_decimal::Decimal;

use super::error::MemberError;
use super::fixtures::memory::MemoryMemberStore;
use super::fixtures::seed::{MemberFault, MemberSeed};
use super::response::{
    add_response, delete_response, internal_error, unprocessable, update_response,
};
use super::service::add::add_members;
use super::service::delete::delete_members;
use super::service::update::update_members;
use super::service::{AddContext, DeleteContext, MemberCaller, MemberDefaults, UpdateContext};
use crate::member_request_contracts::MemberContractError;
use crate::member_request_contracts::members::{
    OneOrMany, OrgMember, OrganizationMemberAddRequest, OrganizationMemberDeleteRequest,
    OrganizationMemberUpdateRequest,
};

fn member_caller(user_role: &str) -> MemberCaller {
    MemberCaller {
        user_id: Some(String::from("caller")),
        user_role: Some(user_role.to_owned()),
        admin_view: true,
    }
}

fn org_caller(user_role: &str) -> MemberCaller {
    MemberCaller {
        user_id: Some(String::from("caller")),
        user_role: Some(user_role.to_owned()),
        admin_view: false,
    }
}

fn member_defaults() -> MemberDefaults {
    MemberDefaults {
        settings: MemberRowWriteSettings::default(),
        params: None,
    }
}

fn seeded(seed: &str, fault: MemberFault) -> MemoryMemberStore {
    let member_seed: MemberSeed = serde_json::from_str(seed).unwrap();
    MemoryMemberStore::seeded(&member_seed, fault).unwrap()
}

fn member(user_id: Option<&str>, user_email: Option<&str>, role: UserRole) -> OrgMember {
    OrgMember {
        base: MemberBase {
            user_id: user_id.map(str::to_owned),
            user_email: user_email.map(str::to_owned),
        },
        role,
    }
}

fn add_request(organization_id: &str, member: OrgMember) -> OrganizationMemberAddRequest {
    OrganizationMemberAddRequest {
        member: OneOrMany::One(member),
        organization_id: organization_id.to_owned(),
        max_budget_in_organization: None,
    }
}

fn base(
    user_id: Option<&str>,
    user_email: Option<&str>,
    organization_id: &str,
) -> OrganizationMemberDeleteRequest {
    OrganizationMemberDeleteRequest {
        user_id: user_id.map(str::to_owned),
        user_email: user_email.map(str::to_owned),
        organization_id: organization_id.to_owned(),
    }
}

fn update_request(
    base: OrganizationMemberDeleteRequest,
    role: Option<UserRole>,
    max_budget: Option<Decimal>,
) -> OrganizationMemberUpdateRequest {
    OrganizationMemberUpdateRequest {
        base,
        max_budget_in_organization: max_budget,
        role,
    }
}

async fn answered(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn id_before_email() {
    let store = seeded(
        r#"{"organizations":["org-1"],"users":[
            {"user_id":"id-user","user_email":"id@example.com","user_role":"internal_user"},
            {"user_id":"email-user","user_email":"shared@example.com","user_role":"internal_user"}]}"#,
        MemberFault::default(),
    );
    let defaults = member_defaults();
    let caller = member_caller("proxy_admin");
    let context = AddContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        defaults: &defaults,
    };
    let by_id = member(
        Some("id-user"),
        Some("shared@example.com"),
        UserRole::InternalUser,
    );
    let added = add_members(&context, &add_request("org-1", by_id))
        .await
        .unwrap();
    assert_eq!(added.users.len(), 1);
    assert_eq!(added.users[0].user_id, "id-user");
    assert_eq!(added.memberships[0].user_id, "id-user");
    let snapshot = store.snapshot();
    assert_eq!(snapshot.users.len(), 2);
    assert_eq!(snapshot.memberships.len(), 1);

    // the id is absent, so the email row is used and no third user is created
    let by_email = member(
        Some("absent"),
        Some("shared@example.com"),
        UserRole::InternalUser,
    );
    let email_added = add_members(&context, &add_request("org-1", by_email))
        .await
        .unwrap();
    assert_eq!(email_added.users[0].user_id, "email-user");
    let after_email = store.snapshot();
    assert_eq!(after_email.users.len(), 2);
    assert_eq!(after_email.memberships.len(), 2);

    // a fresh id and email create the user row together with its membership
    let fresh = member(
        Some("fresh"),
        Some("fresh@example.com"),
        UserRole::InternalUser,
    );
    let fresh_added = add_members(&context, &add_request("org-1", fresh))
        .await
        .unwrap();
    assert_eq!(fresh_added.users[0].user_id, "fresh");
    assert_eq!(fresh_added.memberships[0].user_id, "fresh");
    assert_eq!(store.snapshot().users.len(), 3);

    // a second add of a user already in the organization hits the unique membership
    let duplicate = member(Some("id-user"), None, UserRole::InternalUser);
    let duplicate_error = add_members(&context, &add_request("org-1", duplicate))
        .await
        .unwrap_err();
    assert!(matches!(duplicate_error, MemberError::Storage(_)));

    // an organization that is not seeded is missing before any member resolution
    let unknown_org = member(Some("stray"), None, UserRole::InternalUser);
    let unknown_error = add_members(&context, &add_request("org-2", unknown_org))
        .await
        .unwrap_err();
    assert!(matches!(
        unknown_error,
        MemberError::OrganizationNotFound(_)
    ));
}

#[tokio::test]
async fn email_lookup_error() {
    let store = seeded(
        r#"{"organizations":["org-1"]}"#,
        MemberFault::EmailLookupError,
    );
    let defaults = member_defaults();
    let caller = member_caller("proxy_admin");
    let context = AddContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        defaults: &defaults,
    };
    let request = add_request(
        "org-1",
        member(None, Some("missing@example.com"), UserRole::InternalUser),
    );
    let (status, body) = answered(add_response(add_members(&context, &request).await)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("\"type\":\"auth_error\""));
    assert!(body.contains("\"param\":\"None\""));
    assert!(body.contains("\"code\":\"500\""));
    assert!(body.contains("Potential NON-Existent or Duplicate user email in DB"));
    let snapshot = store.snapshot();
    assert!(snapshot.users.is_empty());
    assert!(snapshot.memberships.is_empty());
}

#[tokio::test]
async fn email_row_length() {
    let store = seeded(
        r#"{"organizations":["org-1"],"users":[
            {"user_id":"dup-a","user_email":"dup@example.com"},
            {"user_id":"dup-b","user_email":"dup@example.com"}]}"#,
        MemberFault::default(),
    );
    let defaults = member_defaults();
    let caller = member_caller("proxy_admin");
    let add_context = AddContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        defaults: &defaults,
    };
    let request = add_request(
        "org-1",
        member(None, Some("dup@example.com"), UserRole::InternalUser),
    );
    let (status, body) = answered(add_response(add_members(&add_context, &request).await)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("Multiple users with this email found in db"));
    assert!(store.snapshot().memberships.is_empty());

    // the update path's shared email lookup answers find_member_if_email's own 400
    let update_context = UpdateContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        budget: &store,
    };
    let lookup_request = update_request(base(None, Some("dup@example.com"), "org-1"), None, None);
    let (update_status, update_body) = answered(update_response(
        update_members(&update_context, &lookup_request).await,
    ))
    .await;
    assert_eq!(update_status, StatusCode::BAD_REQUEST);
    assert!(update_body.contains("Unique user not found for user_email=dup@example.com"));
}

#[tokio::test]
async fn missing_insert_result() {
    let store = seeded(
        r#"{"organizations":["org-1"]}"#,
        MemberFault::InsertReturnsNone,
    );
    let defaults = member_defaults();
    let caller = member_caller("proxy_admin");
    let context = AddContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        defaults: &defaults,
    };
    let request = add_request(
        "org-1",
        member(Some("new-user"), None, UserRole::InternalUser),
    );
    let (status, body) = answered(add_response(add_members(&context, &request).await)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("User does not exist in LiteLLM_UserTable."));
    let snapshot = store.snapshot();
    assert!(snapshot.users.is_empty());
    assert!(snapshot.memberships.is_empty());
}

#[tokio::test]
async fn missing_final_member() {
    let store = seeded(
        r#"{"organizations":["org-1"],"users":[{"user_id":"member","user_role":"internal_user"}],
            "memberships":[{"user_id":"member","organization_id":"org-1","user_role":"internal_user"}]}"#,
        MemberFault::FinalReadMissing,
    );
    let caller = member_caller("proxy_admin");
    let context = UpdateContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        budget: &store,
    };
    let request = update_request(
        base(Some("member"), None, "org-1"),
        Some(UserRole::OrgAdmin),
        None,
    );
    let (status, body) = answered(update_response(update_members(&context, &request).await)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("Member not found in organization=org-1 for user_id=member"));
    let snapshot = store.snapshot();
    assert_eq!(
        snapshot.memberships[0].user_role.as_deref(),
        Some("org_admin"),
        "the role write precedes the failed final read"
    );
}

#[tokio::test]
async fn membership_lookup_error() {
    let store = seeded(
        r#"{"organizations":["org-1"],"users":[{"user_id":"member","user_role":"internal_user"}],
            "memberships":[{"user_id":"member","organization_id":"org-1","user_role":"internal_user"}]}"#,
        MemberFault::MembershipLookupError,
    );
    let caller = member_caller("proxy_admin");
    let context = UpdateContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        budget: &store,
    };
    let request = update_request(
        base(Some("member"), None, "org-1"),
        Some(UserRole::OrgAdmin),
        None,
    );
    let (status, body) = answered(update_response(update_members(&context, &request).await)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains(
        "Error finding organization membership for user_id=member in organization=org-1:"
    ));
    let snapshot = store.snapshot();
    assert_eq!(
        snapshot.memberships[0].user_role.as_deref(),
        Some("internal_user")
    );
}

#[tokio::test]
async fn access_checks_every_caller() {
    let defaults = member_defaults();
    let caller = org_caller("org_admin");
    let invited = add_request(
        "org-1",
        member(Some("invited"), None, UserRole::InternalUser),
    );

    // a caller with no membership in the organization is denied everywhere
    let none = seeded(
        r#"{"organizations":["org-1"],"users":[{"user_id":"caller","user_role":"org_admin"}]}"#,
        MemberFault::default(),
    );
    let add_context = AddContext {
        store: Some(&none),
        access: &none,
        caller: &caller,
        defaults: &defaults,
    };
    let (add_status, _add_body) =
        answered(add_response(add_members(&add_context, &invited).await)).await;
    assert_eq!(add_status, StatusCode::FORBIDDEN);
    let update_context = UpdateContext {
        store: Some(&none),
        access: &none,
        caller: &caller,
        budget: &none,
    };
    let patch = update_request(base(Some("target"), None, "org-1"), None, None);
    let (update_status, _update_body) = answered(update_response(
        update_members(&update_context, &patch).await,
    ))
    .await;
    assert_eq!(update_status, StatusCode::FORBIDDEN);
    let delete_context = DeleteContext {
        store: Some(&none),
        access: &none,
        caller: &caller,
    };
    let gone = base(Some("target"), None, "org-1");
    let (delete_status, _delete_body) = answered(delete_response(
        delete_members(&delete_context, &gone).await,
    ))
    .await;
    assert_eq!(delete_status, StatusCode::FORBIDDEN);

    // an internal_user membership is not enough, and neither is another user's org_admin row
    let plain = seeded(
        r#"{"organizations":["org-1"],"users":[
            {"user_id":"caller","user_role":"internal_user"},
            {"user_id":"other","user_role":"org_admin"}],
            "memberships":[
            {"user_id":"caller","organization_id":"org-1","user_role":"internal_user"},
            {"user_id":"other","organization_id":"org-1","user_role":"org_admin"}]}"#,
        MemberFault::default(),
    );
    let plain_context = AddContext {
        store: Some(&plain),
        access: &plain,
        caller: &caller,
        defaults: &defaults,
    };
    let (plain_status, _plain_body) =
        answered(add_response(add_members(&plain_context, &invited).await)).await;
    assert_eq!(plain_status, StatusCode::FORBIDDEN);

    // org_admin of another organization does not reach this one
    let elsewhere = seeded(
        r#"{"organizations":["org-1","org-2"],"users":[{"user_id":"caller","user_role":"org_admin"}],
            "memberships":[{"user_id":"caller","organization_id":"org-2","user_role":"org_admin"}]}"#,
        MemberFault::default(),
    );
    let elsewhere_context = AddContext {
        store: Some(&elsewhere),
        access: &elsewhere,
        caller: &caller,
        defaults: &defaults,
    };
    let (elsewhere_status, _elsewhere_body) = answered(add_response(
        add_members(&elsewhere_context, &invited).await,
    ))
    .await;
    assert_eq!(elsewhere_status, StatusCode::FORBIDDEN);

    // the organization's own org_admin passes
    let allowed = seeded(
        r#"{"organizations":["org-1"],"users":[{"user_id":"caller","user_role":"org_admin"}],
            "memberships":[{"user_id":"caller","organization_id":"org-1","user_role":"org_admin"}]}"#,
        MemberFault::default(),
    );
    let allowed_context = AddContext {
        store: Some(&allowed),
        access: &allowed,
        caller: &caller,
        defaults: &defaults,
    };
    let added = add_members(&allowed_context, &invited).await.unwrap();
    assert_eq!(added.users[0].user_id, "invited");

    // a role patch on a plain member passes the same caller
    let members = seeded(
        r#"{"organizations":["org-1"],"users":[
            {"user_id":"caller","user_role":"org_admin"},
            {"user_id":"plain","user_role":"internal_user"}],
            "memberships":[
            {"user_id":"caller","organization_id":"org-1","user_role":"org_admin"},
            {"user_id":"plain","organization_id":"org-1","user_role":"internal_user"}]}"#,
        MemberFault::default(),
    );
    let member_update_context = UpdateContext {
        store: Some(&members),
        access: &members,
        caller: &caller,
        budget: &members,
    };
    let promote = update_request(
        base(Some("plain"), None, "org-1"),
        Some(UserRole::OrgAdmin),
        None,
    );
    let promoted = update_members(&member_update_context, &promote)
        .await
        .unwrap();
    assert_eq!(promoted.user_role.as_deref(), Some("org_admin"));

    // a global proxy_admin target is out of reach even for the organization's org_admin
    let admins = seeded(
        r#"{"organizations":["org-1"],"users":[
            {"user_id":"caller","user_role":"org_admin"},
            {"user_id":"root","user_role":"proxy_admin"}],
            "memberships":[
            {"user_id":"caller","organization_id":"org-1","user_role":"org_admin"},
            {"user_id":"root","organization_id":"org-1","user_role":"org_admin"}]}"#,
        MemberFault::default(),
    );
    let admin_update_context = UpdateContext {
        store: Some(&admins),
        access: &admins,
        caller: &caller,
        budget: &admins,
    };
    let demote = update_request(
        base(Some("root"), None, "org-1"),
        Some(UserRole::InternalUser),
        None,
    );
    let (guard_status, guard_body) = answered(update_response(
        update_members(&admin_update_context, &demote).await,
    ))
    .await;
    assert_eq!(guard_status, StatusCode::FORBIDDEN);
    assert!(guard_body.contains("Only PROXY_ADMIN may modify"));
}

#[tokio::test]
async fn response_bodies_project_the_rows() {
    let store = seeded(
        r#"{"organizations":["org-1"],"users":[
            {"user_id":"other","user_role":"internal_user"},
            {"user_id":"member","user_role":"internal_user"},
            {"user_id":"member-2","user_role":"internal_user"}],
            "memberships":[
            {"user_id":"other","organization_id":"org-1","user_role":"internal_user"},
            {"user_id":"member","organization_id":"org-1","user_role":"internal_user","budget_id":"budget-1"},
            {"user_id":"member-2","organization_id":"org-1","user_role":"internal_user"}],
            "budgets":[
            {"budget_id":"budget-1","max_budget":4.5,"allowed_models":[]},
            {"budget_id":"budget-2","max_budget":7.0,"allowed_models":[]}]}"#,
        MemberFault::default(),
    );
    let caller = member_caller("proxy_admin");
    let context = UpdateContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
        budget: &store,
    };
    let role_request = update_request(
        base(Some("member"), None, "org-1"),
        Some(UserRole::OrgAdmin),
        None,
    );
    let updated = update_members(&context, &role_request).await.unwrap();
    let (status, body) = answered(update_response(Ok(updated))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#""user_id":"member""#));
    assert!(body.contains(r#""user_role":"org_admin""#));
    assert!(body.contains(r#""created_at":"2026-01-01T00:00:00""#));
    assert!(body.contains(r#""litellm_budget_table":{"budget_id":"budget-1""#));
    assert!(body.contains(r#""max_budget":4.5"#));
    assert!(body.contains(r#""allowed_models":[]"#));

    // the linked budget row is overwritten, and its own id is echoed back
    let budget_request = update_request(
        base(Some("member"), None, "org-1"),
        None,
        Some(Decimal::new(9, 0)),
    );
    let budget_updated = update_members(&context, &budget_request).await.unwrap();
    assert_eq!(budget_updated.budget_id.as_deref(), Some("budget-1"));
    assert_eq!(
        budget_updated
            .litellm_budget_table
            .as_ref()
            .expect("the budget row")
            .max_budget,
        Some(Decimal::new(9, 0))
    );
    let (budget_status, budget_body) = answered(update_response(Ok(budget_updated))).await;
    assert_eq!(budget_status, StatusCode::OK);
    assert!(budget_body.contains(r#""max_budget":9.0"#));

    // a rejected budget leaves the linked row alone
    let negative_request = update_request(
        base(Some("member"), None, "org-1"),
        None,
        Some(Decimal::new(-1, 0)),
    );
    let negative = update_members(&context, &negative_request)
        .await
        .unwrap_err();
    assert!(matches!(negative, MemberError::Budget(_)));

    // a member with no budget gets a new row and the link to it
    let create_request = update_request(
        base(Some("member-2"), None, "org-1"),
        None,
        Some(Decimal::new(3, 0)),
    );
    let created = update_members(&context, &create_request).await.unwrap();
    let created_budget = created
        .litellm_budget_table
        .as_ref()
        .expect("the created budget");
    assert_eq!(
        created.budget_id.as_deref(),
        created_budget.budget_id.as_deref()
    );
    assert_eq!(created_budget.max_budget, Some(Decimal::new(3, 0)));
    assert_eq!(created_budget.allowed_models, Some(Vec::new()));
    let (created_status, created_body) = answered(update_response(Ok(created))).await;
    assert_eq!(created_status, StatusCode::OK);
    assert!(!created_body.contains(r#""budget_id":null"#));

    let delete_context = DeleteContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
    };
    let deleted = delete_members(&delete_context, &base(Some("member"), None, "org-1"))
        .await
        .unwrap();
    let (delete_status, delete_body) = answered(delete_response(Ok(deleted))).await;
    assert_eq!(delete_status, StatusCode::OK);
    assert!(delete_body.contains(r#""user_id":"member""#));
    assert!(delete_body.contains(r#""organization_id":"org-1""#));

    let (internal_status, internal_body) = answered(internal_error()).await;
    assert_eq!(internal_status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(internal_body.contains(r#""type":"internal_server_error""#));

    let parse_error = serde_json::from_str::<Json>("not json").unwrap_err();
    let (unprocessable_status, unprocessable_body) =
        answered(unprocessable(&MemberContractError::from(parse_error))).await;
    assert_eq!(unprocessable_status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(unprocessable_body.contains(r#""detail""#));
}

#[tokio::test]
async fn delete_missing_membership_answers_internal_error() {
    let store = seeded(
        r#"{"organizations":["org-1"],"users":[{"user_id":"member","user_role":"internal_user"}]}"#,
        MemberFault::default(),
    );
    let caller = member_caller("proxy_admin");
    let context = DeleteContext {
        store: Some(&store),
        access: &store,
        caller: &caller,
    };
    let missing = delete_members(&context, &base(Some("member"), None, "org-1"))
        .await
        .unwrap_err();
    assert!(matches!(missing, MemberError::Storage(_)));
    let (status, body) = answered(delete_response(Err(missing))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains(r#""message":"Internal server error""#));
    assert!(body.contains(r#""type":"internal_server_error""#));
}

// the postgres-tests check names these two by module path, so they live here as wrappers
#[tokio::test]
async fn postgres_pinned_rows() {
    Box::pin(postgres::postgres_pinned_rows()).await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    Box::pin(postgres::postgres_failure_effects()).await;
}
