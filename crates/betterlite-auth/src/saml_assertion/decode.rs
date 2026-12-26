use std::collections::BTreeMap;

use betterlite_db::database_url_policy::url_codec::parse_qsl;
use betterlite_models::utf8_text::decode_replacing_invalid;

use super::error::SamlAssertionError;
use crate::resource_hints::permissive_base64::decode_permissive;

pub const MAX_POST_BYTES: usize = 5 * 1024 * 1024;

// read_acs_post_data's dict(parse_qsl(body.decode("utf-8", "replace"))): blanks are dropped and the last duplicate wins
pub fn decode_saml_post(body: &[u8]) -> Result<BTreeMap<String, String>, SamlAssertionError> {
    if body.len() > MAX_POST_BYTES {
        return Err(SamlAssertionError::TooLarge);
    }
    let text = decode_replacing_invalid(body);
    Ok(parse_qsl(&text, false).into_iter().collect())
}

// OneLogin_Saml2_Utils.b64decode is base64.b64decode on a str, which refuses non-ASCII text before it drops other bytes
pub fn decode_saml_response(value: &str) -> Result<Vec<u8>, SamlAssertionError> {
    if !value.is_ascii() {
        return Err(SamlAssertionError::Base64);
    }
    decode_permissive(value.as_bytes()).ok_or(SamlAssertionError::Base64)
}
