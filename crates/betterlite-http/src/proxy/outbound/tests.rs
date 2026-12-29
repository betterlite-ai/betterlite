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
use time::{OffsetDateTime, UtcOffset};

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

const NEW_VERSION: &str = "new; Path=/; Version=\u{660}";
const ZERO_AGE: &str = "gone; Path=/; Max-Age=\u{660}";

#[rstest]
#[case::ascii(b"chosen", NEW_VERSION, "route=new; region=west")]
#[case::utf8(b"chosen\xc3\xa9", NEW_VERSION, "route=new; region=west")]
#[case::latin1(b"chosen\xe9", NEW_VERSION, "route=ok; region=west")]
#[case::age_utf8(b"chosen\xc3\xa9", ZERO_AGE, "region=west")]
#[case::age_latin1(b"chosen\xe9", ZERO_AGE, "route=ok; region=west")]
#[tokio::test]
async fn redirect_cookie_headers(
    #[case] note: &[u8],
    #[case] update: &str,
    #[case] expected: &str,
) {
    let first = redirect_reply("/v1/second", "ok; Path=/; Version=\u{ff10}");
    let redirect = redirect_reply("/v1/next", update);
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
    let domain = "route=domain; Domain=127.0.0.1; Path=/";
    let mut jar = redirects(&url, &["route=host; Path=/", domain]);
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
    let wrong_port = "route=one; Port=9000; Path=/";
    let jar = redirects(&url, &["route=ok; Port=8000; Path=/", wrong_port]);
    let next = url.join("/next").unwrap();
    assert_eq!(jar.cookies(&next).unwrap(), "route=ok");
    let other = Url::parse("http://127.0.0.1:9000/next").unwrap();
    assert_eq!(jar.cookies(&other), None);
}

#[rstest]
#[case::strict_epoch(2026_i32, "Thu, 01 Jan 1970 00:00:00 GMT", Some(0))]
#[case::no_clock(2026_i32, "Thu, 01 Jan 1970", Some(0))]
#[case::no_seconds(2026_i32, "Thu, 01 Jan 1970 00:00 +0000", Some(0))]
#[case::annotation(2026_i32, "Thu, 01 Jan 1970 00:00:00 +0000 (UTC)", Some(0))]
#[case::future_seventy(2026_i32, "10-Sep-70 20:00:00 +0000", Some(3_177_604_800))]
#[case::past_seventy(2019_i32, "10-Sep-70 20:00:00 +0000", Some(21_844_800))]
#[case::future_tie(2026_i32, "1 Jan 76", Some(3_345_062_400))]
#[case::shift_back(2026_i32, "1 Jan 77", Some(220_924_800))]
#[case::past_tie(2050_i32, "1 Jan 00", Some(946_684_800))]
#[case::shift_forward(2051_i32, "1 Jan 00", Some(4_102_444_800))]
#[case::strict_year(2026_i32, "Thu, 01 Jan 0070 00:00:00 GMT", None)]
#[case::loose_year(2026_i32, "01 Jan 0070 00:00:00 GMT", Some(3_155_760_000))]
#[case::rfc850(2026_i32, "Tuesday, 08-Feb-94 14:15:29 GMT", Some(760_716_929))]
#[case::colon_clock(2026_i32, "Wednesday 9/fEb/1994:22:23:32", Some(760_832_612))]
#[case::numeric_month(2026_i32, "2/1/1970 3:04", Some(97_440))]
#[case::ignored_zone(2026_i32, "1 Jan 1970 1:02:03 (EST)", Some(3_723))]
#[case::east(2026_i32, "1 Jan 1970 00:00 +0530 (I\x53T)", Some(-19_800))]
#[case::west(2026_i32, "1 Jan 1970 00:00 -0330", Some(12_600))]
#[case::short_east(2026_i32, "1 Jan 1970 00:00 +530", Some(-19_800))]
#[case::unsigned(2026_i32, "1 Jan 1970 00:00 0130", Some(-5_400))]
#[case::hours_west(2026_i32, "1 Jan 1970 00:00 -01", Some(3_600))]
#[case::minutes_west(2026_i32, "1 Jan 1970 00:00 -0030", Some(1_800))]
#[case::ut(2026_i32, "1 Jan 1970 00:00 ut", Some(0))]
#[case::utc(2026_i32, "1 Jan 1970 00:00 UTC", Some(0))]
#[case::zulu(2026_i32, "1 Jan 1970 00:00Z", Some(0))]
#[case::day_rollover(2026_i32, "31 Feb 1970", Some(5_270_400))]
#[case::clock_rollover(2026_i32, "1 Jan 1970 24:00:61", Some(86_461))]
#[case::before_epoch(2026_i32, "31 Dec 1969 23:59:59 -0100", None)]
#[case::year_overflow(2026_i32, "1 Jan 10000", None)]
#[case::day_overflow(2026_i32, "32 Jan 1970", None)]
#[case::second_overflow(2026_i32, "1 Jan 1970 00:00:62", None)]
#[case::unknown_zone(2026_i32, "1 Jan 1970 00:00 PST", None)]
#[case::short_zone(2026_i32, "1 Jan 1970 00:00 +1", None)]
#[case::long_zone(2026_i32, "1 Jan 1970 00:00 -12345", None)]
#[case::mixed_zone(2026_i32, "1 Jan 1970 00:00 03aa", None)]
#[case::colon_zone(2026_i32, "1 Jan 1970 00:00 +01:00", None)]
#[case::two_words(2026_i32, "1 Jan 1970 00:00 +01 (two words)", None)]
#[case::asctime(2026_i32, "Thu Jan  1 00:00:00 1970", None)]
#[case::iso_day(2026_i32, "1970-01-01", None)]
#[case::iso_compact(2026_i32, "19700102T030405Z", None)]
#[case::iso_offset(2026_i32, "1970/01/02 03:04:05 +05:30", None)]
#[case::quoted(2026_i32, "\" Thu, 01 Jan 0070 00:00:00 GMT \"", Some(3_155_760_000))]
#[case::double_quotes(2026_i32, "\"\"1 Jan 1970\"\"", None)]
#[case::three_digits(2026_i32, "1 Jan 999", Some(29_316_470_400))]
#[case::literal_year(2026_i32, "1 Jan 1000", None)]
#[case::last_second(2026_i32, "31/12/9999 23:59:59", Some(253_402_300_799))]
#[case::zero_day(2026_i32, "0 Jan 1970", None)]
#[case::zero_month(2026_i32, "1/0/1970", None)]
#[case::month_overflow(2026_i32, "1/13/1970", None)]
#[case::long_month(2026_i32, "1 January 1970", None)]
#[case::hour_overflow(2026_i32, "1 Jan 1970 25:00", None)]
#[case::minute_overflow(2026_i32, "1 Jan 1970 00:60", None)]
#[case::wide_offset(2026_i32, "1 Jan 1970 +9999", Some(-362_340))]
#[case::non_ascii(2026_i32, "1 Jan 1970 (\u{e9})", None)]
#[case::month_separator(2026_i32, "1 1_2 1970", Some(28_857_600))]
#[case::strict_rollover(2026_i32, "Sun, 01 Jan 1970 23:59:60 GMT", Some(86_400))]
#[case::short_west(2026_i32, "1 Jan 1970 00:00:00 -530", Some(19_800))]
#[case::hours_east(2026_i32, "1 Jan 1970 00:00:00 +01", Some(-3_600))]
#[case::loose_gmt(2026_i32, "Thu, 01 Jan 0070 00:00:00 gMt", Some(3_155_760_000))]
#[case::beyond_last_second(2026_i32, "31 Dec 9999 24:00:61 GMT", Some(253_402_300_799))]
#[case::year_digit_limit(2026_i32, &format!("1 Jan {}1970", "0".repeat(4_296)), Some(0))]
#[case::opening_quote(2026_i32, "\"1 Jan 1970", Some(0))]
#[case::closing_quote(2026_i32, "1 Jan 1970\"", Some(0))]
fn redirect_cookie_dates(#[case] year: i32, #[case] date: &str, #[case] expected: Option<i64>) {
    let url = Url::parse("http://host/start").unwrap();
    let now = OffsetDateTime::UNIX_EPOCH.replace_year(year).unwrap();
    let field = format!("route=test; Expires={date}");
    let (cookie, ..) = parse_redirect_cookie(&field, &url, now).unwrap();
    let actual = match cookie.expires {
        CookieExpiration::AtUtc(time) => Some(time.unix_timestamp()),
        CookieExpiration::SessionEnd => None,
    };
    assert_eq!(actual, expected);
}

#[rstest]
#[case::new_year_2026(2026_i32, "1 Jan 76", [2076_i32, 1976_i32])]
#[case::new_year_2027(2027_i32, "1 Jan 77", [2077_i32, 1977_i32])]
fn cookie_year_boundary(#[case] current: i32, #[case] date: &str, #[case] years: [i32; 2]) {
    let url = Url::parse("http://host/start").unwrap();
    let field = format!("route=test; Expires={date}");
    let january = |value| OffsetDateTime::UNIX_EPOCH.replace_year(value).unwrap();
    let utc = january(current).replace_minute(30).unwrap();
    let new_york = utc.to_offset(UtcOffset::from_hms(-5, 0, 0).unwrap());
    let actual =
        [utc, new_york].map(|now| parse_redirect_cookie(&field, &url, now).unwrap().0.expires);
    let expected = years.map(|value| CookieExpiration::AtUtc(january(value)));
    assert_eq!(actual, expected);
}

const ROUTE: &str = "route=ok; Path=/";

fn seeded_route() -> (Url, RedirectCookies, Url) {
    let url = Url::parse("http://host:8000/start").unwrap();
    let jar = redirects(&url, &[ROUTE]);
    let next = url.join("/next").unwrap();
    (url, jar, next)
}

#[rstest]
#[case::expired_before_port_check("Max-Age=0", true)]
#[case::no_clock("Expires=Thu, 01 Jan 1970", true)]
#[case::no_seconds("Expires=Thu, 01 Jan 1970 00:00 +0000", true)]
#[case::annotation("Expires=Thu, 01 Jan 1970 00:00:00 +0000 (UTC)", true)]
#[case::invalid("Expires=bad", false)]
#[case::skip_invalid("Expires; Expires=; Expires=bad; eXpIrEs=\"1 Jan 1970\"", true)]
#[case::past_first("Expires=1 Jan 1970; Expires=1 Jan 9999", true)]
#[case::future_first("Expires=1 Jan 9999; Expires=1 Jan 1970", false)]
#[case::age_first("Max-Age=3600; Expires=1 Jan 1970", false)]
#[case::age_last("Expires=1 Jan 1970; Max-Age=3600", false)]
#[case::delete_future("Expires=1 Jan 9999; Max-Age=0", true)]
fn first_valid_expiry(#[case] expiry: &str, #[case] deleted: bool) {
    let (url, mut jar, next) = seeded_route();
    jar.now = || OffsetDateTime::UNIX_EPOCH;
    let original = jar.cookies(&next).unwrap();
    assert_eq!(original, "route=ok");
    let update = HeaderValue::try_from(format!("route=gone; Path=/; Port=9000; {expiry}")).unwrap();
    jar.set_cookies(&cookie_fields(&[update]), &url);
    assert_eq!(jar.cookies(&next), (!deleted).then_some(original));
}

#[rstest]
#[case::asctime("Thu Jan  1 00:00:00 1970")]
#[case::strict_bad_month("Thu, 01 Jax 1970 00:00:00 GMT")]
#[case::excess_year_digits(&format!("1 Jan {}1970", "0".repeat(4_297)))]
fn session_cookie_ports(#[case] date: &str) {
    let (url, mut jar, next) = seeded_route();
    let fields = [
        format!("route=gone; Path=/; Expires={date}; Port=9000"),
        format!("region=west; Path=/; Expires={date}; Port=8000"),
        "other=ok; Path=/".to_owned(),
    ]
    .map(|field| HeaderValue::try_from(field).unwrap());
    jar.set_cookies(&cookie_fields(&fields), &url);
    let expected = "route=ok; region=west; other=ok";
    assert_eq!(jar.cookies(&next).unwrap(), expected);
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
    let fields = ["route=ok; Version=\u{ff10}", "port=yes; Port=\u{660},8000"];
    let mut jar = redirects(&url, &fields);
    let next = url.join("/v1").unwrap();
    assert_eq!(jar.cookies(&next).unwrap(), "route=ok; port=yes");
    let expired = HeaderValue::from_str("route=gone; Max-Age=\u{660}").unwrap();
    jar.set_cookies(&cookie_fields(&[expired]), &url);
    assert_eq!(jar.cookies(&next).unwrap(), "port=yes");
}

#[rstest]
#[case::latin1(b"other=chosen\xe9", "route=ok; region=west")]
#[case::utf8(b"other=chosen\xc3\xa9", "route=new; region=west")]
fn cookie_response_encoding(#[case] note: &[u8], #[case] expected: &str) {
    let (url, mut jar, next) = seeded_route();
    let update = HeaderValue::from_str("route=new; Path=/; Version=\u{660}").unwrap();
    let mut headers = cookie_fields(&[update, HeaderValue::from_static("region=west; Path=/")]);
    headers.insert("x-note", HeaderValue::from_bytes(note).unwrap());
    jar.set_cookies(&headers, &url);
    assert_eq!(jar.cookies(&next).unwrap(), expected);
}

#[rstest]
#[case::latin_last(b"region=west; Path=/; Comment=chosen\xe9", "route=ok; region=west")]
#[case::utf8_last(
    b"region=west; Path=/; Comment=chosen\xc3\xa9",
    "route=new; region=west"
)]
#[case::ascii_last(b"region=west; Path=/; Comment=chosen", "route=new; region=west")]
fn cookie_batch_encoding(#[case] sibling: &[u8], #[case] expected: &str) {
    let (url, mut jar, next) = seeded_route();
    let update = HeaderValue::from_str("route=new; Path=/; Version=\u{660}").unwrap();
    let region = HeaderValue::from_bytes(sibling).unwrap();
    let mut fields = [update, region];
    jar.set_cookies(&cookie_fields(&fields), &url);
    assert_eq!(jar.cookies(&next).unwrap(), expected);
    let mut fresh = redirects(&url, &[ROUTE]);
    fields.reverse();
    fresh.set_cookies(&cookie_fields(&fields), &url);
    assert_eq!(fresh.cookies(&next).unwrap(), expected);
    jar.set_cookies(&cookie_fields(&fields[1..]), &url);
    assert_eq!(jar.cookies(&next).unwrap(), "route=new; region=west");
}

#[test]
fn latin1_max_age_sibling() {
    let (url, mut jar, next) = seeded_route();
    let fields = [
        HeaderValue::from_str("route=gone; Path=/; Max-Age=\u{660}").unwrap(),
        HeaderValue::from_bytes(b"region=west; Path=/; Comment=chosen\xe9").unwrap(),
    ];
    jar.set_cookies(&cookie_fields(&fields), &url);
    assert_eq!(jar.cookies(&next).unwrap(), "route=ok; region=west");
    jar.set_cookies(&cookie_fields(&fields[..1]), &url);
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
    let (url, mut jar, next) = seeded_route();
    let invalid = HeaderValue::from_static(field);
    jar.set_cookies(&cookie_fields(&[invalid]), &url);
    assert_eq!(jar.cookies(&next).unwrap(), "route=ok");
}

#[test]
fn bare_max_age_siblings() {
    let url = Url::parse("http://host:8000/start").unwrap();
    let jar = redirects(&url, &[ROUTE, "bad=lost; Max-Age", "region=west; Path=/"]);
    let next = url.join("/next").unwrap();
    assert_eq!(jar.cookies(&next).unwrap(), "route=ok; region=west");
}

#[test]
fn max_age_overflow() {
    let (url, mut jar, next) = seeded_route();
    let positive = HeaderValue::from_static("route=new; Path=/; Max-Age=9223372036854775808");
    jar.set_cookies(&cookie_fields(&[positive]), &url);
    assert_eq!(jar.cookies(&next).unwrap(), "route=new");
    let negative = HeaderValue::from_static("route=gone; Path=/; Max-Age=-9223372036854775809");
    jar.set_cookies(&cookie_fields(&[negative]), &url);
    assert_eq!(jar.cookies(&next), None);
}

#[test]
fn max_age_digit_limit() {
    let (url, mut jar, next) = seeded_route();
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
    let (url, mut jar, next) = seeded_route();
    let padding = "0_".repeat(zeros);
    let updates = [
        format!("route=gone; Max-Age=-{padding}1"),
        format!("port=yes; Port=+{padding}9,8000"),
        format!("version=yes; Version=+{padding}0"),
    ]
    .map(|field| HeaderValue::try_from(field).unwrap());
    jar.set_cookies(&cookie_fields(&updates), &url);
    assert_eq!(jar.cookies(&next).unwrap(), expected);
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
    let fallback = "fallback=yes; Port=80";
    let fields = [fallback, "explicit=no; Port=8000", "bare=yes; Port"];
    let jar = redirects(&url, &fields);
    assert_eq!(jar.cookies(&url).unwrap(), "fallback=yes; bare=yes");
}

#[test]
fn redirect_cookie_paths() {
    let url = Url::parse("http://host/start").unwrap();
    let fields = ["base=yes; Path=/v1", "route=one; Path=/v1/api%2fsub"];
    let jar = redirects(&url, &fields);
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
    let parent = url.join("/v1").unwrap();
    assert_eq!(jar.cookies(&parent).unwrap(), "route=normal");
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
    let parent = url.join("/a%2Fb").unwrap();
    let next = url.join("/a%2Fb/next").unwrap();
    assert_eq!(jar.cookies(&parent).unwrap(), "plain=ok; explicit=ok");
    assert_eq!(jar.cookies(&next).unwrap(), "dir=ok; plain=ok; explicit=ok");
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
    let next = url.join("/next").unwrap();
    assert_eq!(jar.cookies(&next).unwrap(), "route=new");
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
    let fields = ["plain=yes; Path=/", "scoped=yes; Domain=localhost; Path=/"];
    let jar = redirects(&url, &fields);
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
