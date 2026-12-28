#![no_main]

use betterlite_openai::edenai_transcription::transform_response as transcription_response;
use betterlite_openai::edenai_videos::usage_with_reported_cost;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut parts = data.splitn(2, |byte| *byte == b'\n');
    let header = parts.next().unwrap_or_default();
    let body = parts.next().unwrap_or_default();
    let content_type = std::str::from_utf8(header).ok();
    let _transcription = transcription_response(body, content_type);
    let _usage = usage_with_reported_cost(None, body);
});
