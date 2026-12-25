#![cfg(test)]

use betterlite_config::sections::router_weights::Group;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::decode;

#[rstest]
#[case::whole("1", "3", 1.0_f64, 3.0_f64)]
#[case::tiny_share("1", "1099511627776", 1.0_f64, 1_099_511_627_776.0_f64)]
#[case::overflow("1e308", "1e308", 1e308_f64, 1e308_f64)]
#[case::zero("0", "1", 0.0_f64, 1.0_f64)]
fn scoped_weights_decode_into_their_group(
    #[case] first: &str,
    #[case] second: &str,
    #[case] first_weight: f64,
    #[case] second_weight: f64,
) {
    let body = format!(r#"{{"weights":{{"g":{{"a":{first},"b":{second}}}}}}}"#);
    let settings = serde_json::from_str(&body).unwrap();
    let groups = decode(&settings).unwrap().unwrap();
    let expected = Group::from([
        (String::from("a"), first_weight),
        (String::from("b"), second_weight),
    ]);
    assert_eq!(groups["g"], expected);
}

#[test]
fn no_settings_decode_to_no_weights() {
    assert_eq!(decode(&Json::Null).unwrap(), None);
}
