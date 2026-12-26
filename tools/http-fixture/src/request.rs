use std::io::ErrorKind;
use std::io::Read;

use crate::error::FixtureError;

pub struct Request {
    pub line: String,
    pub head: String,
    pub body: String,
}

// the body as sent, for a client that uploads bytes that are not text, such as a gzipped batch
pub struct RawRequest {
    pub line: String,
    pub head: String,
    pub body: Vec<u8>,
}

pub fn read_request<Stream>(stream: &mut Stream) -> Result<Request, FixtureError>
where
    Stream: Read,
{
    let raw = read_raw_request(stream)?;
    Ok(Request {
        line: raw.line,
        head: raw.head,
        body: String::from_utf8(raw.body)?,
    })
}

pub fn read_raw_request<Stream>(stream: &mut Stream) -> Result<RawRequest, FixtureError>
where
    Stream: Read,
{
    let mut raw_head = Vec::new();
    while !raw_head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).map_err(|error| {
            if raw_head.is_empty() && error.kind() == ErrorKind::UnexpectedEof {
                FixtureError::NoRequest
            } else {
                FixtureError::Io(error)
            }
        })?;
        raw_head.extend_from_slice(&byte);
    }
    let head = String::from_utf8(raw_head)?;
    let mut body = vec![0; content_length(&head)?];
    stream.read_exact(&mut body)?;
    Ok(RawRequest {
        line: head.lines().next().unwrap_or_default().to_owned(),
        head,
        body,
    })
}

fn content_length(head: &str) -> Result<usize, FixtureError> {
    for line in head.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            return Ok(value.trim().parse()?);
        }
    }
    Ok(0)
}

mod tests;
