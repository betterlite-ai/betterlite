#![cfg(test)]

use crate::loader::ConfigLoader;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

#[rstest::rstest]
#[case::absent("general_settings: {}")]
#[case::null("general_settings:\n  enforce_rbac: null")]
#[case::disabled("general_settings:\n  enforce_rbac: false")]
#[test]
fn enforce_rbac_default(#[case] yaml: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap();
    assert!(!config.sections.jwt_team_authorization.enforce_rbac);
}

#[rstest::rstest]
#[case::enabled("true", true)]
#[case::disabled("false", false)]
#[case::empty("", false)]
#[test]
fn enforce_rbac_truthiness(#[case] value: &str, #[case] expected: bool) {
    let lookup = BTreeMap::from([(String::from("RBAC"), value.to_owned())]);
    let config = ConfigLoader { lookup }
        .load("general_settings:\n  enforce_rbac: os.environ/RBAC")
        .unwrap();
    assert_eq!(
        config.sections.jwt_team_authorization.enforce_rbac,
        expected
    );
}

#[test]
fn invalid_rbac_names_the_field() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    assert!(
        loader
            .load("general_settings:\n  enforce_rbac: []")
            .unwrap_err()
            .to_string()
            .contains("enforce_rbac")
    );
    assert!(
        loader
            .load("general_settings:\n  enforce_rbac: os.environ/MISSING")
            .unwrap_err()
            .to_string()
            .contains("enforce_rbac")
    );
}

#[test]
fn literal_rbac_true() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    assert!(
        loader
            .load("general_settings:\n  enforce_rbac: true")
            .unwrap()
            .sections
            .jwt_team_authorization
            .enforce_rbac
    );
}

#[rstest::rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/jwt-team-authorization-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup = BTreeMap::from([(String::from("RBAC"), String::from("true"))]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    assert!(config.sections.jwt_team_authorization.enforce_rbac);
}
