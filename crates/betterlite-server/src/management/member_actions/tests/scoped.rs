use super::{authorized, database::setup};
use axum::http::StatusCode;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::auth_context::AuthContext;
use rstest::rstest;
use std::collections::BTreeMap;

fn caller(user: &str) -> AuthContext {
    let mut fields: BTreeMap<String, JsonData> = serde_json::from_str(
        r#"{"user_role":"internal_user","metadata":{"allow_litellm_changed_by_header":true}}"#,
    )
    .unwrap();
    fields.insert("user_id".to_owned(), JsonData::String(user.to_owned()));
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    AuthContext {
        principal: principal_from_key(
            &auth,
            Projection {
                auth_method: AuthMethod::ApiKey,
                issuer: None,
                subject_fallback: None,
                scopes: &[],
                credential_ref: None,
                network: None,
            },
        ),
    }
}

#[rstest]
#[case::team("admin", StatusCode::OK)]
#[case::org("organization-admin", StatusCode::OK)]
#[case::member("second", StatusCode::FORBIDDEN)]
#[tokio::test]
async fn scope_and_header_attribution(#[case] user: &str, #[case] expected: StatusCode) {
    let (fixture, state, store) = setup().await;
    let client = store.session().await.unwrap();
    client.batch_execute(r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_role) VALUES ('organization-admin','org_admin'); INSERT INTO "LiteLLM_OrganizationTable" (organization_id,organization_alias,budget_id,created_by,updated_by) VALUES ('org','Org','shared','admin','admin'); INSERT INTO "LiteLLM_OrganizationMembership" (organization_id,user_id,user_role) VALUES ('org','organization-admin','org_admin'); UPDATE "LiteLLM_TeamTable" SET organization_id='org' WHERE team_id='team'; INSERT INTO "LiteLLM_VerificationToken" (token,user_id,team_id,models) VALUES ('deleted-token','first','team','{}');"#).await.unwrap();
    let (status, body) = authorized(
        &state,
        "bulk_update",
        r#"{"members":[{"user_id":"first","rpm_limit":12}]}"#,
        caller(user),
    )
    .await;
    assert_eq!(status, expected, "{body}");
    if status == StatusCode::OK {
        let row = client.query_one(r#"SELECT changed_by,updated_values::text FROM "LiteLLM_AuditLog" WHERE object_id='team' AND action='updated'"#, &[]).await.unwrap();
        assert_eq!(row.get::<_, String>(0), "delegate");
        assert!(row.get::<_, String>(1).contains("team_member_budgets"));
    } else {
        assert!(body.contains("urn:litellm:error:forbidden"));
    }
    let (removed_status, removed_body) = authorized(
        &state,
        "bulk_delete",
        r#"{"members":[{"user_id":"first"}]}"#,
        caller(user),
    )
    .await;
    assert_eq!(removed_status, expected, "{removed_body}");
    if removed_status == StatusCode::OK {
        let row = client.query_one(r#"SELECT changed_by FROM "LiteLLM_AuditLog" WHERE object_id='deleted-token' AND action='deleted'"#, &[]).await.unwrap();
        assert_eq!(row.get::<_, String>(0), user);
    }
    drop(client);
    drop(state);
    drop(store);
    fixture.close_async().await.unwrap();
}
