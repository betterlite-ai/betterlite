#![cfg(test)]

use super::CredentialSource;
use rstest::rstest;

#[rstest]
#[case::stored(CredentialSource::GatewayStored, "gateway_stored")]
#[case::supplied(CredentialSource::CallerSupplied, "caller_supplied")]
fn source_wire(#[case] source: CredentialSource, #[case] wire: &str) {
    assert_eq!(
        serde_json::to_string(&source).unwrap(),
        format!("\"{wire}\"")
    );
    assert_eq!(
        serde_json::from_str::<CredentialSource>(&format!("\"{wire}\"")).unwrap(),
        source
    );
}
