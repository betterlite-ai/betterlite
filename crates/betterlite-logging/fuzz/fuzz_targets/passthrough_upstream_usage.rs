#![no_main]

use betterlite_logging::passthrough_logging_state::usage::{
    parse_response_cost, parse_total_tokens,
};
use betterlite_models::utf8_text::decode_replacing_invalid;
use libfuzzer_sys::fuzz_target;

const MAX_BYTES: usize = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    let Some(bytes) = data.get(..data.len().min(MAX_BYTES)) else {
        return;
    };
    let text = decode_replacing_invalid(bytes);
    let _cost = parse_response_cost(Some(&text));
    let _tokens = parse_total_tokens(Some(&text));
});
