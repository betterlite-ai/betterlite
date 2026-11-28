#![no_main]
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_server::pass_through_logging::tinyfish::sse::{run_id_from_sse_lines, split_lines};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(run_id_from_sse_lines(&split_lines(
        &decode_replacing_invalid(bytes),
    )));
});
