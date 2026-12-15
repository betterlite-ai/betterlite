#![no_main]

use betterlite_server_management::cli_login_flow::{decode_cli_complete_form, decode_cli_flow};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    drop(decode_cli_flow(bytes));
    drop(decode_cli_complete_form(bytes));
});
