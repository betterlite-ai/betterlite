use std::sync::Arc;

use betterlite_db::postgres_store::errors::DbError;

use crate::auth_user_lookup::error::UserLookupError;
use crate::identity_grants::records::IdentityLoadError;
use crate::jwt_provisioning::error::ProvisioningError;
use crate::jwt_provisioning::fixtures::rows::{
    end_user_row, jwt_auth_settings, membership_row, organization_row, user_row,
};
use crate::jwt_provisioning::fixtures::support::{
    IdentityWorld, RecordingEndUsers, RecordingOrgStore, log, org_lookup, recorded,
};
use crate::jwt_provisioning::objects::{ObjectReads, ObjectRequest, get_objects};
use crate::membership_load::error::{MembershipLoadError, MembershipReadFailure};

// A truthy org_id reads only the id; the alias branch is a separate test.
#[tokio::test]
async fn org_id_before_alias() {
    let log = log();
    let store = Arc::new(
        RecordingOrgStore::new(Arc::clone(&log)).with_org(Some(organization_row("org-1"))),
    );
    let lookup = org_lookup(store);
    let world = IdentityWorld::new(Arc::clone(&log));
    let end_users = RecordingEndUsers::new(Arc::clone(&log));
    let resolver = world.resolver();
    let reads = ObjectReads {
        orgs: &lookup,
        identity: &resolver,
        end_users: &end_users,
    };
    let request = ObjectRequest {
        user_id: None,
        user_email: None,
        org_id: Some("org-1".to_owned()),
        org_alias: Some("alias-1".to_owned()),
        end_user_id: None,
        team_id: None,
        valid_user_email: None,
        user_id_upsert: None,
    };
    let objects = get_objects(&request, &reads, &jwt_auth_settings("{}"))
        .await
        .unwrap();
    assert_eq!(
        objects.organization.unwrap().organization_id.as_deref(),
        Some("org-1")
    );
    assert_eq!(recorded(&log), ["org:org-1:false"]);
}

// A falsey org_id falls through to the alias, which resolves to a single row.
#[tokio::test]
async fn alias_used_when_id_absent() {
    let log = log();
    let store = Arc::new(
        RecordingOrgStore::new(Arc::clone(&log)).with_alias_rows(vec![organization_row("org-2")]),
    );
    let lookup = org_lookup(store);
    let world = IdentityWorld::new(Arc::clone(&log));
    let end_users = RecordingEndUsers::new(Arc::clone(&log));
    let resolver = world.resolver();
    let reads = ObjectReads {
        orgs: &lookup,
        identity: &resolver,
        end_users: &end_users,
    };
    let request = ObjectRequest {
        user_id: None,
        user_email: None,
        org_id: Some(String::new()),
        org_alias: Some("alias-1".to_owned()),
        end_user_id: None,
        team_id: None,
        valid_user_email: None,
        user_id_upsert: None,
    };
    let objects = get_objects(&request, &reads, &jwt_auth_settings("{}"))
        .await
        .unwrap();
    assert_eq!(
        objects.organization.unwrap().organization_id.as_deref(),
        Some("org-2")
    );
    assert_eq!(recorded(&log), ["alias:alias-1"]);
}

// The denial's public shape is LiteLLM's 403 auth_error against the user_email parameter.
#[tokio::test]
async fn domain_denied() {
    let log = log();
    let store = Arc::new(
        RecordingOrgStore::new(Arc::clone(&log)).with_org(Some(organization_row("org-1"))),
    );
    let lookup = org_lookup(store);
    let world = IdentityWorld::new(Arc::clone(&log));
    let end_users = RecordingEndUsers::new(Arc::clone(&log));
    let resolver = world.resolver();
    let reads = ObjectReads {
        orgs: &lookup,
        identity: &resolver,
        end_users: &end_users,
    };
    let request = ObjectRequest {
        user_id: Some("a@other.test".to_owned()),
        user_email: Some("a@other.test".to_owned()),
        org_id: Some("org-1".to_owned()),
        org_alias: None,
        end_user_id: None,
        team_id: None,
        valid_user_email: Some(false),
        user_id_upsert: None,
    };
    let settings = jwt_auth_settings(r#"{"user_allowed_email_domain":"example.com"}"#);
    let exception = get_objects(&request, &reads, &settings)
        .await
        .unwrap_err()
        .into_proxy_exception();
    assert_eq!(exception.code, "403");
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param.as_deref(), Some("user_email"));
    assert_eq!(
        exception.message,
        "Email domain not allowed. User email: a@other.test. Allowed domain: example.com"
    );
}

// The organization is read before the denial, and the user read never runs.
#[tokio::test]
async fn domain_after_org_before_user() {
    let log = log();
    let store = Arc::new(
        RecordingOrgStore::new(Arc::clone(&log)).with_org(Some(organization_row("org-1"))),
    );
    let lookup = org_lookup(store);
    let world = IdentityWorld::new(Arc::clone(&log));
    let end_users = RecordingEndUsers::new(Arc::clone(&log));
    let resolver = world.resolver();
    let reads = ObjectReads {
        orgs: &lookup,
        identity: &resolver,
        end_users: &end_users,
    };
    let request = ObjectRequest {
        user_id: Some("user-1".to_owned()),
        user_email: Some("a@other.test".to_owned()),
        org_id: Some("org-1".to_owned()),
        org_alias: None,
        end_user_id: None,
        team_id: None,
        valid_user_email: Some(false),
        user_id_upsert: None,
    };
    let error = get_objects(&request, &reads, &jwt_auth_settings("{}"))
        .await
        .unwrap_err();
    assert_eq!(error.into_proxy_exception().code, "403");
    assert_eq!(recorded(&log), ["org:org-1:false"]);
}

// An explicit upsert argument wins over the setting it would otherwise read.
#[tokio::test]
async fn explicit_upsert_override() {
    let log = log();
    let world = IdentityWorld::new(Arc::clone(&log)).with_user(Ok(None));
    let lookup = org_lookup(Arc::new(RecordingOrgStore::new(Arc::clone(&log))));
    let end_users = RecordingEndUsers::new(Arc::clone(&log));
    let resolver = world.resolver();
    let reads = ObjectReads {
        orgs: &lookup,
        identity: &resolver,
        end_users: &end_users,
    };
    let request = ObjectRequest {
        user_id: Some("a@example.com".to_owned()),
        user_email: Some("a@example.com".to_owned()),
        org_id: None,
        org_alias: None,
        end_user_id: None,
        team_id: None,
        valid_user_email: None,
        user_id_upsert: Some(true),
    };
    let settings = jwt_auth_settings(r#"{"user_id_upsert":false}"#);
    get_objects(&request, &reads, &settings).await.unwrap();
    assert_eq!(
        recorded(&log),
        ["user:a@example.com:a@example.com:a@example.com:true"]
    );
}

// With no override the setting decides, and a rejected email never upserts.
#[tokio::test]
async fn user_upsert_disabled() {
    let log = log();
    let world = IdentityWorld::new(Arc::clone(&log)).with_user(Ok(None));
    let lookup = org_lookup(Arc::new(RecordingOrgStore::new(Arc::clone(&log))));
    let end_users = RecordingEndUsers::new(Arc::clone(&log));
    let resolver = world.resolver();
    let reads = ObjectReads {
        orgs: &lookup,
        identity: &resolver,
        end_users: &end_users,
    };
    let request = ObjectRequest {
        user_id: Some("a@example.com".to_owned()),
        user_email: Some("a@example.com".to_owned()),
        org_id: None,
        org_alias: None,
        end_user_id: None,
        team_id: None,
        valid_user_email: Some(true),
        user_id_upsert: None,
    };
    let settings = jwt_auth_settings(r#"{"user_id_upsert":false}"#);
    get_objects(&request, &reads, &settings).await.unwrap();
    assert_eq!(
        recorded(&log),
        ["user:a@example.com:a@example.com:a@example.com:false"]
    );
}

// With the setting on and the email valid, the upsert decision is true.
#[tokio::test]
async fn upsert_setting_enables() {
    let log = log();
    let world = IdentityWorld::new(Arc::clone(&log)).with_user(Ok(None));
    let lookup = org_lookup(Arc::new(RecordingOrgStore::new(Arc::clone(&log))));
    let end_users = RecordingEndUsers::new(Arc::clone(&log));
    let resolver = world.resolver();
    let reads = ObjectReads {
        orgs: &lookup,
        identity: &resolver,
        end_users: &end_users,
    };
    let request = ObjectRequest {
        user_id: Some("a@example.com".to_owned()),
        user_email: Some("a@example.com".to_owned()),
        org_id: None,
        org_alias: None,
        end_user_id: None,
        team_id: None,
        valid_user_email: Some(true),
        user_id_upsert: None,
    };
    let settings = jwt_auth_settings(r#"{"user_id_upsert":true}"#);
    get_objects(&request, &reads, &settings).await.unwrap();
    assert_eq!(
        recorded(&log),
        ["user:a@example.com:a@example.com:a@example.com:true"]
    );
}

// A domain rejection reaches no user read at all, even with the upsert setting on.
#[tokio::test]
async fn rejected_email_never_upserts() {
    let log = log();
    let world = IdentityWorld::new(Arc::clone(&log));
    let lookup = org_lookup(Arc::new(RecordingOrgStore::new(Arc::clone(&log))));
    let end_users = RecordingEndUsers::new(Arc::clone(&log));
    let resolver = world.resolver();
    let reads = ObjectReads {
        orgs: &lookup,
        identity: &resolver,
        end_users: &end_users,
    };
    let request = ObjectRequest {
        user_id: Some("a@other.test".to_owned()),
        user_email: Some("a@other.test".to_owned()),
        org_id: None,
        org_alias: None,
        end_user_id: None,
        team_id: None,
        valid_user_email: Some(false),
        user_id_upsert: None,
    };
    let settings =
        jwt_auth_settings(r#"{"user_allowed_email_domain":"example.com","user_id_upsert":true}"#);
    get_objects(&request, &reads, &settings).await.unwrap_err();
    assert!(recorded(&log).is_empty());
}

// A fuzzy match rebinds the user id, and the membership is read under the row's own id.
#[tokio::test]
async fn canonical_user_lookup() {
    let log = log();
    let world = IdentityWorld::new(Arc::clone(&log))
        .with_user(Ok(Some(user_row(r#"{"user_id":"canonical-1"}"#))))
        .with_membership(Ok(Some(membership_row(
            r#"{"user_id":"canonical-1","team_id":"team-9"}"#,
        ))));
    let lookup = org_lookup(Arc::new(RecordingOrgStore::new(Arc::clone(&log))));
    let end_users = RecordingEndUsers::new(Arc::clone(&log));
    let resolver = world.resolver();
    let reads = ObjectReads {
        orgs: &lookup,
        identity: &resolver,
        end_users: &end_users,
    };
    let request = ObjectRequest {
        user_id: Some("alias@example.com".to_owned()),
        user_email: Some("alias@example.com".to_owned()),
        org_id: None,
        org_alias: None,
        end_user_id: None,
        team_id: Some("team-9".to_owned()),
        valid_user_email: None,
        user_id_upsert: None,
    };
    let objects = get_objects(&request, &reads, &jwt_auth_settings("{}"))
        .await
        .unwrap();
    assert_eq!(objects.effective_user_id.as_deref(), Some("canonical-1"));
    assert_eq!(objects.membership.unwrap().team_id.as_str(), "team-9");
    assert_eq!(
        recorded(&log),
        [
            "user:alias@example.com:alias@example.com:alias@example.com:false",
            "membership:canonical-1:team-9"
        ]
    );
}

// The end-user read runs after identity and only for a truthy id.
#[tokio::test]
async fn end_user_after_identity() {
    let log = log();
    let world = IdentityWorld::new(Arc::clone(&log))
        .with_user(Ok(Some(user_row(r#"{"user_id":"user-1"}"#))));
    let lookup = org_lookup(Arc::new(RecordingOrgStore::new(Arc::clone(&log))));
    let end_users = RecordingEndUsers::new(Arc::clone(&log))
        .with_row(end_user_row(r#"{"user_id":"eu-1","blocked":false}"#));
    let resolver = world.resolver();
    let reads = ObjectReads {
        orgs: &lookup,
        identity: &resolver,
        end_users: &end_users,
    };
    let request = ObjectRequest {
        user_id: Some("user-1".to_owned()),
        user_email: None,
        org_id: None,
        org_alias: None,
        end_user_id: Some("eu-1".to_owned()),
        team_id: None,
        valid_user_email: None,
        user_id_upsert: None,
    };
    let objects = get_objects(&request, &reads, &jwt_auth_settings("{}"))
        .await
        .unwrap();
    assert_eq!(objects.end_user.unwrap().user_id, "eu-1");
    assert_eq!(
        recorded(&log),
        ["user:user-1:None:user-1:false", "end_user:eu-1"]
    );
}

// A present but empty end-user id is falsey, so the read never runs even with a row scripted.
#[tokio::test]
async fn empty_end_user_id_skips_read() {
    let log = log();
    let world = IdentityWorld::new(Arc::clone(&log))
        .with_user(Ok(Some(user_row(r#"{"user_id":"user-1"}"#))));
    let lookup = org_lookup(Arc::new(RecordingOrgStore::new(Arc::clone(&log))));
    let end_users = RecordingEndUsers::new(Arc::clone(&log))
        .with_row(end_user_row(r#"{"user_id":"eu-1","blocked":false}"#));
    let resolver = world.resolver();
    let reads = ObjectReads {
        orgs: &lookup,
        identity: &resolver,
        end_users: &end_users,
    };
    let request = ObjectRequest {
        user_id: Some("user-1".to_owned()),
        user_email: None,
        org_id: None,
        org_alias: None,
        end_user_id: Some(String::new()),
        team_id: None,
        valid_user_email: None,
        user_id_upsert: None,
    };
    let objects = get_objects(&request, &reads, &jwt_auth_settings("{}"))
        .await
        .unwrap();
    assert!(objects.end_user.is_none());
    assert_eq!(recorded(&log), ["user:user-1:None:user-1:false"]);
}

// A database that could not answer keeps _as_proxy_exception's 503 no_db_connection shape.
#[test]
fn unavailable_user_read_is_503() {
    let error = ProvisioningError::Identity(IdentityLoadError::User(Box::new(
        UserLookupError::Unavailable(Box::new(UserLookupError::NoDatabase)),
    )));
    let exception = error.into_proxy_exception();
    assert_eq!(exception.code, "503");
    assert_eq!(exception.error_type, "no_db_connection");
    assert_eq!(exception.param.as_deref(), Some("None"));
}

// is_database_service_unavailable_error runs before the 401 here too: a membership read that never reached
// a table keeps the same 503 no_db_connection shape, while an ordinary membership failure stays a 401.
#[test]
fn membership_outage_is_503() {
    let error = ProvisioningError::Identity(IdentityLoadError::Membership(Box::new(
        MembershipLoadError::Read(MembershipReadFailure::Access(Box::new(
            DbError::NoDbConnected,
        ))),
    )));
    let exception = error.into_proxy_exception();
    assert_eq!(exception.code, "503");
    assert_eq!(exception.error_type, "no_db_connection");
    assert_eq!(exception.param.as_deref(), Some("None"));
    let ordinary = ProvisioningError::Identity(IdentityLoadError::Membership(Box::new(
        MembershipLoadError::LoadLost,
    )))
    .into_proxy_exception();
    assert_eq!(ordinary.code, "401");
    assert_eq!(ordinary.error_type, "auth_error");
}
