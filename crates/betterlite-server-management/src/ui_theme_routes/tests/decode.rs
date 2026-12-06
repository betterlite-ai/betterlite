use betterlite_config::ui_theme::UIThemeConfig;
use serde_json::json;

use super::support::{multipart, object};
use crate::ui_theme_routes::error::ThemeError;
use crate::ui_theme_routes::logo::{MAX_LOGO_BYTES, decode_logo_upload, lowercase_extension};
use crate::ui_theme_routes::model::{
    ThemeDecodeError, UrlSyntaxError, decode_ui_theme_request, is_public_http_url, stored_theme,
    theme_environment_changes, validate_public_image_url,
};

const BOUNDED_READ: usize = 5_242_881;

#[test]
fn decodes_supplied_null_and_blank_values() {
    let theme = decode_ui_theme_request(
        json!({"logo_url": null, "logo_url_dark": " ", "favicon_url": "https://cdn.example.com/f.ico"})
            .to_string()
            .as_bytes(),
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

#[test]
fn rejects_bodies_that_are_not_objects() {
    let bodies: [&[u8]; 4] = [b"[1]", b"5", b"null", b"\"x\""];
    for body in bodies {
        let error = decode_ui_theme_request(body).unwrap_err();
        assert!(matches!(error, ThemeDecodeError::NotAnObject), "{body:?}");
    }
}

#[test]
fn rejects_a_field_that_is_not_a_string() {
    let cases = [
        (r#"{"logo_url":5}"#, "logo_url"),
        (r#"{"logo_url_dark":[]}"#, "logo_url_dark"),
        (r#"{"favicon_url":{}}"#, "favicon_url"),
    ];
    for (body, field_name) in cases {
        let error = decode_ui_theme_request(body.as_bytes()).unwrap_err();
        let ThemeDecodeError::Field { field, .. } = error else {
            panic!("the body {body} is not a field error");
        };
        assert_eq!(field, field_name);
    }
}

#[test]
fn rejects_malformed_json() {
    let bodies: [&[u8]; 3] = [b"{", b"", b"{\"logo_url\":}"];
    for body in bodies {
        let error = decode_ui_theme_request(body).unwrap_err();
        assert!(matches!(error, ThemeDecodeError::Json(_)), "{body:?}");
    }
}

#[test]
fn accepts_public_http_urls() {
    for value in [
        "https://cdn.example.com/logo.png",
        "HTTP://EXAMPLE.COM/LOGO.PNG",
        " http://localhost:4000/logo ",
        "https://user:pass@cdn.example.com/logo",
        "https://cdn.example.com?size=1",
        "https://[::1]:8443/logo",
    ] {
        assert!(is_public_http_url(value).unwrap(), "{value}");
    }
}

#[test]
fn rejects_blank_local_and_non_http_values() {
    for value in [
        "",
        "   ",
        "/etc/passwd",
        "file:///etc/passwd",
        "ftp://cdn.example.com/logo.png",
        "//cdn.example.com/logo.png",
        "https:///logo.png",
        "cdn.example.com/logo.png",
        "https:cdn.example.com",
        "mailto:user@example.com",
    ] {
        assert!(!is_public_http_url(value).unwrap(), "{value}");
    }
}

#[test]
fn reports_invalid_ipv6_brackets() {
    for value in ["http://[broken", "https://exa]mple.com/x", "http://[::1/x"] {
        let error = is_public_http_url(value).unwrap_err();
        assert_eq!(error, UrlSyntaxError, "{value}");
    }
}

#[test]
fn accepts_null_blank_and_public_theme_values() {
    for value in [
        None,
        Some(""),
        Some("   "),
        Some("https://cdn.example.com/logo.png"),
        Some(" https://cdn.example.com/logo "),
    ] {
        validate_public_image_url("logo_url", value).unwrap();
    }
}

#[test]
fn rejects_local_and_non_http_theme_values() {
    for value in [
        "/etc/passwd",
        "file:///etc/passwd",
        "ftp://cdn.example.com/logo.png",
        "//cdn.example.com/logo.png",
    ] {
        let error = validate_public_image_url("favicon_url", Some(value)).unwrap_err();
        let ThemeError::InvalidUrl(message) = error else {
            panic!("the value {value} is not an invalid URL");
        };
        assert_eq!(
            message,
            "Invalid favicon_url: must be an http(s) URL with a host. Local filesystem paths and non-http schemes are not allowed."
        );
    }
}

#[test]
fn malformed_url_syntax_in_a_theme_field_is_internal() {
    let error = validate_public_image_url("logo_url", Some("http://[broken")).unwrap_err();
    let ThemeError::Internal(message) = error else {
        panic!("the malformed URL is not an internal error");
    };
    assert_eq!(message, "Invalid IPv6 URL");
}

#[test]
fn lowercases_the_final_suffix() {
    let cases = [
        ("logo.PNG", ".png"),
        ("LOGO.JPEG", ".jpeg"),
        ("a.tar.Gz", ".gz"),
        ("logo..png", ".png"),
        ("../evil.png", ".png"),
        ("logo.", "."),
        ("logo", ""),
        (".hidden", ""),
        ("dir.png/evil", ""),
    ];
    for (filename, extension) in cases {
        assert_eq!(lowercase_extension(filename), extension, "{filename}");
    }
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
    let absent = stored_theme(&object(json!({}))).unwrap();
    assert_eq!(absent, UIThemeConfig::default());
    let null_section = stored_theme(&object(json!({"litellm_settings": null}))).unwrap();
    assert_eq!(null_section, UIThemeConfig::default());
    let null_block = stored_theme(&object(
        json!({"litellm_settings": {"ui_theme_config": null}}),
    ))
    .unwrap();
    assert_eq!(null_block, UIThemeConfig::default());
    let stored = stored_theme(&object(
        json!({"litellm_settings": {"ui_theme_config": {"logo_url": "/srv/logo.png"}}}),
    ))
    .unwrap();
    assert_eq!(stored.logo_url.as_deref(), Some("/srv/logo.png"));
}

#[test]
fn stored_theme_reports_unreadable_blocks() {
    for values in [
        json!({"litellm_settings": "oops"}),
        json!({"litellm_settings": {"ui_theme_config": []}}),
        json!({"litellm_settings": {"ui_theme_config": {"logo_url": 5}}}),
    ] {
        let error = stored_theme(&object(values)).unwrap_err();
        assert!(matches!(error, ThemeError::Internal(_)));
    }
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

#[test]
fn rejects_missing_or_invalid_boundaries() {
    let body = multipart(Some("logo.png"), b"bytes");
    let too_long = "x".repeat(71);
    let content_types = [
        None,
        Some("application/json"),
        Some("multipart/form-data"),
        Some("multipart/form-data; boundary="),
        Some("multipart/form-data; boundary=a\rb"),
    ];
    for content_type in content_types {
        let error = decode_logo_upload(content_type, &body).unwrap_err();
        assert!(matches!(error, ThemeError::Multipart), "{content_type:?}");
    }
    let long_boundary = format!("multipart/form-data; boundary={too_long}");
    let error = decode_logo_upload(Some(long_boundary.as_str()), &body).unwrap_err();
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
