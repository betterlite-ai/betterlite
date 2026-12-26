#![cfg(test)]

use super::Candidates;
use betterlite_router::model_catalog_lookup::alias::{AliasMap, AliasTarget};
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn filters_public_targets_and_their_group_aliases() {
    let mut candidates = Candidates {
        names: vec![
            "internal".to_owned(),
            "alias".to_owned(),
            "other".to_owned(),
        ],
        entries: vec![
            ("public".to_owned(), "internal".to_owned()),
            ("alias".to_owned(), "alias".to_owned()),
            ("other".to_owned(), "other".to_owned()),
        ],
        translation: BTreeMap::from([("internal".to_owned(), "public".to_owned())]),
    };
    assert_eq!(candidates.response_ids(), ["public", "alias", "other"]);
    let aliases = AliasMap::from([
        ("alias".to_owned(), AliasTarget::Name("internal".to_owned())),
        ("other".to_owned(), AliasTarget::Name("visible".to_owned())),
    ]);
    candidates.apply_callbacks(BTreeSet::from(["public".to_owned()]), Some(&aliases));
    assert_eq!(candidates.response_ids(), ["other"]);
    assert_eq!(candidates.names, ["other"]);
}
