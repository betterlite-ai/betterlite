#![cfg(test)]

use super::preview::{
    Access, Request, authorize, availability,
    calls::scoped_actor,
    error::PreviewError,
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

fn caller(role: UserRole, key_team: Option<&str>) -> (UserAPIKeyAuth, TeamCaller) {
    let mut fields = BTreeMap::from([
        ("user_id".to_owned(), JsonData::String("me".to_owned())),
        ("user_role".to_owned(), JsonData::String(role.to_string())),
    ]);
    if let Some(id) = key_team {
        fields.insert("team_id".to_owned(), JsonData::String(id.to_owned()));
    }
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let actor = TeamCaller::try_from(&key).unwrap();
    (key, actor)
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
    let (auth, actor) = caller(role, key);
    let access = authorize(&actor, id, Some(&Teams)).await;
    assert_eq!(
        access
            .as_ref()
            .map_or_else(|error| error.rejection().status.as_u16(), |_| 200),
        status
    );
    if status != 200 {
        return;
    }
    if role == UserRole::ProxyAdmin {
        assert!(matches!(access, Ok(Access::Proxy)));
    } else if id == Some("admin") {
        assert!(matches!(access, Ok(Access::TeamAdmin)));
    } else {
        let Access::Member(team) = access.unwrap() else {
            panic!("expected scoped member access")
        };
        let (scoped, kwargs) = scoped_actor(&auth, &team).unwrap();
        let identity = TeamCaller::try_from(&scoped).unwrap();
        assert_eq!(identity.user_id, actor.user_id);
        assert_eq!(identity.user_role, actor.user_role);
        assert_eq!(identity.team_id.as_deref(), id);
        let encoded = serde_json::to_string(&kwargs).unwrap();
        assert!(encoded.contains(r#""team_id":"t""#));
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
    let (_, actor) = caller(UserRole::InternalUser, Some("t"));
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
    let (_, proxy) = caller(UserRole::ProxyAdmin, None);
    let grant = authorize(&proxy, None, None).await.unwrap();
    availability(&proxy, &grant, &request, Some(&rows), None).unwrap();
}
#[path = "checks/calls.rs"]
mod calls;
#[path = "checks/parser.rs"]
mod parser;
#[path = "checks/tuning.rs"]
mod tuning;
