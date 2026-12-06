#![no_main]

use betterlite_server_ops::callback_replay::records::decode_callback_logs;
use betterlite_server_ops::collector::line::CollectorFrame;
use betterlite_server_ops::collector::line::{MAX_EVENT_BYTES, decode_collector_line};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let limit = data.first().map_or(64, |head| usize::from(*head));
    let framed = decode_collector_line(data, limit);
    let line = match framed {
        CollectorFrame::Complete(line) => Some(line),
        CollectorFrame::Split | CollectorFrame::OverLimit => None,
    };
    let _decoded_line = line.map(decode_callback_logs);
    let _decoded_body = decode_callback_logs(data);
    let _decoded_at_event_limit = decode_collector_line(data, MAX_EVENT_BYTES);
});
