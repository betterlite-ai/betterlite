#![no_main]

use betterlite_server::api::vector_store_routes::inline_account;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let _accepted = inline_account(bytes);
});
