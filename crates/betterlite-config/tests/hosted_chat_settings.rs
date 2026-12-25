#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::hosted_chat_settings::Settings;
use rstest::rstest;

fn success(source: &str, environment: &[(&str, &str)]) -> Settings {
    ConfigLoader {
        lookup: environment
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect::<BTreeMap<_, _>>(),
    }
    .load(source)
    .expect("the config loads")
    .sections
    .hosted_chat_settings
}

#[rstest]
#[case::default(&[], "", false)]
#[case::environment_on(&[("LITELLM_DROP_PARAMS", "true")], "", true)]
#[case::environment_off(&[("LITELLM_DROP_PARAMS", "off")], "", false)]
#[case::environment_empty(&[("LITELLM_DROP_PARAMS", "")], "", false)]
#[case::invalid_environment_turns_on(&[("LITELLM_DROP_PARAMS", "always")], "", true)]
#[case::config_on(&[], "litellm_settings:\n  drop_params: true\n", true)]
#[case::config_off(&[], "litellm_settings:\n  drop_params: false\n", false)]
#[case::config_wins_over_environment(&[("LITELLM_DROP_PARAMS", "true")], "litellm_settings:\n  drop_params: false\n", false)]
fn the_global_drop_flag_is_loaded(
    #[case] environment: &[(&str, &str)],
    #[case] source: &str,
    #[case] expected: bool,
) {
    assert_eq!(success(source, environment).drop_params, expected);
}
