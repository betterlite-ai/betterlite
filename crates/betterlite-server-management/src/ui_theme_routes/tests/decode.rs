use betterlite_config::sections::settings::JsonValue;
use betterlite_config::ui_theme::UIThemeConfig;
use rstest::rstest;

use super::support::{json, multipart, object};
use crate::ui_theme_routes::error::ThemeError;
use crate::ui_theme_routes::logo::{MAX_LOGO_BYTES, decode_logo_upload, lowercase_extension};
use crate::ui_theme_routes::model::{
    ThemeDecodeError, decode_ui_theme_request, stored_theme, theme_environment_changes,
};
use crate::ui_theme_routes::url::{UrlSyntaxError, is_public_http_url, validate_public_image_url};

const BOUNDED_READ: usize = 5_242_881;

#[test]
fn decodes_supplied_null_and_blank_values() {
    let theme = decode_ui_theme_request(
        br#"{"logo_url": null, "logo_url_dark": " ", "favicon_url": "https://cdn.example.com/f.ico"}"#,
    )
    .unwrap();
    assert_eq!(theme.logo_url, None);
    assert_eq!(theme.logo_url_dark.as_deref(), Some(" "));
    assert_eq!(
        theme.favicon_url.as_deref(),
        Some("https://cdn.example.com/f.ico")
    );
}

#[test]
fn ignores_unknown_fields() {
    let theme =
        decode_ui_theme_request(br#"{"logo_url":"/srv/logo.png","unknown":{"deep":1}}"#).unwrap();
    assert_eq!(theme.logo_url.as_deref(), Some("/srv/logo.png"));
    assert_eq!(theme.logo_url_dark, None);
}

#[rstest]
#[case::array(b"[1]")]
#[case::number(b"5")]
#[case::null(b"null")]
#[case::string(br#""x""#)]
fn rejects_bodies_that_are_not_objects(#[case] body: &[u8]) {
    let error = decode_ui_theme_request(body).unwrap_err();
    assert!(matches!(error, ThemeDecodeError::NotAnObject), "{body:?}");
}

#[rstest]
#[case::logo_url(r#"{"logo_url":5}"#, "logo_url")]
#[case::logo_url_dark(r#"{"logo_url_dark":[]}"#, "logo_url_dark")]
#[case::favicon_url(r#"{"favicon_url":{}}"#, "favicon_url")]
fn rejects_a_field_that_is_not_a_string(#[case] body: &str, #[case] field_name: &str) {
    let error = decode_ui_theme_request(body.as_bytes()).unwrap_err();
    let ThemeDecodeError::Field { field, .. } = error else {
        panic!("the body {body} is not a field error");
    };
    assert_eq!(field, field_name);
}

#[rstest]
#[case::open_brace(b"{")]
#[case::missing_value(b"{\"logo_url\":}")]
fn rejects_malformed_json(#[case] body: &[u8]) {
    let error = decode_ui_theme_request(body).unwrap_err();
    assert!(matches!(error, ThemeDecodeError::Json(_)), "{body:?}");
}

#[test]
fn reports_an_empty_body_as_missing() {
    let error = decode_ui_theme_request(b"").unwrap_err();
    assert!(matches!(error, ThemeDecodeError::Missing));
}

#[rstest]
#[case("https://cdn.example.com/logo.png")]
#[case("HTTP://EXAMPLE.COM/LOGO.PNG")]
#[case(" http://localhost:4000/logo ")]
#[case("https://user:pass@cdn.example.com/logo")]
#[case("https://cdn.example.com?size=1")]
#[case("https://[::1]:8443/logo")]
fn accepts_public_http_urls(#[case] value: &str) {
    assert!(is_public_http_url(value).unwrap(), "{value}");
}

#[rstest]
#[case("")]
#[case("   ")]
#[case("/etc/passwd")]
#[case("file:///etc/passwd")]
#[case("ftp://cdn.example.com/logo.png")]
#[case("//cdn.example.com/logo.png")]
#[case("https:///logo.png")]
#[case("cdn.example.com/logo.png")]
#[case("https:cdn.example.com")]
#[case("mailto:user@example.com")]
fn rejects_blank_local_and_non_http_values(#[case] value: &str) {
    assert!(!is_public_http_url(value).unwrap(), "{value}");
}

#[rstest]
#[case("http://[broken")]
#[case("https://exa]mple.com/x")]
#[case("http://[::1/x")]
fn reports_invalid_ipv6_brackets(#[case] value: &str) {
    let error = is_public_http_url(value).unwrap_err();
    assert_eq!(error, UrlSyntaxError, "{value}");
}

#[test]
fn does_not_treat_a_scheme_that_starts_with_a_digit_as_a_scheme() {
    assert!(!is_public_http_url("1http://[broken").unwrap());
}

#[rstest]
#[case::null(None)]
#[case::empty(Some(""))]
#[case::blank(Some("   "))]
#[case::absolute(Some("https://cdn.example.com/logo.png"))]
#[case::padded(Some(" https://cdn.example.com/logo "))]
fn accepts_null_blank_and_public_theme_values(#[case] value: Option<&str>) {
    validate_public_image_url("logo_url", value).unwrap();
}

#[rstest]
#[case("/etc/passwd")]
#[case("file:///etc/passwd")]
#[case("ftp://cdn.example.com/logo.png")]
#[case("//cdn.example.com/logo.png")]
fn rejects_local_and_non_http_theme_values(#[case] value: &str) {
    let error = validate_public_image_url("favicon_url", Some(value)).unwrap_err();
    let ThemeError::InvalidUrl(message) = error else {
        panic!("the value {value} is not an invalid URL");
    };
    assert_eq!(
        message,
        "Invalid favicon_url: must be an http(s) URL with a host. Local filesystem paths and non-http schemes are not allowed."
    );
}

#[test]
fn malformed_url_syntax_in_a_theme_field_is_internal() {
    let error = validate_public_image_url("logo_url", Some("http://[broken")).unwrap_err();
    let ThemeError::UrlSyntax { source } = error else {
        panic!("the malformed URL is not a URL syntax error");
    };
    assert_eq!(source, UrlSyntaxError);
}

#[rstest]
#[case("logo.PNG", ".png")]
#[case("LOGO.JPEG", ".jpeg")]
#[case("a.tar.Gz", ".gz")]
#[case("logo..png", ".png")]
#[case("../evil.png", ".png")]
#[case("logo.", ".")]
#[case("logo", "")]
#[case(".hidden", "")]
#[case("dir.png/evil", "")]
fn lowercases_the_final_suffix(#[case] filename: &str, #[case] extension: &str) {
    assert_eq!(lowercase_extension(filename), extension, "{filename}");
}

#[test]
fn environment_changes_keep_only_nonblank_values() {
    let theme = UIThemeConfig {
        logo_url: Some(" https://cdn.example.com/logo.png ".to_owned()),
        logo_url_dark: Some("   ".to_owned()),
        favicon_url: None,
    };
    let changes = theme_environment_changes(&theme);
    assert_eq!(changes.len(), 3);
    assert_eq!(
        changes["UI_LOGO_PATH"],
        Some(" https://cdn.example.com/logo.png ".to_owned())
    );
    assert_eq!(changes["UI_LOGO_PATH_DARK"], None);
    assert_eq!(changes["LITELLM_FAVICON_URL"], None);
}

#[test]
fn stored_theme_reads_absent_null_and_stored_blocks() {
    let absent = stored_theme(&object(json("{}"))).unwrap();
    assert_eq!(absent, UIThemeConfig::default());
    let null_section = stored_theme(&object(json(r#"{"litellm_settings": null}"#))).unwrap();
    assert_eq!(null_section, UIThemeConfig::default());
    let null_block = stored_theme(&object(json(
        r#"{"litellm_settings": {"ui_theme_config": null}}"#,
    )))
    .unwrap();
    assert_eq!(null_block, UIThemeConfig::default());
    let stored = stored_theme(&object(json(
        r#"{"litellm_settings": {"ui_theme_config": {"logo_url": "/srv/logo.png"}}}"#,
    )))
    .unwrap();
    assert_eq!(stored.logo_url.as_deref(), Some("/srv/logo.png"));
}

#[rstest]
#[case::not_an_object(json(r#"{"litellm_settings": "oops"}"#))]
#[case::block_is_an_array(json(r#"{"litellm_settings": {"ui_theme_config": []}}"#))]
#[case::field_is_a_number(json(r#"{"litellm_settings": {"ui_theme_config": {"logo_url": 5}}}"#))]
fn stored_theme_reports_unreadable_blocks(#[case] values: JsonValue) {
    let error = stored_theme(&object(values)).unwrap_err();
    assert!(matches!(
        error,
        ThemeError::Internal(_) | ThemeError::StoredTheme { .. }
    ));
}

#[test]
fn decodes_the_file_part_metadata_and_content() {
    let body = multipart(Some("logo.png"), b"the logo");
    let upload =
        decode_logo_upload(Some("multipart/form-data; boundary=testboundary"), &body).unwrap();
    assert_eq!(upload.filename, Some("logo.png"));
    assert_eq!(upload.content, b"the logo");
}

#[test]
fn picks_the_file_part_among_others() {
    let body = b"--testboundary\r\nContent-Disposition: form-data; name=\"description\"\r\n\r\na logo\r\n--testboundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"logo.svg\"\r\n\r\n<svg/>\r\n--testboundary--\r\n";
    let upload =
        decode_logo_upload(Some("multipart/form-data; boundary=testboundary"), body).unwrap();
    assert_eq!(upload.filename, Some("logo.svg"));
    assert_eq!(upload.content, b"<svg/>");
}

#[test]
fn keeps_the_first_name_parameter_of_a_file_part() {
    let body = b"--testboundary\r\nContent-Disposition: form-data; name=\"file\"; name=\"other\"\r\n\r\nbytes\r\n--testboundary--\r\n";
    let upload =
        decode_logo_upload(Some("multipart/form-data; boundary=testboundary"), body).unwrap();
    assert_eq!(upload.content, b"bytes");
}

#[test]
fn keeps_the_first_filename_parameter_of_a_file_part() {
    let body = b"--testboundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.png\"; filename=\"b.png\"\r\n\r\nbytes\r\n--testboundary--\r\n";
    let upload =
        decode_logo_upload(Some("multipart/form-data; boundary=testboundary"), body).unwrap();
    assert_eq!(upload.filename, Some("a.png"));
}

#[test]
fn accepts_quoted_and_unquoted_boundaries() {
    let body = multipart(Some("logo.png"), b"bytes");
    let quoted = decode_logo_upload(
        Some("multipart/form-data; boundary=\"testboundary\""),
        &body,
    )
    .unwrap();
    let unquoted =
        decode_logo_upload(Some("Multipart/Form-Data; boundary=testboundary"), &body).unwrap();
    assert_eq!(quoted.content, unquoted.content);
    assert_eq!(quoted.filename, unquoted.filename);
}

#[rstest]
#[case::absent(None)]
#[case::json(Some("application/json"))]
#[case::no_boundary(Some("multipart/form-data"))]
#[case::empty_boundary(Some("multipart/form-data; boundary="))]
#[case::control_byte(Some("multipart/form-data; boundary=a\rb"))]
fn rejects_missing_or_invalid_boundaries(#[case] content_type: Option<&str>) {
    let body = multipart(Some("logo.png"), b"bytes");
    let error = decode_logo_upload(content_type, &body).unwrap_err();
    assert!(matches!(error, ThemeError::Multipart), "{content_type:?}");
}

#[test]
fn rejects_a_boundary_over_the_limit() {
    let boundary = "x".repeat(71);
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"logo.png\"\r\n\r\nbytes\r\n--{boundary}--\r\n"
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let error = decode_logo_upload(Some(content_type.as_str()), body.as_bytes()).unwrap_err();
    assert!(matches!(error, ThemeError::Multipart));
}

#[test]
fn rejects_a_control_byte_boundary_that_matches_the_body() {
    let boundary = "a\rb";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"logo.png\"\r\n\r\nbytes\r\n--{boundary}--\r\n"
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let error = decode_logo_upload(Some(content_type.as_str()), body.as_bytes()).unwrap_err();
    assert!(matches!(error, ThemeError::Multipart));
}

#[test]
fn accepts_a_boundary_at_the_length_limit() {
    let boundary = "x".repeat(70);
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"logo.png\"\r\n\r\nbytes\r\n--{boundary}--\r\n"
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let upload = decode_logo_upload(Some(&content_type), body.as_bytes()).unwrap();
    assert_eq!(upload.content, b"bytes");
}

fn header_body(header_bytes: usize) -> Vec<u8> {
    let mut headers =
        b"Content-Disposition: form-data; name=\"file\"; filename=\"logo.png\"\r\nX-Padding: "
            .to_vec();
    headers.resize(header_bytes, b'x');
    let mut body = b"--testboundary\r\n".to_vec();
    body.extend_from_slice(&headers);
    body.extend_from_slice(b"\r\n\r\nbytes\r\n--testboundary--\r\n");
    body
}

#[test]
fn accepts_a_header_block_at_the_limit() {
    let body = header_body(0x0001_0000);
    let upload =
        decode_logo_upload(Some("multipart/form-data; boundary=testboundary"), &body).unwrap();
    assert_eq!(upload.content, b"bytes");
}

#[test]
fn rejects_a_header_block_over_the_limit() {
    let body = header_body(0x0001_0001);
    let error =
        decode_logo_upload(Some("multipart/form-data; boundary=testboundary"), &body).unwrap_err();
    assert!(matches!(error, ThemeError::Multipart));
}

#[test]
fn caps_the_content_at_the_bounded_read() {
    let content = vec![b'x'; MAX_LOGO_BYTES.saturating_add(10)];
    let body = multipart(Some("logo.png"), &content);
    let upload =
        decode_logo_upload(Some("multipart/form-data; boundary=testboundary"), &body).unwrap();
    assert_eq!(upload.content.len(), BOUNDED_READ);
}

#[test]
fn treats_a_boundary_marker_inside_content_as_content() {
    let content = b"start\r\n--testboundaryX\r\nend";
    let body = multipart(Some("logo.png"), content);
    let upload =
        decode_logo_upload(Some("multipart/form-data; boundary=testboundary"), &body).unwrap();
    assert_eq!(upload.content, content);
}
