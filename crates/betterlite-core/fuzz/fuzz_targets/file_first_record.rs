#![no_main]
use std::hint::black_box;
use std::io::Cursor;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_batch_guardrails::record_json::RecordJson;
use betterlite_core::api::file_upload_routing::first_record::{
    decode_file_first_record, first_stream_record, record_model,
};
use libfuzzer_sys::fuzz_target;
fuzz_target!(|bytes: &[u8]| {
    if let Ok(Some(RecordJson::Object(members))) =
        decode_file_first_record(bytes, &ApiLimits::default())
    {
        black_box(record_model(&members));
    }
    drop(first_stream_record(&mut Cursor::new(bytes)));
});
