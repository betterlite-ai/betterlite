use std::fmt::Write as _;

use axum::http::{HeaderMap, header};
use axum::response::Response;
use betterlite_mcp::gateway_authorize::reply::{FlowCookie, FlowCookieDeletion};
use betterlite_mcp::oauth_state::state_cookie::{ClearCookie, SameSite};

use super::append_named;

const COOKIE_LEGAL: &str = "!#$%&'*+-.^_`|~:";
const COOKIE_UNESCAPED: &str = " ()/<=>?@[]{}";

pub(crate) fn cookie_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    let Some(value) = headers.get(header::COOKIE) else {
        return Vec::new();
    };
    parse_cookie_header(value.as_bytes())
}

// Starlette latin-1 decodes a header's bytes, then its cookie_parser splits and _unquote decodes the values
#[must_use]
pub fn parse_cookie_header(header: &[u8]) -> Vec<(String, String)> {
    let text: String = header.iter().copied().map(char::from).collect();
    cookie_pairs_from(&text)
}

// Starlette's cookie_parser: each ';' chunk, a first '=' split, trimmed, then http.cookies._unquote
fn cookie_pairs_from(header: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for chunk in header.split(';') {
        let (key, value) = match chunk.split_once('=') {
            Some((key, value)) => (key.trim(), value.trim()),
            None => ("", chunk.trim()),
        };
        if key.is_empty() && value.is_empty() {
            continue;
        }
        pairs.push((key.to_owned(), unquote_cookie(value)));
    }
    pairs
}

fn unquote_cookie(value: &str) -> String {
    let Some(inner) = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return value.to_owned();
    };
    let characters: Vec<char> = inner.chars().collect();
    let mut decoded = String::with_capacity(inner.len());
    let mut position = 0_usize;
    while let Some(character) = characters.get(position).copied() {
        if character == '\\' {
            let consumed = push_escaped(&characters, position, &mut decoded);
            // an escape always consumes the backslash, so the walk always advances
            position = position.saturating_add(consumed.max(1));
            continue;
        }
        decoded.push(character);
        position = position.saturating_add(1);
    }
    decoded
}

// _unquote's escape: three octal digits, any character but a newline, or a dangling backslash
fn push_escaped(characters: &[char], backslash: usize, decoded: &mut String) -> usize {
    let first = characters.get(backslash.saturating_add(1)).copied();
    let second = characters.get(backslash.saturating_add(2)).copied();
    let third = characters.get(backslash.saturating_add(3)).copied();
    if let (Some(hundreds), Some(tens), Some(ones)) = (first, second, third)
        && let Some(byte) = octal_byte(hundreds, tens, ones)
    {
        decoded.push(char::from(byte));
        return 4;
    }
    match first {
        Some('\n') | None => {
            decoded.push('\\');
            1
        }
        Some(character) => {
            decoded.push(character);
            2
        }
    }
}

fn octal_byte(first: char, second: char, third: char) -> Option<u8> {
    let hundreds = first.to_digit(8)?.checked_mul(64)?;
    let tens = second.to_digit(8)?.checked_mul(8)?;
    let code = hundreds
        .checked_add(tens)?
        .checked_add(third.to_digit(8)?)?;
    u8::try_from(code).ok()
}

pub(crate) fn append_cookies(
    response: &mut Response,
    set: Option<&FlowCookie>,
    delete: Option<&FlowCookieDeletion>,
) {
    if let Some(cookie) = set {
        let rendered = render_set_cookie(cookie);
        append_named(response, header::SET_COOKIE.as_str(), &rendered);
    }
    if let Some(deletion) = delete {
        let rendered = render_clear_cookie(&clear_cookie(deletion));
        append_named(response, header::SET_COOKIE.as_str(), &rendered);
    }
}

pub(crate) fn append_clear_cookie(response: &mut Response, clear: &ClearCookie) {
    append_named(
        response,
        header::SET_COOKIE.as_str(),
        &render_clear_cookie(clear),
    );
}

// _clear_oauth_state_cookie and the connect flow delete with httponly=True and samesite="lax"
fn clear_cookie(deletion: &FlowCookieDeletion) -> ClearCookie {
    ClearCookie {
        name: deletion.name.clone(),
        path: deletion.path.clone(),
        secure: deletion.secure,
        http_only: true,
        same_site: SameSite::Lax,
    }
}

fn render_set_cookie(cookie: &FlowCookie) -> String {
    let value = quote_cookie_value(&cookie.value);
    let mut text = format!(
        "{}={value}; HttpOnly; Max-Age={}; Path={}; SameSite=lax",
        cookie.name, cookie.max_age_seconds, cookie.path
    );
    if cookie.secure {
        text.push_str("; Secure");
    }
    text
}

fn render_clear_cookie(clear: &ClearCookie) -> String {
    let mut text = format!("{}=\"\"; expires=Thu, 01 Jan 1970 00:00:00 GMT", clear.name);
    if clear.http_only {
        text.push_str("; HttpOnly");
    }
    text.push_str("; Max-Age=0");
    text.push_str("; Path=");
    text.push_str(&clear.path);
    text.push_str("; SameSite=");
    text.push_str(same_site_text(clear.same_site));
    if clear.secure {
        text.push_str("; Secure");
    }
    text
}

const fn same_site_text(same_site: SameSite) -> &'static str {
    match same_site {
        SameSite::Strict => "strict",
        SameSite::Lax => "lax",
        SameSite::None => "none",
    }
}

fn quote_cookie_value(value: &str) -> String {
    if value.is_empty() {
        return "\"\"".to_owned();
    }
    if value
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || COOKIE_LEGAL.contains(character))
    {
        return value.to_owned();
    }
    let mut quoted = String::from("\"");
    for character in value.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            _ if character.is_ascii_alphanumeric()
                || COOKIE_LEGAL.contains(character)
                || COOKIE_UNESCAPED.contains(character) =>
            {
                quoted.push(character);
            }
            _ => push_octal(character, &mut quoted),
        }
    }
    quoted.push('"');
    quoted
}

fn push_octal(character: char, output: &mut String) {
    let code = u32::from(character);
    if code > 0xFF {
        output.push(character);
        return;
    }
    // writing to a String cannot fail, and a byte's octal escape is always three digits
    let _ignored = write!(output, "\\{code:03o}");
}

mod tests;
