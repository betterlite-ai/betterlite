#![no_main]

use betterlite_openai::edenai_transcription::transform_response as transcription_response;
use betterlite_openai::edenai_videos::usage_with_reported_cost;
use libfuzzer_sys::fuzz_target;

const CONTENT_TYPES: [Option<&str>; 5] = [
    Some("application/json"),
    Some("application/json; charset=utf-8"),
    Some("text/plain"),
    Some("Application/JSON"),
    None,
];

fuzz_target!(|data: &[u8]| {
    let Some((tag, body)) = data.split_first() else {
        return;
    };
    let content_type = CONTENT_TYPES[usize::from(*tag) % CONTENT_TYPES.len()];
    let _transcription = transcription_response(body, content_type);
    let _usage = usage_with_reported_cost(None, body);
});
