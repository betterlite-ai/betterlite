#![no_main]

use betterlite_router::jev_classifier::wire::parse_verdict;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _outcome = parse_verdict(bytes);
});
