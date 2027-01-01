#![no_main]

use betterlite_server::app::inference::vector_files::calls::failure::provider_message;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &str| {
    let _message = provider_message(input);
});
