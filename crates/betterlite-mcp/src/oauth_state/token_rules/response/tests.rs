#![cfg(test)]

use super::ProviderFields;

#[test]
fn a_non_object_provider_body_names_the_expected_shape() {
    let Err(error) = serde_json::from_str::<ProviderFields>("[1]") else {
        panic!("an array is not a token endpoint object");
    };
    assert!(
        error
            .to_string()
            .contains("expected the token endpoint's JSON object"),
        "the visitor names what it reads: {error}"
    );
}
