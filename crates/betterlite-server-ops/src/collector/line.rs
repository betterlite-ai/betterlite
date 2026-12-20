pub const MAX_EVENT_BYTES: usize = 0x0400_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectorFrame<'input> {
    // one newline-terminated record, the delimiter excluded
    Complete(&'input [u8]),
    // bytes held back until the newline arrives in a later read
    Split,
    // the record crossed the limit before its newline: the connection cannot recover
    OverLimit,
}

// asyncio's readline(limit): the newline may land exactly at the limit, and a longer line is a LimitOverrunError.
#[must_use]
pub fn decode_collector_line(input: &[u8], limit: usize) -> CollectorFrame<'_> {
    match input.iter().position(|byte| *byte == b'\n') {
        Some(position) if position <= limit => {
            CollectorFrame::Complete(input.get(..position).unwrap_or_default())
        }
        Some(_) => CollectorFrame::OverLimit,
        None if input.len() > limit => CollectorFrame::OverLimit,
        None => CollectorFrame::Split,
    }
}
