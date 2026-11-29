use std::mem;

use betterlite_core::agents::json::AgentJson;
use betterlite_models::utf8_text::decode_replacing_invalid;

// lines end at LF, CRLF or a lone CR, as the SSE spec says
#[derive(Debug, Default)]
pub struct LineSplitter {
    pub(super) pending: Vec<u8>,
    // a CR that ended the bytes so far; a LF that comes next belongs to the same line break
    trailing_cr: bool,
}

impl LineSplitter {
    #[must_use]
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        for &byte in chunk {
            let after_cr = mem::take(&mut self.trailing_cr);
            if after_cr {
                lines.push(decode_replacing_invalid(&mem::take(&mut self.pending)));
            }
            match byte {
                b'\n' if after_cr => {}
                b'\r' => self.trailing_cr = true,
                b'\n' => lines.push(decode_replacing_invalid(&mem::take(&mut self.pending))),
                other => self.pending.push(other),
            }
        }
        lines
    }

    #[must_use]
    pub fn finish(self) -> Option<String> {
        if self.pending.is_empty() {
            None
        } else {
            Some(decode_replacing_invalid(&self.pending))
        }
    }
}

// Python's str.strip also drops the separators U+001C to U+001F, which Rust does not count as whitespace
#[must_use]
pub fn event_from_line(line: &str) -> Option<AgentJson> {
    let python_space =
        |character: char| character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character);
    let payload = line
        .trim_matches(python_space)
        .strip_prefix("data:")?
        .trim_matches(python_space);
    serde_json::from_str(payload).ok()
}

mod tests;
