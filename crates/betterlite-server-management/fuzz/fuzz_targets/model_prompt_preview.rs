#![no_main]

use betterlite_server_management::model_prompt_preview::decode_prompt_preview;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| drop(decode_prompt_preview(bytes)));
