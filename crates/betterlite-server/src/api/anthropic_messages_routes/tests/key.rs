use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::pre_call::key::PreCallKey as _;

fn auth_with(fields: BTreeMap<String, JsonData>) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

#[test]
fn the_key_view_exposes_the_team_aliases_and_router_settings() {
    let mut router_settings = BTreeMap::new();
    router_settings.insert(
        "routing_strategy".to_owned(),
        JsonData::String("least-busy".to_owned()),
    );
    let mut aliases = BTreeMap::new();
    aliases.insert("gpt".to_owned(), JsonData::String("deployment".to_owned()));
    let mut fields = BTreeMap::new();
    fields.insert("team_id".to_owned(), JsonData::String("team-1".to_owned()));
    fields.insert("aliases".to_owned(), JsonData::Object(aliases));
    fields.insert(
        "router_settings".to_owned(),
        JsonData::Object(router_settings),
    );
    let key = MessagesKey::new(&auth_with(fields)).unwrap();
    assert_eq!(key.team_id(), Some("team-1"));
    assert_eq!(key.key_aliases().unwrap().get("gpt").unwrap(), "deployment");
    assert_eq!(
        key.key_router_settings()
            .unwrap()
            .get("routing_strategy")
            .unwrap(),
        "least-busy"
    );
}
