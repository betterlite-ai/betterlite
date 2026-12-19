#![cfg(test)]
use super::Op;
use betterlite_oracle_helper_api::helper::Helper as _;
use rstest::rstest;
use serde_json::{Value, json};

#[rstest]
#[case::shape(json!({"operation":"shape","value":"Bearer llm_env_x"}), json!(true))]
#[case::active(json!({"operation":"active","key":{"blocked":true}}), json!(false))]
#[case::envelope(json!({"operation":"envelope","key":{"user_id":"owner"},"presented":"unrelated","identity":{"server_id":"s","subject_type":"user_id","subject":"owner"}}), json!(true))]
#[case::error(json!({"operation":"error","status":401_i32}), json!(true))]
#[case::proxy_code(json!({"operation":"error","code":" 401 "}), json!(true))]
#[case::missing_code(json!({"operation":"error"}), json!(false))]
#[case::http_kind(json!({"operation":"error","status":403_i32,"code":"401"}), json!(false))]
#[case::scrub(json!({"operation":"scrub","admitted":false,"headers":{"oauth2_headers":{},"raw_headers":[["any","llm_session_x"]],"mcp_auth_header":null,"mcp_server_auth_headers":{}}}), json!({"oauth2_headers":{},"raw_headers":[],"mcp_auth_header":null,"mcp_server_auth_headers":{}}))]
fn production_functions(#[case] input: Value, #[case] expected: Value) {
    assert_eq!(Op::decode_and_run(&input).unwrap(), expected);
}
