#![no_main]

use betterlite_router::two_solver_classifier::reply::parse_solver_reply;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _outcome = parse_solver_reply(data);
});
