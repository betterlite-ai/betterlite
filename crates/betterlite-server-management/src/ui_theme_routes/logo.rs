use std::path::{Path, PathBuf};
use std::str;

use tokio::fs;

use super::error::ThemeError;

pub const MAX_LOGO_BYTES: usize = 5_242_880;
const MAX_LOGO_READ: usize = 5_242_881;
pub const MAX_REQUEST_BYTES: usize = 6_291_456;
const MAX_HEADER_BYTES: usize = 0x0001_0000;
const MAX_PARTS: usize = 32;
const MAX_BOUNDARY_LEN: usize = 70;

pub const ALLOWED_EXTENSIONS: [&str; 4] = [".png", ".jpg", ".jpeg", ".svg"];
pub const UPLOAD_MESSAGE: &str = "Logo uploaded successfully";
pub const UPLOAD_STATUS: &str = "success";

#[derive(Debug)]
pub struct LogoUpload<'body> {
    pub filename: Option<&'body str>,
    pub content: &'body [u8],
}

pub struct StoredLogo {
    pub filename: String,
    pub path: PathBuf,
}

impl StoredLogo {
    pub fn path_text(&self) -> Result<String, ThemeError> {
        self.path.to_str().map(str::to_owned).ok_or_else(|| {
            ThemeError::Internal("the uploads directory is not valid UTF-8".to_owned())
        })
    }
}

// where one part's headers and content sit, and where the next delimiter search starts
struct PartSpan {
    headers_start: usize,
    headers_end: usize,
    content_start: usize,
    content_end: usize,
    next_cursor: usize,
}

impl PartSpan {
    fn at(body: &[u8], delimiter: &str, closing: &str, cursor: usize) -> Result<Self, ThemeError> {
        let headers_start =
            boundary_position(body, delimiter.as_bytes(), cursor, BoundaryKind::Part)?;
        let empty_headers = body
            .get(headers_start..)
            .is_some_and(|rest| rest.starts_with(b"\r\n"));
        let (headers_end, content_start) = if empty_headers {
            (headers_start, headers_start.saturating_add(2))
        } else {
            let end = find(body, b"\r\n\r\n", headers_start).ok_or(ThemeError::Multipart)?;
            (end, end.saturating_add(4))
        };
        if headers_end.saturating_sub(headers_start) > MAX_HEADER_BYTES {
            return Err(ThemeError::Multipart);
        }
        let content_end = boundary_position(
            body,
            closing.as_bytes(),
            content_start,
            BoundaryKind::Closing,
        )?;
        let next_cursor = content_end
            .saturating_add(2)
            .saturating_add(delimiter.len())
            .saturating_add(2);
        Ok(Self {
            headers_start,
            headers_end,
            content_start,
            content_end,
            next_cursor,
        })
    }
}

// Starlette reads the first form part named file and caps what the route then reads at 5 MiB plus one byte.
pub fn decode_logo_upload<'body>(
    content_type: Option<&str>,
    body: &'body [u8],
) -> Result<LogoUpload<'body>, ThemeError> {
    let boundary = content_type
        .and_then(boundary_parameter)
        .ok_or(ThemeError::Multipart)?;
    let delimiter = format!("--{boundary}");
    let closing = format!("\r\n{delimiter}");
    let mut cursor = 0_usize;
    for _ in 0..MAX_PARTS {
        let part = PartSpan::at(body, &delimiter, &closing, cursor)?;
        let headers = body
            .get(part.headers_start..part.headers_end)
            .ok_or(ThemeError::Multipart)?;
        if let Some(file) = file_part(headers) {
            let content = body
                .get(part.content_start..part.content_end)
                .ok_or(ThemeError::Multipart)?;
            let capped = content.get(..MAX_LOGO_READ).unwrap_or(content);
            return Ok(LogoUpload {
                filename: file.filename,
                content: capped,
            });
        }
        cursor = part.next_cursor;
    }
    Err(ThemeError::Multipart)
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|position| position.saturating_add(from))
}

// a boundary only counts at a line start and when a CRLF or the final "--" follows it
#[derive(Clone, Copy)]
enum BoundaryKind {
    Part,
    Closing,
}

fn boundary_position(
    body: &[u8],
    needle: &[u8],
    from: usize,
    kind: BoundaryKind,
) -> Result<usize, ThemeError> {
    let mut search = from;
    loop {
        let position = find(body, needle, search).ok_or(ThemeError::Multipart)?;
        let after = position.saturating_add(needle.len());
        let rest = body.get(after..).ok_or(ThemeError::Multipart)?;
        match kind {
            BoundaryKind::Part => {
                if rest.starts_with(b"--") {
                    return Err(ThemeError::Multipart);
                }
                if rest.starts_with(b"\r\n") {
                    return Ok(after.saturating_add(2));
                }
                search = after;
            }
            BoundaryKind::Closing => {
                if rest.starts_with(b"\r\n") || rest.starts_with(b"--") {
                    return Ok(position);
                }
                search = position.saturating_add(1);
            }
        }
    }
}

fn boundary_parameter(content_type: &str) -> Option<&str> {
    let mut segments = content_type.split(';');
    if !segments
        .next()?
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
    {
        return None;
    }
    segments.find_map(|segment| {
        let (key, raw) = segment.split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("boundary") {
            return None;
        }
        let value = raw.trim();
        let boundary = value
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(value);
        let valid = !boundary.is_empty()
            && boundary.len() <= MAX_BOUNDARY_LEN
            && !boundary.chars().any(char::is_control);
        valid.then_some(boundary)
    })
}

struct FilePart<'headers> {
    filename: Option<&'headers str>,
}

// the part when it is named file, with the filename absent allowed
fn file_part(headers: &[u8]) -> Option<FilePart<'_>> {
    let text = str::from_utf8(headers).ok()?;
    let mut found_disposition = None;
    for line in text.split("\r\n") {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-disposition") {
            found_disposition = Some(value.trim());
            break;
        }
    }
    let disposition = found_disposition?;
    let mut part_name = None;
    let mut part_filename = None;
    for segment in disposition.split(';').skip(1) {
        let Some((name, value)) = segment.split_once('=') else {
            continue;
        };
        let trimmed = value.trim();
        let cleaned = trimmed
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(trimmed);
        if name.trim().eq_ignore_ascii_case("name") && part_name.is_none() {
            part_name = Some(cleaned);
        }
        if name.trim().eq_ignore_ascii_case("filename") && part_filename.is_none() {
            part_filename = Some(cleaned);
        }
    }
    if part_name != Some("file") {
        return None;
    }
    Some(FilePart {
        filename: part_filename,
    })
}

// Path(filename).suffix.lower(): the final component's extension including its dot
#[must_use]
pub fn lowercase_extension(filename: &str) -> String {
    Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .map_or_else(String::new, |extension| {
            format!(".{}", extension.to_ascii_lowercase())
        })
}

// os.makedirs(upload_dir, exist_ok=True), logo_<uuid4().hex><extension>, then the bounded bytes
pub async fn store_logo(
    directory: &Path,
    extension: &str,
    content: &[u8],
) -> Result<StoredLogo, ThemeError> {
    fs::create_dir_all(directory)
        .await
        .map_err(|error| ThemeError::Internal(format!("the uploads directory failed: {error}")))?;
    let identifier = uuid::Uuid::new_v4().simple().to_string();
    let filename = format!("logo_{identifier}{extension}");
    let path = directory.join(&filename);
    fs::write(&path, content)
        .await
        .map_err(|error| ThemeError::Internal(format!("the logo write failed: {error}")))?;
    Ok(StoredLogo { filename, path })
}
