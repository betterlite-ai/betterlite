#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

#[rstest]
#[case::unset("{}", Ok(None))]
#[case::null("{skill_search_embedding_model: null}", Ok(None))]
#[case::empty("{skill_search_embedding_model: ''}", Ok(Some("")))]
#[case::explicit("{skill_search_embedding_model: rank}", Ok(Some("rank")))]
#[case::reference("{skill_search_embedding_model: os.environ/EMBED}", Ok(Some("small")))]
#[case::missing_reference("{skill_search_embedding_model: os.environ/MISSING}", Err(()))]
#[case::invalid("{skill_search_embedding_model: [rank]}", Err(()))]
fn loads_settings(#[case] fields: &str, #[case] expected: Result<Option<&str>, ()>) {
    let lookup = BTreeMap::from([("EMBED".to_owned(), "small".to_owned())]);
    let result = ConfigLoader { lookup }.load(&format!("litellm_settings: {fields}"));
    match expected {
        Ok(model) => assert_eq!(
            result
                .unwrap()
                .sections
                .claude_skill_write
                .skill_search_embedding_model
                .as_deref(),
            model
        ),
        Err(()) => {
            let error = result.unwrap_err();
            assert!(!matches!(error, ConfigError::Unsupported { .. }));
            assert!(error.to_string().contains("skill_search_embedding_model"));
        }
    }
}
