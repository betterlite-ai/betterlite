use betterlite_db::budget_permission_rows::JsonData;

use crate::team_create::error::TeamCreateError;

use super::postgres::{
    Fakes, Fixture, SELECT_ALIAS_CREATED, SELECT_ALIASES, SELECT_MODEL_ID, SELECT_ROUTER,
    SELECT_TEAM_JSON, case, decoded_json,
};
use super::support::{admin, cipher, ordinary, request};

pub(super) async fn more_rows() {
    Box::pin(text_array_columns_keep_their_values()).await;
    Box::pin(supplied_router_settings_are_stored()).await;
    Box::pin(second_alias_gets_its_own_row()).await;
    Box::pin(existing_team_id_is_refused()).await;
    Box::pin(organization_ceiling_is_enforced()).await;
    Box::pin(all_proxy_grant_is_admin_only()).await;
    Box::pin(empty_actor_alias_uses_the_proxy_admin_name()).await;
}

async fn text_array_columns_keep_their_values() {
    let fixture = Fixture::open().await;
    let team = request(
        r#"{"team_id":"array-team","admins":["alpha"],"members":["member-a"],"models":["gpt-4"],"policies":["policy-a"]}"#,
    );
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let stored: String = fixture
        .database
        .one(SELECT_TEAM_JSON, &[&"array-team"])
        .await;
    let JsonData::Object(fields) = decoded_json(&stored) else {
        panic!("the team row is an object");
    };
    for (name, value) in [
        ("admins", "alpha"),
        ("members", "member-a"),
        ("models", "gpt-4"),
        ("policies", "policy-a"),
    ] {
        assert_eq!(
            fields.get(name),
            Some(&JsonData::Array(vec![JsonData::String(String::from(
                value
            ))])),
            "{name}: {fields:?}"
        );
    }
    fixture.close().await;
}

async fn supplied_router_settings_are_stored() {
    let fixture = Fixture::open().await;
    let team = request(r#"{"team_id":"router-set-team","router_settings":{"num_retries":2}}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let stored: Option<String> = fixture
        .database
        .optional(SELECT_ROUTER, &[&"router-set-team"])
        .await;
    let JsonData::Object(settings) = decoded_json(&stored.expect("a router_settings column"))
    else {
        panic!("router_settings is an object");
    };
    assert_eq!(
        settings.get("num_retries"),
        Some(&JsonData::Number(serde_json::Number::from(2_i64))),
        "{settings:?}"
    );
    fixture.close().await;
}

async fn second_alias_gets_its_own_row() {
    let fixture = Fixture::open().await;
    let first =
        request(r#"{"team_id":"first-alias-team","model_aliases":{"gpt-4":"deployment-a"}}"#);
    let second =
        request(r#"{"team_id":"second-alias-team","model_aliases":{"gpt-4":"deployment-b"}}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&first, &caller, &crypto, &fakes))
        .await
        .expect("the first create");
    fixture
        .run_case(&case(&second, &caller, &crypto, &fakes))
        .await
        .expect("the second create");
    let model_id: i64 = fixture
        .database
        .optional(SELECT_MODEL_ID, &[&"second-alias-team"])
        .await
        .expect("the second team points at its alias row");
    let id = i32::try_from(model_id).expect("the alias row id");
    let aliases: String = fixture.database.one(SELECT_ALIASES, &[&id]).await;
    assert!(aliases.contains("deployment-b"), "{aliases}");
    assert!(!aliases.contains("deployment-a"), "{aliases}");
    fixture.close().await;
}

async fn existing_team_id_is_refused() {
    let fixture = Fixture::open().await;
    let team = request(r#"{"team_id":"taken-team"}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the first create");
    let error = fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .unwrap_err();
    let (status, message) = match &error {
        TeamCreateError::Http { status, message } => (*status, message.clone()),
        TeamCreateError::NoDatabase | TeamCreateError::Failure(_) => {
            panic!("expected an HTTPException, got {error:?}")
        }
    };
    assert_eq!(status, 400);
    assert!(
        message.contains("Team id = taken-team already exists"),
        "{message}"
    );
    fixture.close().await;
}

async fn organization_ceiling_is_enforced() {
    let fixture = Fixture::open().await;
    fixture
        .database
        .exec(
            r#"INSERT INTO "LiteLLM_BudgetTable" ("budget_id","max_budget","created_by","updated_by") VALUES ('org-budget',100,'seed','seed')"#,
            super::postgres::NO_PARAMETERS,
        )
        .await;
    fixture
        .database
        .exec(
            r#"INSERT INTO "LiteLLM_OrganizationTable" ("organization_id","organization_alias","budget_id","models","created_by","updated_by") VALUES ('org-1','org-one','org-budget',ARRAY[]::TEXT[],'seed','seed')"#,
            super::postgres::NO_PARAMETERS,
        )
        .await;
    let team = request(r#"{"team_id":"org-team","organization_id":"org-1","max_budget":200}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    let error = fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .unwrap_err();
    let (status, message) = match &error {
        TeamCreateError::Http { status, message } => (*status, message.clone()),
        TeamCreateError::NoDatabase | TeamCreateError::Failure(_) => {
            panic!("expected an HTTPException, got {error:?}")
        }
    };
    assert_eq!(status, 400);
    assert!(message.contains("max_budget"), "{message}");
    fixture.close().await;
}

async fn all_proxy_grant_is_admin_only() {
    let fixture = Fixture::open().await;
    let team = request(
        r#"{"team_id":"grant-team","object_permission":{"mcp_servers":["all-proxy-mcpservers"]}}"#,
    );
    let fakes = Fakes::new();
    let crypto = cipher();
    let error = fixture
        .run_case(&case(&team, &ordinary("creator"), &crypto, &fakes))
        .await
        .unwrap_err();
    let (status, message) = match &error {
        TeamCreateError::Http { status, message } => (*status, message.clone()),
        TeamCreateError::NoDatabase | TeamCreateError::Failure(_) => {
            panic!("expected an HTTPException, got {error:?}")
        }
    };
    assert_eq!(status, 403);
    assert!(message.contains("Only a proxy admin"), "{message}");
    let allowed = request(
        r#"{"team_id":"grant-team-admin","object_permission":{"mcp_servers":["all-proxy-mcpservers"]}}"#,
    );
    fixture
        .run_case(&case(&allowed, &admin(), &crypto, &fakes))
        .await
        .expect("a proxy admin may grant the sentinel");
    fixture.close().await;
}

// created_by/updated_by fall back to the proxy admin name when the caller has an empty user id
async fn empty_actor_alias_uses_the_proxy_admin_name() {
    let fixture = Fixture::open().await;
    let team =
        request(r#"{"team_id":"anonymous-alias-team","model_aliases":{"gpt-4":"deployment-c"}}"#);
    let anonymous = super::support::caller(r#"{"user_id":"","user_role":"proxy_admin"}"#);
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &anonymous, &crypto, &fakes))
        .await
        .expect("the create");
    let model_id: i64 = fixture
        .database
        .optional(SELECT_MODEL_ID, &[&"anonymous-alias-team"])
        .await
        .expect("the alias row");
    let id = i32::try_from(model_id).expect("the alias row id");
    let created_by: String = fixture.database.one(SELECT_ALIAS_CREATED, &[&id]).await;
    assert_eq!(created_by, "litellm_proxy_admin");
    fixture.close().await;
}
