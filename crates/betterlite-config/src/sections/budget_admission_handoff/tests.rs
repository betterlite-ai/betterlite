#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::budget_admission_handoff::{Flags, HandoffFlag, flags};

const FLAGS: [&str; 3] = [
    "disable_budget_reservation",
    "apply_user_budget_to_team_keys",
    "fail_closed_budget_enforcement",
];

fn loaded(source: &str) -> Flags {
    loaded_from(source, &[]).unwrap()
}

fn loaded_from(source: &str, environment: &[(&str, &str)]) -> Result<Flags, ConfigError> {
    let lookup = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let config = ConfigLoader { lookup }.load(source)?;
    Ok(flags(&config))
}

fn with_only(name: &str, value: &str) -> Flags {
    loaded(&format!("general_settings:\n  {name}: {value}\n"))
}

#[rstest]
#[case::absent("model_list: []\n")]
#[case::empty_general_settings("general_settings: {}\n")]
#[case::null_flags(
    "general_settings:\n  disable_budget_reservation: null\n  apply_user_budget_to_team_keys: null\n  fail_closed_budget_enforcement: null\n"
)]
#[case::neighbouring_settings(
    "general_settings:\n  master_key: sk-test\n  disable_prisma_schema_update: true\n"
)]
fn absent_flags(#[case] source: &str) {
    assert_eq!(loaded(source), Flags::default());
}

#[rstest]
#[case::disable_budget_reservation(
    "disable_budget_reservation",
    Flags {
        disable_budget_reservation: HandoffFlag(true),
        apply_user_budget_to_team_keys: HandoffFlag(false),
        fail_closed_budget_enforcement: HandoffFlag(false),
    }
)]
#[case::apply_user_budget_to_team_keys(
    "apply_user_budget_to_team_keys",
    Flags {
        disable_budget_reservation: HandoffFlag(false),
        apply_user_budget_to_team_keys: HandoffFlag(true),
        fail_closed_budget_enforcement: HandoffFlag(false),
    }
)]
#[case::fail_closed_budget_enforcement(
    "fail_closed_budget_enforcement",
    Flags {
        disable_budget_reservation: HandoffFlag(false),
        apply_user_budget_to_team_keys: HandoffFlag(false),
        fail_closed_budget_enforcement: HandoffFlag(true),
    }
)]
fn boolean_flags(#[case] name: &str, #[case] expected: Flags) {
    assert_eq!(with_only(name, "true"), expected, "{name}");
    assert_eq!(with_only(name, "false"), Flags::default(), "{name}");
    for other in FLAGS.into_iter().filter(|other| *other != name) {
        assert_ne!(with_only(other, "true"), expected, "{other}");
    }
}

#[test]
fn boolean_flags_all_set() {
    let source = "general_settings:\n  disable_budget_reservation: true\n  apply_user_budget_to_team_keys: true\n  fail_closed_budget_enforcement: true\n";
    assert_eq!(
        loaded(source),
        Flags {
            disable_budget_reservation: HandoffFlag(true),
            apply_user_budget_to_team_keys: HandoffFlag(true),
            fail_closed_budget_enforcement: HandoffFlag(true),
        }
    );
}

#[rstest]
#[case::on("true", true)]
#[case::one("1", true)]
#[case::yes("yes", true)]
#[case::off("false", false)]
#[case::zero("0", false)]
#[case::empty_counts_as_unset("", false)]
fn disable_reservation_from_the_environment(#[case] value: &str, #[case] expected: bool) {
    let source =
        "general_settings:\n  disable_budget_reservation: os.environ/DISABLE_BUDGET_RESERVATION\n";
    let resolved = loaded_from(source, &[("DISABLE_BUDGET_RESERVATION", value)]).unwrap();
    assert_eq!(resolved.disable_budget_reservation.0, expected);
    assert!(!resolved.apply_user_budget_to_team_keys.0);
}

// how the loader treats a value that is not a boolean under one of the three flags
#[derive(Clone, Copy)]
enum Written {
    // LiteLLM tests the flag with `is True`, so anything else reads as off
    Ignored,
    // the section that owns the flag refuses text it cannot resolve
    Rejected { path: &'static str },
    // no variant of the section's flag type matches, so the document does not deserialize
    Malformed,
}

#[rstest]
#[case::disable_budget_reservation_quoted(
    "disable_budget_reservation",
    "\"true\"",
    Written::Ignored
)]
#[case::disable_budget_reservation_yes("disable_budget_reservation", "\"yes\"", Written::Ignored)]
#[case::disable_budget_reservation_number("disable_budget_reservation", "1", Written::Ignored)]
#[case::disable_budget_reservation_list("disable_budget_reservation", "[true]", Written::Ignored)]
#[case::disable_budget_reservation_mapping(
    "disable_budget_reservation",
    "{enabled: true}",
    Written::Ignored
)]
#[case::apply_user_budget_to_team_keys_quoted(
    "apply_user_budget_to_team_keys",
    "\"true\"",
    Written::Rejected {
        path: "general_settings.apply_user_budget_to_team_keys",
    }
)]
#[case::apply_user_budget_to_team_keys_yes(
    "apply_user_budget_to_team_keys",
    "\"yes\"",
    Written::Rejected {
        path: "general_settings.apply_user_budget_to_team_keys",
    }
)]
#[case::apply_user_budget_to_team_keys_float(
    "apply_user_budget_to_team_keys",
    "0.0",
    Written::Malformed
)]
#[case::apply_user_budget_to_team_keys_mapping(
    "apply_user_budget_to_team_keys",
    "{enabled: true}",
    Written::Malformed
)]
#[case::fail_closed_budget_enforcement_quoted(
    "fail_closed_budget_enforcement",
    "\"true\"",
    Written::Rejected {
        path: "general_settings.fail_closed_budget_enforcement",
    }
)]
#[case::fail_closed_budget_enforcement_number(
    "fail_closed_budget_enforcement",
    "1",
    Written::Rejected {
        path: "general_settings.fail_closed_budget_enforcement",
    }
)]
#[case::fail_closed_budget_enforcement_list(
    "fail_closed_budget_enforcement",
    "[true]",
    Written::Rejected {
        path: "general_settings.fail_closed_budget_enforcement",
    }
)]
fn string_true_is_not_boolean_true(
    #[case] name: &str,
    #[case] value: &str,
    #[case] written: Written,
) {
    let source = format!("general_settings:\n  {name}: {value}\n");
    let result = loaded_from(&source, &[]);
    match written {
        Written::Ignored => assert_eq!(result.unwrap(), Flags::default(), "{name}: {value}"),
        Written::Rejected { path } => {
            let error = result.unwrap_err();
            assert!(
                matches!(&error, ConfigError::InvalidScalar { path: invalid, .. } if invalid == path),
                "{name}: {value}: {error}"
            );
        }
        Written::Malformed => {
            let error = result.unwrap_err();
            assert!(
                matches!(&error, ConfigError::Yaml { .. }),
                "{name}: {value}: {error}"
            );
        }
    }
}

#[test]
fn environment_failure_names_the_setting() {
    let source =
        "general_settings:\n  disable_budget_reservation: os.environ/DISABLE_BUDGET_RESERVATION\n";
    let missing = loaded_from(source, &[]).unwrap_err();
    assert!(matches!(
        &missing,
        ConfigError::MissingEnvironment { variable, .. } if variable == "DISABLE_BUDGET_RESERVATION"
    ));
    let unreadable =
        loaded_from(source, &[("DISABLE_BUDGET_RESERVATION", "sometimes")]).unwrap_err();
    assert_eq!(
        unreadable.to_string(),
        "environment variable DISABLE_BUDGET_RESERVATION must be a bool"
    );
}
