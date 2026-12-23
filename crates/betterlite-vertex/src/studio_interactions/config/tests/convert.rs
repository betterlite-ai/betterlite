use serde_json::error::Category;

use super::super::convert::via_serde;

#[test]
fn convert_via_serde_round_trips_and_reports_decode_errors() {
    let small: u8 = via_serde(&7_u32).unwrap();
    assert_eq!(small, 7);
    let encoded: Result<u8, serde_json::Error> = via_serde(&300_u32);
    let error = encoded.expect_err("300 does not fit in a byte");
    assert_eq!(error.classify(), Category::Data);
    assert!(
        error
            .to_string()
            .contains("invalid value: integer `300`, expected u8"),
        "{error}"
    );
}
