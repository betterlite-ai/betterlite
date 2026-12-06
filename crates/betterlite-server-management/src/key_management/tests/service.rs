#![cfg_attr(
    test,
    expect(
        clippy::too_many_lines,
        reason = "the alias and metadata case enumerates every stamping branch in one scenario, and splitting it would hide the order"
    )
)]

use betterlite_db::identity_rows::Payload;

use super::*;

#[tokio::test]
async fn service_team_validation_before_stamp() {
    let fake = Fake::default();
    let mut data = request(r#"{"key_alias":"svc"}"#);
    let failure = fake
        .service(
            Some(&Teams { exists: true }),
            &mut data,
            &route(&admin(), &principal(true), None),
        )
        .await
        .err()
        .unwrap();
    let (status, detail) = http(&failure);
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        &DetailValue::Text("a service account key needs a team_id in the request body".to_owned())
    );
    assert!(data.base.base.metadata.is_none());
    assert!(fake.steps().is_empty());

    let fake = Fake::default();
    let mut data = request(r#"{"team_id":"team-1"}"#);
    let failure = fake
        .service(None, &mut data, &route(&admin(), &principal(true), None))
        .await
        .err()
        .unwrap();
    let (status, _detail) = http(&failure);
    assert_eq!(status, 400);
    assert!(data.base.base.metadata.is_none());
    assert!(fake.steps().is_empty());
}

async fn service_metadata(text: &str) -> Payload {
    let fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .with_generation(generated("sk-service"));
    let teams = Teams { exists: true };
    let mut data = request(text);
    fake.service(
        Some(&teams),
        &mut data,
        &route(&admin(), &principal(true), None),
    )
    .await
    .unwrap();
    data.base
        .base
        .metadata
        .clone()
        .expect("the route stamps metadata")
        .expect("the stamp is non-null")
}

#[tokio::test]
async fn service_id_alias_uuid_null_and_existing_falsey() {
    let metadata = service_metadata(r#"{"team_id":"team-1","key_alias":"svc"}"#).await;
    assert_eq!(
        metadata.0.get("service_account_id"),
        Some(&JsonData::String("svc".to_owned()))
    );

    let metadata = service_metadata(r#"{"team_id":"team-1"}"#).await;
    let Some(JsonData::String(random)) = metadata.0.get("service_account_id") else {
        panic!("the stamp is a uuid string");
    };
    assert_eq!(random.len(), 36);
    assert_ne!(random.as_str(), "svc");

    let metadata = service_metadata(r#"{"team_id":"team-1","key_alias":""}"#).await;
    let Some(JsonData::String(random)) = metadata.0.get("service_account_id") else {
        panic!("an empty alias stamps a uuid string");
    };
    assert_eq!(random.len(), 36);

    let metadata = service_metadata(
        r#"{"team_id":"team-1","key_alias":"svc","metadata":{"service_account_id":null}}"#,
    )
    .await;
    assert_eq!(
        metadata.0.get("service_account_id"),
        Some(&JsonData::String("svc".to_owned()))
    );

    let metadata = service_metadata(
        r#"{"team_id":"team-1","key_alias":"svc","metadata":{"service_account_id":""}}"#,
    )
    .await;
    assert_eq!(
        metadata.0.get("service_account_id"),
        Some(&JsonData::String(String::new()))
    );

    let metadata = service_metadata(
        r#"{"team_id":"team-1","key_alias":"svc","metadata":{"service_account_id":0}}"#,
    )
    .await;
    assert_eq!(
        metadata.0.get("service_account_id"),
        Some(&JsonData::Number(serde_json::Number::from(0)))
    );

    let metadata = service_metadata(
        r#"{"team_id":"team-1","metadata":{"service_account_id":"existing","other":1}}"#,
    )
    .await;
    assert_eq!(
        metadata.0.get("service_account_id"),
        Some(&JsonData::String("existing".to_owned()))
    );
    assert_eq!(
        metadata.0.get("other"),
        Some(&JsonData::Number(serde_json::Number::from(1)))
    );
}

#[tokio::test]
async fn service_hook_sees_stamp_and_original_owner() {
    let workspace = hook_workspace().await;
    let hook = load(&workspace, "sees_service").await;
    let fake = Fake::default();
    let mut data = request(r#"{"team_id":"team-1","key_alias":"svc","user_id":"owner"}"#);
    let failure = fake
        .service(
            Some(&Teams { exists: true }),
            &mut data,
            &route(&admin(), &principal(true), Some(&hook)),
        )
        .await
        .err()
        .unwrap();
    let (status, detail) = http(&failure);
    assert_eq!(status, 403);
    assert_eq!(detail, &DetailValue::Text("svc|owner".to_owned()));
    assert!(fake.steps().is_empty());
    workspace.service.shutdown().await;
}

#[tokio::test]
async fn service_team_error_tolerated_then_limits_before_policy() {
    let (logs, _guard) = capture(Level::DEBUG);
    let fake = Fake::default()
        .failing_lookup()
        .with_generation(generated("sk-service"));
    let mut data = request(r#"{"team_id":"team-1"}"#);
    fake.service(
        Some(&Teams { exists: true }),
        &mut data,
        &route(&admin(), &principal(true), None),
    )
    .await
    .unwrap();
    assert_eq!(fake.steps(), vec!["team_lookup:team-1", "generate"]);
    assert!(logs.contents().contains("entered /key/generate"));
    assert!(
        logs.contents()
            .contains("Error getting team object in `/key/generate`")
    );

    let fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .failing_team_limits(CaughtFailure::Http {
            status: 429,
            detail: DetailValue::Text("team limit".to_owned()),
        });
    let mut data = request(r#"{"team_id":"team-1"}"#);
    let failure = fake
        .service(
            Some(&Teams { exists: true }),
            &mut data,
            &route(&member("member-1"), &principal(false), None),
        )
        .await
        .err()
        .unwrap();
    let (status, detail) = http(&failure);
    assert_eq!(status, 429);
    assert_eq!(detail, &DetailValue::Text("team limit".to_owned()));
    assert_eq!(fake.steps(), vec!["team_lookup:team-1", "team_limits"]);
}

#[tokio::test]
async fn service_owner_cleared_only_after_policy() {
    let roster =
        r#"{"team_id":"team-1","members_with_roles":[{"user_id":"svc-user","role":"admin"}]}"#;
    let fake = Fake::default().with_team(team(roster));
    let mut data = request(r#"{"team_id":"team-1","user_id":"other"}"#);
    let failure = fake
        .service(
            Some(&Teams { exists: true }),
            &mut data,
            &route(&member("svc-user"), &principal(false), None),
        )
        .await
        .err()
        .unwrap();
    let (status, detail) = http(&failure);
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        &DetailValue::Text("user other is not a member of team team-1".to_owned())
    );
    assert_eq!(data.base.base.user_id, Some(Some("other".to_owned())));
    assert_eq!(fake.steps(), vec!["team_lookup:team-1", "team_limits"]);

    let fake = Fake::default()
        .with_team(team(roster))
        .with_generation(generated("sk-service"));
    let mut data = request(r#"{"team_id":"team-1","user_id":"svc-user"}"#);
    fake.service(
        Some(&Teams { exists: true }),
        &mut data,
        &route(&member("svc-user"), &principal(false), None),
    )
    .await
    .unwrap();
    assert_eq!(fake.calls()[0].user_id, Some(None));
    assert_eq!(
        fake.steps(),
        vec!["team_lookup:team-1", "team_limits", "generate"]
    );
}

#[tokio::test]
async fn service_no_added_project_or_budget_route_check() {
    let fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .with_generation(generated("sk-service"));
    let mut data =
        request(r#"{"team_id":"team-1","project_id":"proj-1","max_budget":-5,"soft_budget":-5}"#);
    fake.service(
        Some(&Teams { exists: true }),
        &mut data,
        &route(&admin(), &principal(true), None),
    )
    .await
    .unwrap();
    assert_eq!(
        fake.steps(),
        vec!["team_lookup:team-1", "team_limits", "generate"]
    );
    assert_eq!(
        data.base.base.max_budget,
        Some(Some(KeyAmount(Decimal::from(-5_i64))))
    );

    let fake = Fake::default();
    let mut data = request(r#"{"project_id":"proj-1","max_budget":-5}"#);
    let error = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .err()
        .unwrap();
    assert!(
        error
            .message
            .starts_with("max_budget must be a non-negative finite number.")
    );
}
