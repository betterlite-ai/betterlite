#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::ConfigLoader;

#[rstest]
#[case::absent("",[false;4])]
#[case::enabled(include_str!("../../../fuzz/corpus/config_yaml/responses-ws-auth-enabled"),[true;4])]
#[case::jwt("general_settings: {enable_jwt_auth: true}",[true,false,false,false])]
#[case::oauth("general_settings: {enable_oauth2_auth: true}",[false,true,false,false])]
#[case::proxy("general_settings: {enable_oauth2_proxy_auth: true}",[false,false,true,false])]
#[case::custom("general_settings: {custom_auth_run_common_checks: true}",[false,false,false,true])]
fn loads_settings(#[case] source: &str, #[case] expected: [bool; 4]) {
    let sections = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
    .sections;
    let settings = sections.responses_ws_auth.modes;
    assert_eq!(
        [
            settings.enable_jwt_auth.0,
            settings.enable_oauth2_auth.0,
            settings.enable_oauth2_proxy_auth.0,
            sections.custom_auth.run_common_checks
        ],
        expected
    );
}
