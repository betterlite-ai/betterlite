#![no_main]

use betterlite_server::app::pass_through::decode_unreserved;
use libfuzzer_sys::fuzz_target;
use percent_encoding::percent_decode_str;

fuzz_target!(|path: &str| {
    let plain = decode_unreserved(path);
    assert!(plain.len() <= path.len());
    let decoded: Vec<u8> = percent_decode_str(&plain).collect();
    assert_eq!(decoded, percent_decode_str(path).collect::<Vec<u8>>());
});
