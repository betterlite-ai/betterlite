#![cfg(test)]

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
#[case::null_rules(r#"{"keyword_tier_rules":null}"#, false)]
fn router_preview_validation_behaviors(#[case] config: &str, #[case] used: bool) {
    let (_, actor) = caller(UserRole::ProxyAdmin, None);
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
