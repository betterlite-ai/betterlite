#![no_main]

use betterlite_auth::jwt_claims::TypedValue;
use betterlite_mcp::sso_assertions::assertion::{assertion_from_sso_login, decode_payload};
use betterlite_models::utf8_text::decode_replacing_invalid;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let text = decode_replacing_invalid(bytes);
    let Ok(quoted) = serde_json::to_string(&text) else {
        return;
    };
    let Ok(id_token) = serde_json::from_str::<TypedValue>(&quoted) else {
        return;
    };
    let _assertion = assertion_from_sso_login(Some(&id_token), None);
    let _payload = decode_payload(&text);
});
