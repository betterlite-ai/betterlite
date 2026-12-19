#![no_main]

use betterlite_openai::stream::SseParser;
use betterlite_openai::stream::event::parse_event;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| {
    let mut parser = SseParser::default();
    if let Ok(events) = parser.push(bytes) {
        for event in events {
            let _event = parse_event(&event, "fuzz", true);
        }
    }
    let _remainder = parser.finish();
});
