#![cfg(test)]

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::str;
use std::time::Duration;

use betterlite_http_fixture::server::serve_each;
use cookie_store::CookieExpiration;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, SET_COOKIE};
use reqwest::{Method, Url};
use rstest::rstest;
use time::OffsetDateTime;

use super::{OutboundRequest, RequestBody, cookie_integer, merge_query, parse_redirect_cookie};
use crate::proxy::multipart::MultipartPart;
use crate::proxy::redirect::{RedirectCookies, cookie_path};
use crate::proxy::tests::{default_client, kind, reply, serve};

fn part(name: &str, data: &[u8]) -> MultipartPart {
    MultipartPart {
        name: name.to_owned(),
        file_name: Some("a.txt".to_owned()),
        content_type: Some("text/plain".to_owned()),
        data: data.to_vec(),
    }
}

fn described(name: &str, file_name: &str, content_type: &str) -> MultipartPart {
    MultipartPart {
        name: name.to_owned(),
        file_name: Some(file_name.to_owned()),
        content_type: Some(content_type.to_owned()),
        data: b"hi".to_vec(),
    }
}

fn framed(name: &str, file_name: &str, content_type: &str) -> String {
    format!(
        "POST /|multipart/form-data; boundary=b|--b\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{file_name}\"\r\nContent-Type: {content_type}\r\n\r\nhi\r\n--b--\r\n"
    )
}

fn multipart(parts: Vec<MultipartPart>) -> RequestBody {
    RequestBody::Multipart {
        boundary: "b".to_owned(),
        parts,
    }
}

const FORM: &str = "--b\r\nContent-Disposition: form-data; name=\"f\"; filename=\"a.txt\"\r\nContent-Type: text/plain\r\n\r\nhi\r\n--b--\r\n";

#[rstest]
#[case::json_gets_its_content_type(Method::POST, "", &[], RequestBody::Json(b"{}".to_vec()), "POST /|application/json|{}")]
#[case::bytes_keep_their_content_type(Method::PUT, "", &[], RequestBody::Bytes { content_type: "text/plain".parse().unwrap(), data: b"raw".to_vec() }, "PUT /|text/plain|raw")]
#[case::empty_body_has_no_content_type(Method::GET, "", &[], RequestBody::Empty, "GET /|none|")]
#[case::multipart_is_serialized_with_its_boundary(Method::POST, "", &[], multipart(vec![part("f", b"hi")]), &format!("POST /|multipart/form-data; boundary=b|{FORM}"))]
#[case::multipart_name_with_a_quote_is_escaped(Method::POST, "", &[], multipart(vec![part("f\"x", b"hi")]), &framed("f%22x", "a.txt", "text/plain"))]
#[case::multipart_file_name_with_quotes_is_escaped(Method::POST, "", &[], multipart(vec![described("f", "report \"final\".pdf", "text/plain")]), &framed("f", "report %22final%22.pdf", "text/plain"))]
#[case::multipart_backslash_and_control_bytes_are_escaped(Method::POST, "", &[], multipart(vec![described("f", "a\\b\r\nc\u{1b}d\u{7}", "text/plain")]), &framed("f", "a\\\\b%0D%0Ac\u{1b}d%07", "text/plain"))]
#[case::multipart_content_type_is_written_as_given(Method::POST, "", &[], multipart(vec![described("f", "a.txt", "text/plain; charset=\"utf-8\"")]), &framed("f", "a.txt", "text/plain; charset=\"utf-8\""))]
#[case::multipart_content_type_with_a_line_break_is_refused(Method::POST, "", &[], multipart(vec![described("f", "a.txt", "text/plain\r\nx: y")]), "MultipartContentType")]
#[case::multipart_boundary_a_header_cannot_carry_is_refused(Method::POST, "", &[], RequestBody::Multipart { boundary: "b\n".to_owned(), parts: Vec::new() }, "MultipartBoundaryHeader")]
#[case::multipart_data_holding_the_boundary_is_refused(Method::POST, "", &[], multipart(vec![part("f", b"--b")]), "MultipartBoundary")]
#[case::explicit_query_is_appended(Method::GET, "a=1", &[("b", "2")], RequestBody::Empty, "GET /?a=1&b=2|none|")]
#[case::url_query_wins_a_collision(Method::GET, "a=1", &[("a", "2"), ("b", "3")], RequestBody::Empty, "GET /?a=1&b=3|none|")]
#[case::repeats_in_the_url_keep_their_order(Method::GET, "a=1&a=2", &[("a", "9")], RequestBody::Empty, "GET /?a=1&a=2|none|")]
#[case::repeats_in_explicit_params_keep_their_order(Method::GET, "", &[("k", "1"), ("k", "2")], RequestBody::Empty, "GET /?k=1&k=2|none|")]
#[tokio::test]
async fn http_pool_tests_behavior(
    #[case] method: Method,
    #[case] url_query: &str,
    #[case] query: &[(&str, &str)],
    #[case] body: RequestBody,
    #[case] expected: &str,
) {
    let server = serve(reply(&["200 OK", "content-length: 0"], b""), Duration::ZERO).await;
    let mut url: Url = server.base.clone();
    if !url_query.is_empty() {
        url.set_query(Some(url_query));
    }
    let request = OutboundRequest {
        method,
        url,
        query: query
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect(),
        headers: HeaderMap::new(),
        body,
        deadline: Duration::from_secs(5),
    };
    let observed = match default_client().send_buffered(request).await {
        Ok(_response) => {
            let sent = server.heads.lock().unwrap().remove(0);
            let (head, sent_body) = sent.split_once("\r\n\r\n").unwrap();
            let line = head.lines().next().unwrap().trim_end_matches(" HTTP/1.1");
            let content_type = head
                .lines()
                .find_map(|header| header.strip_prefix("content-type: "))
                .unwrap_or("none");
            format!("{line}|{content_type}|{sent_body}")
        }
        Err(error) => kind(&error),
    };
    assert_eq!(observed, expected);
}

#[test]
fn merge_query_leaves_a_url_without_explicit_params_untouched() {
    let mut url = Url::parse("http://h/p?a=%20&a=2").unwrap();
    merge_query(&mut url, &[]);
    assert_eq!(url.as_str(), "http://h/p?a=%20&a=2");
}

#[test]
fn outbound_encoding() {
    let mut headers = HeaderMap::new();
    headers.insert("api-key", HeaderValue::from_static("test"));
    headers.insert("content-type", HeaderValue::from_static("text/xml"));
    headers.append("content-type", HeaderValue::from_static("text/plain"));
    let deadline = Duration::from_secs(3);
    let outgoing = OutboundRequest {
        method: Method::POST,
        url: Url::parse("https://example.org/api?a=1").unwrap(),
        query: vec![
            ("a".to_owned(), "skip".to_owned()),
            ("b".to_owned(), "2".to_owned()),
            ("b".to_owned(), "3".to_owned()),
        ],
        headers,
        body: RequestBody::Bytes {
            content_type: HeaderValue::from_static("text/html"),
            data: b"content".to_vec(),
        },
        deadline,
    };
    let sent = outgoing.clone().build(&default_client().client).unwrap();
    let local = outgoing.into_http().unwrap();
    assert_eq!(sent.method(), Method::POST);
    assert_eq!(local.method(), sent.method());
    assert_eq!(sent.url().as_str(), "https://example.org/api?a=1&b=2&b=3");
    assert_eq!(local.uri().to_string(), sent.url().as_str());
    assert_eq!(sent.timeout(), Some(&deadline));
    assert_eq!(sent.headers(), local.headers());
    assert!(sent.headers()["api-key"].is_sensitive());
    let types = local.headers().get_all("content-type");
    assert!(types.iter().eq(["text/xml", "text/plain"]));
    assert!(types.iter().all(|field| !field.is_sensitive()));
    assert_eq!(local.body().as_slice(), b"content");
    assert_eq!(
        sent.body().unwrap().as_bytes(),
        Some(local.body().as_slice())
    );
}

#[rstest]
#[case::bearer("Authorization")]
#[case::proxy("proxy-authorization")]
#[case::provider("X-API-Key")]
#[case::key("api-key")]
fn secret_header_values(#[case] name: &str) {
    let mut headers = HeaderMap::new();
    let key = HeaderName::from_bytes(name.as_bytes()).unwrap();
    headers.append(&key, HeaderValue::from_static("first"));
    headers.append(&key, HeaderValue::from_static("second"));
    let outgoing = OutboundRequest {
        method: Method::GET,
        url: Url::parse("https://example.org/api").unwrap(),
        query: Vec::new(),
        headers,
        body: RequestBody::Empty,
        deadline: Duration::from_secs(3),
    };
    let local = outgoing.into_http().unwrap();
    let values = local.headers().get_all(key);
    assert!(values.iter().eq(["first", "second"]));
    assert!(values.iter().all(HeaderValue::is_sensitive));
}

fn cookie_fields(values: &[HeaderValue]) -> HeaderMap {
    values
        .iter()
        .map(|field| (SET_COOKIE, field.clone()))
        .collect()
}

fn redirects(url: &Url, fields: &[&str]) -> RedirectCookies {
    let mut jar = RedirectCookies {
        origins: HashMap::new(),
        now: OffsetDateTime::now_utc,
    };
    let values: Vec<_> = fields
        .iter()
        .map(|field| HeaderValue::from_str(field).unwrap())
        .collect();
    jar.set_cookies(&cookie_fields(&values), url);
    jar
}

fn redirect_reply(path: &str, route: &str) -> Vec<u8> {
    reply(
        &[
            "302 Found",
            &format!("location: {path}"),
            &format!("set-cookie: route={route}"),
            "set-cookie: region=west; Path=/",
            "connection: close",
            "content-length: 0",
        ],
        b"",
    )
}

#[rstest]
#[case::ascii(b"chosen", "region=west")]
#[case::utf8(b"chosen\xc3\xa9", "region=west")]
#[case::latin1(b"chosen\xe9", "route=ok; region=west")]
#[tokio::test]
async fn redirect_cookie_headers(#[case] note: &[u8], #[case] expected: &str) {
    let first = redirect_reply("/v1/second", "ok; Path=/; Version=\u{ff10}");
    let redirect = redirect_reply("/v1/next", "gone; Path=/; Max-Age=\u{660}");
    let head = redirect.strip_suffix(b"\r\n").unwrap();
    let second = [head, b"X-Note: ", note, b"\r\n\r\n"].concat();
    let last = reply(&["200 OK", "content-length: 2"], b"ok");
    let mut replies = vec![first.clone(), second, last.clone()];
    replies.extend([last.clone(), first, last]);
    let server = serve_each(replies).unwrap();
    let request = OutboundRequest {
        method: Method::GET,
        url: Url::parse(&format!("http://{}/v1/start", server.address)).unwrap(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Empty,
        deadline: Duration::from_secs(5),
    };
    let client = default_client();
    let scoped = || request.clone().send_with_redirect_cookies(&client, 16);
    let response = scoped().await.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body.as_slice(), b"ok");
    let separate = scoped().await.unwrap();
    assert_eq!(separate.status, 200);
    let plain = client.send_following(request).await.unwrap();
    assert_eq!(plain.buffered(16).await.unwrap().status, 200);
    let requests = server.finish().unwrap();
    let mut hops = requests.iter();
    assert!(!hops.next().unwrap().head.contains("cookie:"));
    let middle = &hops.next().unwrap().head;
    assert!(middle.contains("\r\ncookie: route=ok; region=west\r\n"));
    let end = &hops.next().unwrap().head;
    assert!(end.contains(&format!("\r\ncookie: {expected}\r\n")));
    assert_eq!(hops.len(), 3);
    assert!(hops.all(|hop| !hop.head.contains("cookie:")));
}

#[rstest]
fn replays_the_set_cookie_corpus(#[files("fuzz/corpus/set_cookie/*")] path: PathBuf) {
    let url = Url::parse("http://api.example.org:8000/v1/a%2fb/start").unwrap();
    let bytes = fs::read(&path).unwrap();
    let Ok(text) = str::from_utf8(bytes.get(..0x4000).unwrap_or(&bytes)) else {
        return;
    };
    let parsed = parse_redirect_cookie(text, &url, OffsetDateTime::UNIX_EPOCH);
    let name = path.file_name().unwrap().to_str().unwrap();
    if let Some((cookie, ..)) = parsed {
        assert!(!name.starts_with("reject-"));
        assert!(cookie.path.starts_with('/'));
        assert_eq!(cookie_path(&cookie.path), cookie.path.as_ref());
    } else {
        assert!(!name.starts_with("accept-"));
    }
}

#[test]
fn redirect_cookie_domains() {
    let url = Url::parse("http://127.0.0.1/start").unwrap();
    let mut jar = redirects(
        &url,
        &[
            "route=host; Path=/",
            "route=domain; Domain=127.0.0.1; Path=/",
        ],
    );
    let next = url.join("/next").unwrap();
    let header = jar.cookies(&next).unwrap();
    assert_eq!(header, "route=host; route=domain");
    assert!(header.is_sensitive());

    let updates = [
        "second=host; Path=/",
        "route=new; Domain=.127.0.0.1; Path=/",
        "invalid=yes; Domain=bad.example",
        "suffix=yes; Domain=0.0.1",
        "route=empty; Domain=; Path=/",
        "route=missing; Domain; Path=/",
    ]
    .map(HeaderValue::from_static);
    jar.set_cookies(&cookie_fields(&updates), &url);
    assert_eq!(
        jar.cookies(&next).unwrap(),
        "route=host; second=host; route=new; suffix=yes"
    );
    let expired = HeaderValue::from_static("route=gone; Path=/; Max-Age=0");
    jar.set_cookies(&cookie_fields(&[expired]), &url);
    assert_eq!(
        jar.cookies(&next).unwrap(),
        "second=host; route=new; suffix=yes"
    );
}

#[test]
fn redirect_cookie_ports() {
    let url = Url::parse("http://127.0.0.1:8000/start").unwrap();
    let jar = redirects(
        &url,
        &[
            "route=ok; Port=8000; Path=/",
            "route=one; Port=9000; Path=/",
        ],
    );
    assert_eq!(
        jar.cookies(&url.join("/next").unwrap()).unwrap(),
        "route=ok"
    );
    let other = Url::parse("http://127.0.0.1:9000/next").unwrap();
    assert_eq!(jar.cookies(&other), None);
}

#[test]
fn expired_before_port_check() {
    let url = Url::parse("http://host:8000/start").unwrap();
    let mut jar = redirects(&url, &["route=ok; Path=/"]);
    let next = url.join("/next").unwrap();
    assert_eq!(jar.cookies(&next).unwrap(), "route=ok");
    let expired = HeaderValue::from_static("route=gone; Path=/; Max-Age=0; Port=9000");
    jar.set_cookies(&cookie_fields(&[expired]), &url);
    assert_eq!(jar.cookies(&next), None);
}

#[rstest]
#[case::before_epoch(
    "route=other; Path=/; Expires=Wed, 31 Dec 1969 23:59:59 GMT; Expires=Wed, 09 Jun 2038 10:18:14 GMT; Port=9000",
    Some("route=ok")
)]
#[case::before_epoch_then_expired(
    "route=other; Path=/; Expires=Wed, 31 Dec 1969 23:59:59 GMT; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Port=9000",
    None
)]
#[case::before_epoch_only(
    "route=other; Path=/; Expires=Wed, 31 Dec 1969 23:59:59 GMT",
    Some("route=other")
)]
#[case::utc_before_expired(
    "route=other; Path=/; Expires=Wed, 09 Jun 2038 10:18:14 UTC; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Port=9000",
    Some("route=ok")
)]
#[case::utc_epoch(
    "route=other; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 UTC; Expires=Wed, 09 Jun 2038 10:18:14 GMT",
    None
)]
#[case::universal_time("route=other; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 ut", None)]
#[case::zulu("route=other; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 Z", None)]
#[case::unknown_zone(
    "route=other; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 PST",
    Some("route=other")
)]
#[case::numeric_zone(
    "route=gone; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 +0000; Port=9000",
    None
)]
#[case::omitted_zone(
    "route=gone; Path=/; Expires=Thu, 01 Jan 1970 00:00:00; Port=9000",
    None
)]
#[case::numeric_first(
    "route=other; Path=/; Expires=Wed, 09 Jun 2038 10:18:14 -0700; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Port=9000",
    Some("route=ok")
)]
#[case::invalid_numeric_first(
    "route=gone; Path=/; Expires=Wed, 09 Jun 2038 10:18:14 +01000; Expires=Thu, 01 Jan 1970 00:00:00; Port=9000",
    None
)]
#[case::future_first(
    "route=other; Path=/; Expires=Wed, 09 Jun 2038 10:18:14 GMT; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Port=9000",
    Some("route=ok")
)]
#[case::past_first(
    "route=other; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Expires=Wed, 09 Jun 2038 10:18:14 GMT; Port=9000",
    None
)]
#[case::invalid_first(
    "route=other; Path=/; Expires; Expires=invalid; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Expires=Wed, 09 Jun 2038 10:18:14 GMT",
    None
)]
#[case::no_valid_date("route=other; Path=/; Expires=invalid; Expires=", Some("route=other"))]
#[case::quoted_first(
    "route=other; Path=/; Expires=\"Thu, 01 Jan 1970 00:00:00 GMT\"; Expires=Wed, 09 Jun 2038 10:18:14 GMT",
    None
)]
fn first_valid_expiry(#[case] field: &'static str, #[case] expected: Option<&'static str>) {
    let url = Url::parse("http://host:8000/start").unwrap();
    let mut jar = redirects(&url, &[]);
    jar.now = || OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    let original = HeaderValue::from_static("route=ok; Path=/");
    jar.set_cookies(&cookie_fields(&[original]), &url);
    let update = HeaderValue::from_static(field);
    jar.set_cookies(&cookie_fields(&[update]), &url);
    let next = url.join("/next").unwrap();
    assert_eq!(jar.cookies(&next), expected.map(HeaderValue::from_static));
}

#[rstest]
#[case::east("+0530", -19_800)]
#[case::west("-0330", 12_600)]
#[case::hours("-01", 3_600)]
#[case::short("+530", -19_800)]
#[case::unsigned("0130", -5_400)]
#[case::negative_minutes("-0030", 1_800)]
#[case::no_zone("", 0)]
#[case::utc("Z", 0)]
#[case::too_short("+1", 1)]
#[case::too_long("-12345", 1)]
#[case::colon("+01:00", 1)]
#[case::non_numeric("03aa", 1)]
fn expiry_zone_offsets(#[case] zone: &str, #[case] seconds: i64) {
    let url = Url::parse("http://host:8000/start").unwrap();
    let field = format!(
        "route=ok; Expires=Thu, 01 Jan 1970 00:00:00 {zone}; Expires=Thu, 01 Jan 1970 00:00:01 GMT"
    );
    let (cookie, ..) = parse_redirect_cookie(&field, &url, OffsetDateTime::UNIX_EPOCH).unwrap();
    let instant = OffsetDateTime::from_unix_timestamp(seconds).unwrap();
    assert_eq!(cookie.expires, CookieExpiration::AtUtc(instant));
}

#[test]
fn whole_second_expiry() {
    let url = Url::parse("http://host:8000/start").unwrap();
    let mut jar = redirects(&url, &[]);
    jar.now = || OffsetDateTime::from_unix_timestamp_nanos(1_800_000_000_900_000_000).unwrap();
    let fields = [
        "first=ok; Max-Age=+1",
        "second=ok; Max-Age=1",
        "last=ok; Max-Age=2",
    ]
    .map(HeaderValue::from_static);
    jar.set_cookies(&cookie_fields(&fields), &url);
    let next = url.join("/next").unwrap();
    assert_eq!(jar.cookies(&next).unwrap(), "first=ok; second=ok; last=ok");
    jar.now = || OffsetDateTime::from_unix_timestamp_nanos(1_800_000_001_100_000_000).unwrap();
    assert_eq!(jar.cookies(&next).unwrap(), "last=ok");
    jar.now = || OffsetDateTime::from_unix_timestamp(1_800_000_002).unwrap();
    assert_eq!(jar.cookies(&next), None);
}

#[test]
fn unicode_cookie_integers() {
    let url = Url::parse("http://host:8000/v1/start").unwrap();
    let mut jar = redirects(
        &url,
        &["route=ok; Version=\u{ff10}", "port=yes; Port=\u{660},8000"],
    );
    let next = url.join("/v1").unwrap();
    assert_eq!(jar.cookies(&next).unwrap(), "route=ok; port=yes");
    let expired = HeaderValue::from_str("route=gone; Max-Age=\u{660}").unwrap();
    jar.set_cookies(&cookie_fields(&[expired]), &url);
    assert_eq!(jar.cookies(&next).unwrap(), "port=yes");
}

#[rstest]
#[case::latin1(b"other=chosen\xe9", "route=ok; region=west")]
#[case::utf8(b"other=chosen\xc3\xa9", "region=west")]
fn cookie_response_encoding(#[case] note: &[u8], #[case] expected: &str) {
    let url = Url::parse("http://host:8000/start").unwrap();
    let mut jar = redirects(&url, &["route=ok; Path=/"]);
    let expired = HeaderValue::from_str("route=gone; Path=/; Max-Age=\u{660}").unwrap();
    let mut headers = HeaderMap::new();
    headers.append("set-cookie", expired);
    headers.append(
        "set-cookie",
        HeaderValue::from_static("region=west; Path=/"),
    );
    headers.insert("x-note", HeaderValue::from_bytes(note).unwrap());
    jar.set_cookies(&headers, &url);
    assert_eq!(jar.cookies(&url.join("/next").unwrap()).unwrap(), expected);
}

#[rstest]
#[case::latin_last(b"region=west; Path=/; Comment=chosen\xe9", "route=ok; region=west")]
#[case::utf8_last(b"region=west; Path=/; Comment=chosen\xc3\xa9", "region=west")]
#[case::ascii_last(b"region=west; Path=/; Comment=chosen", "region=west")]
fn cookie_batch_encoding(#[case] sibling: &[u8], #[case] expected: &str) {
    let url = Url::parse("http://host:8000/start").unwrap();
    let mut jar = redirects(&url, &["route=ok; Path=/"]);
    let expired = HeaderValue::from_str("route=gone; Path=/; Max-Age=\u{660}").unwrap();
    let region = HeaderValue::from_bytes(sibling).unwrap();
    let next = url.join("/next").unwrap();
    let mut fields = [expired, region];
    jar.set_cookies(&cookie_fields(&fields), &url);
    assert_eq!(jar.cookies(&next).unwrap(), expected);
    let mut fresh = redirects(&url, &["route=ok; Path=/"]);
    fields.reverse();
    fresh.set_cookies(&cookie_fields(&fields), &url);
    assert_eq!(fresh.cookies(&next).unwrap(), expected);
    jar.set_cookies(&cookie_fields(&fields[1..]), &url);
    assert_eq!(jar.cookies(&next).unwrap(), "region=west");
}

#[test]
fn unicode_digit_limit() {
    let padding = "\u{660}_".repeat(4_299);
    assert_eq!(cookie_integer(&format!("+{padding}\u{ff19}")), Some(9));
    assert_eq!(cookie_integer(&format!("+{padding}\u{ff19}0")), None);
    assert_eq!(cookie_integer("\u{660}__1"), None);
    assert_eq!(cookie_integer("\u{ff1a}"), None);
    assert_eq!(cookie_integer("\u{b2}"), None);
}

#[rstest]
#[case::block_10d40("\u{10d40}")]
#[case::block_116d0("\u{116d1}")]
#[case::block_116da("\u{116dc}")]
#[case::block_11bf0("\u{11bf3}")]
#[case::block_16130("\u{16134}")]
#[case::block_16d70("\u{16d75}")]
#[case::block_1ccf0("\u{1ccf6}")]
#[case::block_1e5f1("\u{1e5fa}")]
fn post_python_decimal_blocks(#[case] digit: &str) {
    assert_eq!(cookie_integer(digit), None);
}

#[rstest]
#[case::wrong_port_past_expiry(
    "route=gone; Path=/; Port=9000; Max-Age=bad; Expires=Thu, 01 Jan 1970 00:00:00 GMT"
)]
#[case::invalid_last("route=gone; Path=/; Max-Age=0; Max-Age=bad")]
#[case::invalid_first("route=gone; Path=/; Max-Age=bad; Max-Age=0")]
#[case::empty("route=bad; Path=/; Max-Age=")]
#[case::bare("route=bad; Path=/; Max-Age")]
#[case::quoted_zero("route=bad; Path=/; Max-Age=\"0\"")]
#[case::mixed_case("route=bad; Path=/; mAx-AgE=abc")]
#[case::overflow_suffix("route=bad; Path=/; Max-Age=9999999999999999999999999x")]
#[case::negative_suffix("route=bad; Path=/; Max-Age=-9999999999999999999999999x")]
#[case::sign_only("route=bad; Path=/; Max-Age=-")]
#[case::two_signs("route=bad; Path=/; Max-Age=++1")]
#[case::double_separator("route=bad; Path=/; Max-Age=1__0")]
#[case::leading_separator("route=bad; Path=/; Max-Age=+_1")]
#[case::trailing_separator("route=bad; Path=/; Max-Age=1_")]
fn invalid_max_age(#[case] field: &'static str) {
    let url = Url::parse("http://host:8000/start").unwrap();
    let mut jar = redirects(&url, &["route=ok; Path=/"]);
    let next = url.join("/next").unwrap();
    let invalid = HeaderValue::from_static(field);
    jar.set_cookies(&cookie_fields(&[invalid]), &url);
    assert_eq!(jar.cookies(&next).unwrap(), "route=ok");
}

#[test]
fn bare_max_age_siblings() {
    let url = Url::parse("http://host:8000/start").unwrap();
    let jar = redirects(
        &url,
        &[
            "route=ok; Path=/",
            "bad=lost; Max-Age",
            "region=west; Path=/",
        ],
    );
    let next = url.join("/next").unwrap();
    assert_eq!(jar.cookies(&next).unwrap(), "route=ok; region=west");
}

#[test]
fn max_age_overflow() {
    let url = Url::parse("http://host:8000/start").unwrap();
    let mut jar = redirects(&url, &["route=ok; Path=/"]);
    let next = url.join("/next").unwrap();
    let positive = HeaderValue::from_static("route=new; Path=/; Max-Age=9223372036854775808");
    jar.set_cookies(&cookie_fields(&[positive]), &url);
    assert_eq!(jar.cookies(&next).unwrap(), "route=new");
    let negative = HeaderValue::from_static("route=gone; Path=/; Max-Age=-9223372036854775809");
    jar.set_cookies(&cookie_fields(&[negative]), &url);
    assert_eq!(jar.cookies(&next), None);
}

#[test]
fn max_age_digit_limit() {
    let url = Url::parse("http://host:8000/start").unwrap();
    let mut jar = redirects(&url, &["route=ok; Path=/"]);
    let next = url.join("/next").unwrap();
    let padding = "0".repeat(4_296);
    let excess = format!("route=new; Path=/; Max-Age=0{padding}3600");
    let rejected = HeaderValue::from_str(&excess).unwrap();
    jar.set_cookies(&cookie_fields(&[rejected]), &url);
    assert_eq!(jar.cookies(&next).unwrap(), "route=ok");
    let limit = format!("route=new; Path=/; Max-Age={padding}3600");
    let accepted = HeaderValue::from_str(&limit).unwrap();
    jar.set_cookies(&cookie_fields(&[accepted]), &url);
    assert_eq!(jar.cookies(&next).unwrap(), "route=new");
}

#[rstest]
#[case::at_limit(4_299, "port=yes; version=yes")]
#[case::above_limit(4_300, "route=ok")]
fn signed_cookie_digit_limit(#[case] zeros: usize, #[case] expected: &str) {
    let url = Url::parse("http://host:8000/start").unwrap();
    let mut jar = redirects(&url, &["route=ok; Path=/"]);
    let padding = "0_".repeat(zeros);
    let updates = [
        format!("route=gone; Max-Age=-{padding}1"),
        format!("port=yes; Port=+{padding}9,8000"),
        format!("version=yes; Version=+{padding}0"),
    ]
    .map(|field| HeaderValue::try_from(field).unwrap());
    jar.set_cookies(&cookie_fields(&updates), &url);
    assert_eq!(jar.cookies(&url.join("/next").unwrap()).unwrap(), expected);
}

#[test]
fn extreme_age_siblings() {
    let url = Url::parse("http://host:8000/start").unwrap();
    let field = format!("route=ok; Path=/; Max-Age={}", "9".repeat(309));
    let (cookie, ..) = parse_redirect_cookie(&field, &url, OffsetDateTime::UNIX_EPOCH).unwrap();
    assert_eq!(cookie.expires, CookieExpiration::from(u64::MAX));
    let jar = redirects(&url, &[&field, "region=west; Path=/"]);
    let next = url.join("/next").unwrap();
    assert_eq!(jar.cookies(&next).unwrap(), "route=ok; region=west");
}

#[rstest]
#[case::padded("00000000000000000000000000000042", 42)]
#[case::positive("+3_605", 3_605)]
#[case::negative("-123", -123)]
#[case::mixed_digits("-\u{ff11}_\u{662}\u{1d7f9}", -123)]
#[case::below_max("9223372036854775806", i64::MAX - 1)]
#[case::above_min("-9223372036854775807", i64::MIN + 1)]
#[case::positive_overflow("9223372036854775808", i64::MAX)]
#[case::negative_overflow("-9223372036854775809", i64::MIN)]
fn cookie_decimal_values(#[case] text: &str, #[case] expected: i64) {
    assert_eq!(cookie_integer(text), Some(expected));
}

#[rstest]
#[case::positive_limit("9223372036854775807", u64::MAX)]
#[case::positive_overflow("9223372036854775808", u64::MAX)]
#[case::unsigned_overflow("+18446744073709551616", u64::MAX)]
#[case::negative_limit("-9223372036854775808", 0)]
#[case::negative_overflow("-9223372036854775809", 0)]
#[case::many_digits("-18446744073709551616000000000", 0)]
#[case::separated("+18_446_744_073_709_551_616", u64::MAX)]
#[case::padded_zero("00000000000000000000000000000000", 0)]
fn max_age_clamp(#[case] age: &str, #[case] seconds: u64) {
    let url = Url::parse("http://host/start").unwrap();
    let field = format!("route=test; Max-Age={age}");
    let (cookie, ..) = parse_redirect_cookie(&field, &url, OffsetDateTime::UNIX_EPOCH).unwrap();
    assert_eq!(cookie.expires, CookieExpiration::from(seconds));
}

#[test]
fn large_cookie_attributes() {
    let url = Url::parse("http://host:8000/v1/start").unwrap();
    let mut jar = redirects(
        &url,
        &[
            "route=ok; Version=-9223372036854775809",
            "port=ok; Port=9223372036854775808,8000",
            "bad=no; Port=922337203685477580800x,8000",
            "invalid=no; Version=9223372036854775808",
        ],
    );
    assert_eq!(jar.cookies(&url).unwrap(), "route=ok; port=ok");
    assert_eq!(jar.cookies(&url.join("/v1").unwrap()).unwrap(), "port=ok");
    let expired = HeaderValue::from_static("route=gone; Version=9223372036854775808; Max-Age=0");
    jar.set_cookies(&cookie_fields(&[expired]), &url);
    assert_eq!(jar.cookies(&url).unwrap(), "port=ok");
}

#[test]
fn max_age_precedence() {
    let url = Url::parse("http://host:8000/start").unwrap();
    let mut jar = redirects(
        &url,
        &[
            "first=ok; Max-Age=+3600; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
            "second=ok; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=3600",
            "last=ok; Max-Age=0; Max-Age=3600",
        ],
    );
    let next = url.join("/next").unwrap();
    assert_eq!(jar.cookies(&next).unwrap(), "first=ok; second=ok; last=ok");
    let changes = [
        "first=gone; Max-Age=-1",
        "second=gone; Max-Age=+0",
        "last=gone; Max-Age=3600; Max-Age=0",
    ]
    .map(HeaderValue::from_static);
    jar.set_cookies(&cookie_fields(&changes), &url);
    assert_eq!(jar.cookies(&next), None);
}

#[test]
fn response_deletions_run_first() {
    let url = Url::parse("http://api.example.org/v1/start").unwrap();
    let mut jar = redirects(
        &url,
        &[
            "unused=gone; Domain=example.org; Max-Age=0",
            "route=ok; Path=/v1/a%2f",
            "route=gone; Path=/v1/a%2F; Max-Age=0",
            "first=host",
            "second=domain; Domain=example.org",
        ],
    );
    let next = url.join("/v1/a%2F").unwrap();
    assert_eq!(
        jar.cookies(&next).unwrap(),
        "route=ok; first=host; second=domain"
    );
    let changes = [
        "first=gone; Max-Age=0",
        "first=back",
        "route=other; Path=/v1/a%2f",
        "route=last; Path=/v1/a%2F",
    ]
    .map(HeaderValue::from_static);
    jar.set_cookies(&cookie_fields(&changes), &url);
    assert_eq!(
        jar.cookies(&next).unwrap(),
        "route=last; first=back; second=domain"
    );
}

#[test]
fn redirect_port_replay() {
    let url = Url::parse("http://host:8000/start").unwrap();
    let mut jar = redirects(
        &url,
        &[
            "port=free",
            "bare=yes; PoRt",
            "bound=yes; Port=8000",
            "both=yes; pOrT = 9000, 80 00; Port=1",
            "bad=no; Port=xyz,8000",
            "late=yes; Port=8000,xyz",
            "empty=no; Port=",
            "quoted=no; Port=\"8000\"",
            "zero=no; Port=08000",
        ],
    );
    assert_eq!(
        jar.cookies(&url).unwrap(),
        "port=free; bare=yes; bound=yes; both=yes; late=yes"
    );
    let other = Url::parse("http://host:9000/next").unwrap();
    assert_eq!(jar.cookies(&other), None);
    // Exercise replay independently of the outer per-origin lookup.
    let stored = jar.origins.remove(&url.origin()).unwrap();
    jar.origins.insert(other.origin(), stored);
    assert_eq!(jar.cookies(&other).unwrap(), "port=free; both=yes");
}

#[test]
fn redirect_ipv6_port() {
    let url = Url::parse("http://[::1]:8000/start").unwrap();
    let jar = redirects(
        &url,
        &[
            "fallback=yes; Port=80",
            "explicit=no; Port=8000",
            "bare=yes; Port",
        ],
    );
    assert_eq!(jar.cookies(&url).unwrap(), "fallback=yes; bare=yes");
}

#[test]
fn redirect_cookie_paths() {
    let url = Url::parse("http://host/start").unwrap();
    let jar = redirects(
        &url,
        &["base=yes; Path=/v1", "route=one; Path=/v1/api%2fsub"],
    );
    let upper = url.join("/v1/api%2Fsub/next").unwrap();
    let lower = url.join("/v1/api%2fsub/next").unwrap();
    let slash = url.join("/v1/api/sub/next").unwrap();
    assert_eq!(jar.cookies(&upper).unwrap(), "route=one; base=yes");
    assert_eq!(jar.cookies(&lower).unwrap(), "route=one; base=yes");
    assert_eq!(jar.cookies(&slash).unwrap(), "base=yes");
    assert_eq!(jar.cookies(&url.join("/v10").unwrap()), None);
    assert_eq!(lower.path(), "/v1/api%2fsub/next");
}

#[test]
fn redirect_path_keys() {
    let url = Url::parse("http://host/[x]/%ab/start").unwrap();
    let mut jar = redirects(&url, &["route=first"]);
    let exact = url.join("/%5bx%5d/%ab").unwrap();
    assert_eq!(jar.cookies(&exact).unwrap(), "route=first");
    let changes = [
        "child=yes; Path=/[x]/%ab/",
        "invalid=no; Path=relative",
        "route=last; Path=/%5Bx%5D/%AB",
        "escaped=yes; Path=/[x]/%aB/a b",
    ]
    .map(HeaderValue::from_static);
    jar.set_cookies(&cookie_fields(&changes), &url);
    let next = url.join("/[x]/%Ab/a%20b").unwrap();
    assert_eq!(jar.cookies(&exact).unwrap(), "route=last");
    assert_eq!(
        jar.cookies(&next).unwrap(),
        "escaped=yes; child=yes; route=last"
    );
}

#[test]
fn bare_and_empty_paths() {
    let url = Url::parse("http://host/v1/start").unwrap();
    let mut jar = redirects(&url, &["route=first; Path=/v1"]);
    let parent = url.join("/v1").unwrap();
    let bad = HeaderValue::from_static("route=bad; Path");
    jar.set_cookies(&cookie_fields(&[bad]), &url);
    assert_eq!(jar.cookies(&parent).unwrap(), "route=first");
    let empty = HeaderValue::from_static("route=empty; Path=");
    jar.set_cookies(&cookie_fields(&[empty]), &url);
    assert_eq!(jar.cookies(&parent).unwrap(), "route=empty");
    assert_eq!(jar.cookies(&url.join("/other").unwrap()), None);
}

#[test]
fn versioned_default_path() {
    let url = Url::parse("http://host/v1/start").unwrap();
    let mut jar = redirects(&url, &["route=normal", "route=versioned; Version=1"]);
    assert_eq!(
        jar.cookies(&url.join("/v1").unwrap()).unwrap(),
        "route=normal"
    );
    let both = "route=versioned; route=normal";
    assert_eq!(jar.cookies(&url.join("/v1/").unwrap()).unwrap(), both);
    assert_eq!(jar.cookies(&url.join("/v1/next").unwrap()).unwrap(), both);
    let expired = HeaderValue::from_static("route=gone; Version=2; Max-Age=0");
    jar.set_cookies(&cookie_fields(&[expired]), &url);
    assert_eq!(jar.cookies(&url).unwrap(), "route=normal");
}

#[test]
fn first_cookie_version() {
    let url = Url::parse("http://host/a%2fb/start").unwrap();
    let jar = redirects(
        &url,
        &[
            "plain=ok; Version=0; Version=1",
            "dir=ok; VERSION=\"1\"; version=0; Path=",
            "explicit=ok; Version=1; Path=/a%2fb",
            "bad=no; Version=invalid",
            "bare=no; Version",
            "new=no; Version=2",
        ],
    );
    assert_eq!(
        jar.cookies(&url.join("/a%2Fb").unwrap()).unwrap(),
        "plain=ok; explicit=ok"
    );
    assert_eq!(
        jar.cookies(&url.join("/a%2Fb/next").unwrap()).unwrap(),
        "dir=ok; plain=ok; explicit=ok"
    );
}

#[test]
fn quoted_cookie_versions() {
    let url = Url::parse("http://host/v1/start").unwrap();
    let mut jar = redirects(&url, &["route=first; Path=/v1/"]);
    let next = url.join("/v1/next").unwrap();
    let doubled = HeaderValue::from_static("route=bad; Version=\"\"1\"\"");
    jar.set_cookies(&cookie_fields(&[doubled]), &url);
    assert_eq!(jar.cookies(&next).unwrap(), "route=first");
    let valid = [
        "route=spaced; Version=\" 1 \"",
        "left=yes; Version=\"1",
        "right=yes; Version=1\"",
    ]
    .map(HeaderValue::from_static);
    jar.set_cookies(&cookie_fields(&valid), &url);
    assert_eq!(
        jar.cookies(&next).unwrap(),
        "route=spaced; left=yes; right=yes"
    );
    assert_eq!(jar.cookies(&url.join("/v1").unwrap()), None);
}

#[test]
fn versioned_root_path() {
    let url = Url::parse("http://host/start").unwrap();
    let jar = redirects(&url, &["route=normal", "route=new; Version=1"]);
    assert_eq!(
        jar.cookies(&url.join("/next").unwrap()).unwrap(),
        "route=new"
    );
}

#[test]
fn redirect_first_attributes() {
    let url = Url::parse("http://api.example.org/v1/start").unwrap();
    let jar = redirects(
        &url,
        &[
            "first=yes; Domain=example.org; Domain=other.org; Path=/v1; Path=/other",
            "default=yes; Path=; Path=/other",
            "bad=no; Domain=other.org; Domain=example.org",
            "unicode=yes; Path=/v1/ch\u{f6}s\u{e9}n",
        ],
    );
    assert_eq!(
        jar.cookies(&url.join("/v1/ch%c3%b6s%c3%a9n").unwrap())
            .unwrap(),
        "unicode=yes; first=yes; default=yes"
    );
    assert_eq!(jar.cookies(&url.join("/other").unwrap()), None);
}

#[test]
fn cookie_escape_syntax() {
    let path = "/a%aB%g0/%1/%%ef/%20/?:@&=+$,!~*'()_-.%";
    assert_eq!(
        cookie_path(path),
        "/a%AB%g0/%1/%%EF/%20/%3F:@&=+$,!~*'()_-.%"
    );
}

#[test]
fn redirect_cookie_localhost() {
    let url = Url::parse("http://localhost/start").unwrap();
    let jar = redirects(
        &url,
        &["plain=yes; Path=/", "scoped=yes; Domain=localhost; Path=/"],
    );
    let next = url.join("/next").unwrap();
    assert_eq!(jar.cookies(&next).unwrap(), "plain=yes");
    assert_eq!(next.host_str(), Some("localhost"));
    let local = Url::parse("http://localhost.local/next").unwrap();
    assert_eq!(jar.cookies(&local), None);
}

#[test]
fn localhost_cookie_versions() {
    let url = Url::parse("http://localhost:8000/v1/start").unwrap();
    let mut jar = redirects(
        &url,
        &[
            "route=ok; Domain=localhost; Version=-1",
            "zero=no; Domain=localhost; Version=0",
            "one=no; Domain=localhost; Version=1",
            "other=no; Domain=elsewhere; Version=-1",
            "suffix=yes; Domain=localhost.local; Version=-2",
        ],
    );
    let next = url.join("/v1/next").unwrap();
    assert_eq!(jar.cookies(&next).unwrap(), "route=ok; suffix=yes");
    assert_eq!(jar.cookies(&url.join("/v1").unwrap()), None);
    let replacement = HeaderValue::from_static("route=hidden; Domain=localhost; Version=1");
    jar.set_cookies(&cookie_fields(&[replacement]), &url);
    assert_eq!(jar.cookies(&next).unwrap(), "suffix=yes");
}

#[test]
fn redirect_cookie_policy() {
    let url = Url::parse("https://gateway/start").unwrap();
    let jar = redirects(
        &url,
        &[
            "route=host; Secure; Port=80",
            "route=local; Domain=.GATEWAY.local",
            "local=yes; Domain=local",
            "wrong=no; Domain=gateway",
            "port=no; Port=443",
        ],
    );
    assert_eq!(
        jar.cookies(&url).unwrap(),
        "route=host; route=local; local=yes"
    );
    let plain = Url::parse("http://api.example.org/start").unwrap();
    let scoped = redirects(
        &plain,
        &[
            "part=yes; Domain=example.org",
            "tld=no; Domain=org",
            "wrong=no; Domain=pi.example.org",
            "private=no; Secure",
            "short=no; Domain=api.example.org.local",
        ],
    );
    assert_eq!(scoped.cookies(&plain).unwrap(), "part=yes");
}
