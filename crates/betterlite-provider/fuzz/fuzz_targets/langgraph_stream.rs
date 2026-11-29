#![no_main]

use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_provider::langgraph_stream::UuidV4;
use betterlite_provider::langgraph_stream::iterator::parse_sse_line;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let line = decode_replacing_invalid(bytes);
    let _outcome = parse_sse_line(&line, "langgraph/agent", &UuidV4);
});
