#![cfg(test)]

use super::{Outcome, Skills, grants, skill_outcome};
use tokio::sync::OnceCell;

#[test]
fn search_uses_granted_rows_and_limit() {
    let cache = OnceCell::new();
    assert!(grants(&cache, 3).is_err());
    cache.set(vec!["allowed"]).unwrap();
    assert!(grants(&cache, -1).is_err());
    let (rows, count) = grants(&cache, 3).unwrap();
    assert_eq!(rows, ["allowed"]);
    assert_eq!(count, 3);
}

#[test]
fn skill_search_preserves_errors() {
    let unsupported = Skills::UnsupportedProvider {
        reason: "provider".to_owned(),
    };
    assert!(
        matches!(skill_outcome(unsupported), Outcome::NotConfigured { reason } if reason == "provider")
    );
    let failed = Skills::EmbeddingFailed {
        reason: "model".to_owned(),
    };
    assert!(
        matches!(skill_outcome(failed), Outcome::EmbeddingFailed { reason } if reason == "model")
    );
    assert!(
        matches!(skill_outcome(Skills::Hits(Vec::new())), Outcome::Hits(hits) if hits.is_empty())
    );
}
