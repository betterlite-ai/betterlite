#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../../src/routes/prompt_tools/corpus.rs"]
mod corpus;
#[path = "../../src/routes/prompt_tools/decode.rs"]
mod decode;

fuzz_target!(|data: &[u8]| {
    corpus::exercise(data);
});
