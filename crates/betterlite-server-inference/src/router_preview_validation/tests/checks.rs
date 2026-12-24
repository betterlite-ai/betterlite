#![cfg(test)]

use super::preview::{
    Access, authorize, availability,
    calls::scoped_actor,
    error::Error,
    fixtures::{Teams, call, catalog},
    parse, validate,
};
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::model_write_fields::error::Detail;
use rstest::rstest;
use std::collections::BTreeMap;

fn caller(role: UserRole, key_team: Option<&str>) -> TeamCaller {
    let mut fields = BTreeMap::from([
        ("user_id".to_owned(), JsonData::String("me".to_owned())),
        ("user_role".to_owned(), JsonData::String(role.to_string())),
    ]);
    if let Some(id) = key_team {
        fields.insert("team_id".to_owned(), JsonData::String(id.to_owned()));
    }
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    TeamCaller::try_from(&key).unwrap()
}

#[rstest]
#[case::proxy(UserRole::ProxyAdmin, None, None, 200)]
#[case::member(UserRole::InternalUser, Some("t"), Some("t"), 200)]
#[case::unscoped(UserRole::Team, None, Some("t"), 200)]
#[case::ui(UserRole::Team, Some(UI_TEAM_ID), Some("t"), 200)]
#[case::admin(UserRole::Team, None, Some("admin"), 200)]
#[case::org(UserRole::OrgAdmin, Some("t"), Some("t"), 200)]
#[case::wrong_team(UserRole::InternalUser, Some("x"), Some("t"), 403)]
#[case::no_team(UserRole::Team, None, None, 403)]
#[case::revoked(UserRole::Customer, None, Some("t"), 403)]
#[case::unknown(UserRole::Team, None, Some("missing"), 400)]
#[case::blocked(UserRole::Team, None, Some("blocked"), 403)]
#[case::opt_in(UserRole::Team, None, Some("closed"), 403)]
#[tokio::test]
async fn router_preview_validation_behaviors(
    #[case] role: UserRole,
    #[case] key: Option<&str>,
    #[case] id: Option<&str>,
    #[case] status: u16,
) {
    let actor = caller(role, key);
    let access = authorize(&actor, id, Some(&Teams)).await;
    assert_eq!(
        access
            .as_ref()
            .map_or_else(|error| error.rejection().status.as_u16(), |_| 200),
        status
    );
    if id == Some("admin") {
        assert!(matches!(access, Ok(Access::TeamAdmin)));
    }
    if let Ok(Access::Member(team)) = &access {
        let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
        let (_, kwargs) = scoped_actor(&auth, team).unwrap();
        assert!(
            serde_json::to_string(&kwargs)
                .unwrap()
                .contains(r#""team_id":"t""#)
        );
    }
    assert!(validate(serde_json::from_str("{}").unwrap()).valid);
    let invalid = validate(serde_json::from_str(r#"{"semantic_keyword_matching":true}"#).unwrap());
    assert!(!invalid.valid);
    let reason = invalid.error.unwrap();
    assert!(reason.contains("Value error, embedding_model is required"));
}

#[rstest]
#[case::v2("heuristic_v2", 0)]
#[case::capability("capability", 1)]
#[case::fuse("llm_v2", 2)]
#[case::custom("heuristic", 3)]
#[tokio::test]
async fn router_preview_validation_boundaries(#[case] classifier: &str, #[case] index: usize) {
    let actor = caller(UserRole::InternalUser, Some("t"));
    let access = authorize(&actor, Some("t"), Some(&Teams)).await.unwrap();
    let config = format!(r#"{{"classifier_type":"{classifier}","tier_definitions":[]}}"#);
    let mut rows = catalog(&config).unwrap().unwrap();
    let request = parse(br#"{"team_id":"t","saved_model_id":"saved"}"#).unwrap();
    let view = availability(&actor, &access, &request, Some(&rows), None).unwrap();
    assert!(view.allowances[index].used_by_this_router);
    let used = view
        .allowances
        .iter()
        .filter(|slot| slot.used_by_this_router);
    assert_eq!(used.count(), 1);
    assert!(
        view.allowances
            .iter()
            .all(|slot| slot.available && slot.limit.is_none() && slot.remaining.is_none())
    );
    assert!(view.error.is_none());
    let rejected = |mode: &Access, entries: Option<&[_]>| {
        availability(&actor, mode, &request, entries, None)
            .unwrap_err()
            .rejection()
            .status
    };
    assert_eq!(rejected(&access, None), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(rejected(&access, Some(&[])), StatusCode::NOT_FOUND);
    rows[0].created_by = None;
    assert_eq!(rejected(&access, Some(&rows)), StatusCode::FORBIDDEN);
    availability(&actor, &Access::TeamAdmin, &request, Some(&rows), None).unwrap();
    rows[0].team_id = None;
    assert_eq!(
        rejected(&Access::TeamAdmin, Some(&rows)),
        StatusCode::FORBIDDEN
    );
    availability(&actor, &Access::Proxy, &request, Some(&rows), None).unwrap();
}

mod tuning {
    use super::{Access, JsonData, UserRole, availability, caller, catalog, parse, rstest};
    use betterlite_models::key_digest::hashing::hash_token;
    use std::collections::BTreeMap;

    #[rstest]
    #[case::original(r#"{"code_keywords":["a, b","c"]}"#, false)]
    #[case::changed(r#"{"code_keywords":["d"]}"#, true)]
    #[case::reset("{}", true)]
    #[case::explicit(r#"{"classifier_type":"heuristic","code_keywords":["d"]}"#, true)]
    #[case::other(r#"{"classifier_type":"capability"}"#, false)]
    #[case::invalid(r#"{"semantic_keyword_matching":true}"#, false)]
    fn router_preview_validation_behaviors(#[case] config: &str, #[case] used: bool) {
        let actor = caller(UserRole::ProxyAdmin, None);
        let rows = catalog(config).unwrap();
        let request = parse(br#"{"saved_model_id":"saved"}"#).unwrap();
        let digest = hash_token(r#"{"code_keywords":["a, b","c"]}"#);
        let baseline = JsonData::Object(BTreeMap::from([(
            "db:saved".to_owned(),
            JsonData::String(digest),
        )]));
        let tuned = |record| {
            availability(&actor, &Access::Proxy, &request, rows.as_deref(), record)
                .unwrap()
                .allowances[4]
                .used_by_this_router
        };
        assert_eq!(tuned(Some(&baseline)), used);
        assert!(!tuned(None));
    }
}

mod calls {
    use super::{Detail, StatusCode, call, rstest};
    #[rstest]
    #[case::plugin(r#"{"plugins":[]}"#, 422)]
    #[case::classifier_plugin(r#"{"classifier_plugin":{}}"#, 422)]
    #[case::limited(
        r#"{"semantic_keyword_matching":true,"embedding_model":"allowed"}"#,
        200
    )]
    #[case::free(r#"{"tiers":{"SIMPLE":"x"},"context_compaction":{"model":"x"}}"#, 200)]
    #[case::embedding(r#"{"semantic_keyword_matching":true,"embedding_model":"x"}"#, 403)]
    #[case::llm(
        r#"{"classifier_type":"llm","classifier_llm_config":{"model":"x"}}"#,
        403
    )]
    #[case::throttled(
        r#"{"classifier_type":"jev","jev_classifier_config":{"deployment_name":"allowed"}}"#,
        400
    )]
    #[case::evaluation(r#"{"classifier_type":"jev"}"#, 403)]
    #[case::over(
        r#"{"classifier_type":"llm","classifier_llm_config":{"model":"allowed"}}"#,
        400
    )]
    #[tokio::test]
    async fn router_preview_validation_boundaries(#[case] text: &str, #[case] status: u16) {
        let result = call(
            text,
            text.contains("jev") || text.contains("embedding_model"),
        )
        .await;
        if status == 200 {
            result.unwrap();
            return;
        }
        let rejection = result.unwrap_err().rejection();
        assert_eq!(rejection.status.as_u16(), status);
        if rejection.status == StatusCode::BAD_REQUEST {
            let Detail::Proxy(error) = rejection.detail else {
                panic!("missing proxy error")
            };
            assert_eq!(error.error_type, "budget_exceeded");
            assert_eq!(error.code, "400");
            assert_eq!(error.param, None);
            assert_eq!(
                error.message.contains("JEV Test Routing"),
                text.contains("jev")
            );
        }
    }
}

mod parser {
    use super::{Error, StatusCode, Teams, UserRole, authorize, caller, parse};
    use tokio::time::{Duration, timeout};
    #[tokio::test]
    async fn router_preview_validation_boundaries() {
        let mut bytes = b"{}".to_vec();
        bytes.resize(1_048_576, b' ');
        parse(&bytes).unwrap();
        bytes.push(b' ');
        assert!(matches!(parse(&bytes), Err(Error::TooLarge)));
        assert!(matches!(parse(b"{"), Err(Error::Json(_))));
        let actor = caller(UserRole::Team, None);
        let missing = authorize(&actor, Some("t"), None).await.unwrap_err();
        assert_eq!(
            missing.rejection().status,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        let read = authorize(&actor, Some("pending"), Some(&Teams));
        assert!(timeout(Duration::from_millis(10), read).await.is_err());
    }
}
