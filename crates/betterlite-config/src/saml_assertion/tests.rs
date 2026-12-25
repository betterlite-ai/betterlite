#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_env::EnvError;
use rstest::rstest;

use crate::loader::ConfigLoader;
use crate::sso::boot_environment;

use super::{
    ALLOWED_EMAIL_DOMAINS_ENV, SAML_ALLOW_UNSOLICITED_ENV, SAML_ATTRIBUTE_EMAIL_ENV,
    SAML_ATTRIBUTE_FIRST_NAME_ENV, SAML_ATTRIBUTE_LAST_NAME_ENV, SAML_ATTRIBUTE_ROLE_ENV,
    SAML_ATTRIBUTE_TEAM_IDS_ENV, SAML_ATTRIBUTE_USER_ID_ENV, SamlAssertionPolicy,
    SamlAttributeOverrides, load_saml_assertion_policy,
};

fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, text)| ((*name).to_owned(), (*text).to_owned()))
        .collect()
}

fn overrides(names: [Option<&str>; 6]) -> SamlAttributeOverrides {
    let [email, user_id, first_name, last_name, role, team_ids] =
        names.map(|name| name.map(str::to_owned));
    SamlAttributeOverrides {
        email,
        user_id,
        first_name,
        last_name,
        role,
        team_ids,
    }
}

#[rstest]
#[case::absent(&[], [None; 6], false)]
#[case::every_override(
    &[
        (SAML_ATTRIBUTE_EMAIL_ENV, "corporateMail"),
        (SAML_ATTRIBUTE_USER_ID_ENV, "employeeNumber"),
        (SAML_ATTRIBUTE_FIRST_NAME_ENV, "given"),
        (SAML_ATTRIBUTE_LAST_NAME_ENV, "family"),
        (SAML_ATTRIBUTE_ROLE_ENV, "proxyRole"),
        (SAML_ATTRIBUTE_TEAM_IDS_ENV, "memberOf"),
    ],
    [Some("corporateMail"), Some("employeeNumber"), Some("given"), Some("family"), Some("proxyRole"), Some("memberOf")],
    false
)]
#[case::empty_overrides_are_unset(
    &[
        (SAML_ATTRIBUTE_EMAIL_ENV, ""),
        (SAML_ATTRIBUTE_USER_ID_ENV, ""),
        (SAML_ATTRIBUTE_FIRST_NAME_ENV, ""),
        (SAML_ATTRIBUTE_LAST_NAME_ENV, ""),
        (SAML_ATTRIBUTE_ROLE_ENV, ""),
        (SAML_ATTRIBUTE_TEAM_IDS_ENV, ""),
    ],
    [None; 6],
    false
)]
#[case::names_keep_their_spaces(&[(SAML_ATTRIBUTE_ROLE_ENV, " role ")], [None, None, None, None, Some(" role "), None], false)]
#[case::unsolicited_true(&[(SAML_ALLOW_UNSOLICITED_ENV, "true")], [None; 6], true)]
#[case::unsolicited_yes(&[(SAML_ALLOW_UNSOLICITED_ENV, " YES ")], [None; 6], true)]
#[case::unsolicited_on(&[(SAML_ALLOW_UNSOLICITED_ENV, "on")], [None; 6], true)]
#[case::unsolicited_one(&[(SAML_ALLOW_UNSOLICITED_ENV, "1")], [None; 6], true)]
#[case::unsolicited_false(&[(SAML_ALLOW_UNSOLICITED_ENV, "false")], [None; 6], false)]
#[case::unsolicited_empty_is_the_default(&[(SAML_ALLOW_UNSOLICITED_ENV, "")], [None; 6], false)]
fn loads_saml_attribute_policy(
    #[case] pairs: &[(&str, &str)],
    #[case] names: [Option<&str>; 6],
    #[case] allow_unsolicited: bool,
) {
    let expected = SamlAssertionPolicy {
        attributes: overrides(names),
        allow_unsolicited,
        email_required: false,
    };

    assert_eq!(
        load_saml_assertion_policy(&environment(pairs)).unwrap(),
        expected
    );
}

#[rstest]
#[case::absent(&[], false)]
#[case::empty_still_counts(&[(ALLOWED_EMAIL_DOMAINS_ENV, "")], true)]
#[case::listed(&[(ALLOWED_EMAIL_DOMAINS_ENV, "example.com,corp.example")], true)]
fn loads_saml_attribute_policy_email_requirement(
    #[case] pairs: &[(&str, &str)],
    #[case] email_required: bool,
) {
    let policy = load_saml_assertion_policy(&environment(pairs)).unwrap();

    assert_eq!(policy.email_required, email_required);
}

#[test]
fn loads_saml_attribute_policy_rejects_a_bad_unsolicited_flag() {
    let error = load_saml_assertion_policy(&environment(&[(SAML_ALLOW_UNSOLICITED_ENV, "maybe")]))
        .unwrap_err();

    assert_eq!(
        error,
        EnvError::Bool {
            name: SAML_ALLOW_UNSOLICITED_ENV.to_owned()
        }
    );
}

#[test]
fn loads_saml_attribute_policy_from_config_environment_variables() {
    let source = "\
environment_variables:
  SAML_ATTRIBUTE_EMAIL: corporateMail
  SAML_ALLOW_UNSOLICITED: \"true\"
";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let policy = load_saml_assertion_policy(&boot_environment(&config, BTreeMap::new())).unwrap();

    assert_eq!(policy.attributes.email.as_deref(), Some("corporateMail"));
    assert!(policy.allow_unsolicited);
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/saml-assertion-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let loaded = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source);
    if let Ok(config) = loaded {
        drop(load_saml_assertion_policy(&boot_environment(
            &config,
            BTreeMap::new(),
        )));
    }
}
