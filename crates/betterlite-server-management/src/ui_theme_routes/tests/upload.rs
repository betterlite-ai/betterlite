use std::fs;
use std::path::Path;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use super::support::{
    audits, environment_saves, get_theme, harness, json, multipart, saved_configs, send, setup,
    upload, upload_with_type,
};
use crate::ui_theme_routes::UPLOADS_DIRECTORY;
use crate::ui_theme_routes::error::INVALID_FILE_TYPE;
use crate::ui_theme_routes::logo::{MAX_REQUEST_BYTES, UPLOAD_MESSAGE};
use crate::ui_theme_routes::uploads_directory;

const FIVE_MIB: usize = 5_242_880;
const FIVE_MIB_AND_ONE: usize = 5_242_881;

fn is_generated_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("logo_") else {
        return false;
    };
    let Some(identifier) = rest.strip_suffix(".png") else {
        return false;
    };
    identifier.len() == 32 && identifier.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn stored_path(body: &JsonValue) -> &str {
    body["file_path"].as_str().expect("a file path")
}

#[tokio::test]
async fn without_a_caller_is_unauthorized() {
    let harness = harness(setup(json("{}")));
    let request = upload(multipart(Some("logo.png"), b"bytes"), None);
    let (status, body) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, json(r#"{"detail": "Authentication required"}"#));
}

#[rstest]
#[case::internal_user("internal_user")]
#[case::proxy_admin_viewer("proxy_admin_viewer")]
#[tokio::test]
async fn rejects_roles_other_than_proxy_admin(#[case] role: &str) {
    let harness = harness(setup(json("{}")));
    let request = upload(multipart(Some("logo.png"), b"bytes"), Some(role));
    let (status, body) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{role}");
    assert_eq!(
        body,
        json(r#"{"detail": "Only proxy admins can upload a UI logo."}"#),
        "{role}"
    );
}

#[tokio::test]
async fn stores_the_new_name_and_bytes_for_an_uppercase_suffix() {
    let harness = harness(setup(json("{}")));
    let content = b"the logo bytes";
    let request = upload(
        multipart(Some("BRAND.LOGO.PNG"), b"the logo bytes"),
        Some("proxy_admin"),
    );
    let (status, body) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["message"], UPLOAD_MESSAGE);
    assert_eq!(body["status"], "success");
    assert_eq!(body["file_size"], content.len());
    let filename = body["filename"].as_str().expect("a filename");
    assert!(is_generated_name(filename), "{filename}");
    let path = Path::new(stored_path(&body));
    assert!(path.starts_with(&harness.state.uploads));
    assert_eq!(&fs::read(path).unwrap(), content);
}

#[tokio::test]
async fn accepts_an_empty_image() {
    let harness = harness(setup(json("{}")));
    let request = upload(multipart(Some("empty.svg"), b""), Some("proxy_admin"));
    let (status, body) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["file_size"], 0_usize);
    assert!(fs::read(stored_path(&body)).unwrap().is_empty());
}

#[tokio::test]
async fn accepts_exactly_five_mib() {
    let harness = harness(setup(json("{}")));
    let content = vec![b'x'; FIVE_MIB];
    let request = upload(multipart(Some("logo.png"), &content), Some("proxy_admin"));
    let (status, body) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["file_size"], FIVE_MIB);
    assert_eq!(fs::read(stored_path(&body)).unwrap().len(), FIVE_MIB);
}

#[tokio::test]
async fn rejects_one_byte_over_five_mib() {
    let harness = harness(setup(json("{}")));
    let content = vec![b'x'; FIVE_MIB_AND_ONE];
    let request = upload(multipart(Some("logo.png"), &content), Some("proxy_admin"));
    let (status, body) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        json(r#"{"detail": "File size too large. Maximum size is 5MB."}"#)
    );
}

#[tokio::test]
async fn checks_the_suffix_before_the_size() {
    let harness = harness(setup(json("{}")));
    let content = vec![b'x'; FIVE_MIB_AND_ONE];
    let request = upload(multipart(Some("logo.txt"), &content), Some("proxy_admin"));
    let (status, body) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], INVALID_FILE_TYPE);
}

#[rstest]
#[case::gif("logo.gif")]
#[case::bmp("logo.bmp")]
#[case::missing("logo")]
#[case::double_extension("logo.tar.gz")]
#[tokio::test]
async fn rejects_unknown_and_missing_suffixes(#[case] name: &str) {
    let harness = harness(setup(json("{}")));
    let request = upload(multipart(Some(name), b"bytes"), Some("proxy_admin"));
    let (status, body) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
    assert_eq!(body["detail"], INVALID_FILE_TYPE, "{name}");
}

#[tokio::test]
async fn rejects_a_missing_filename() {
    let harness = harness(setup(json("{}")));
    let request = upload(multipart(None, b"bytes"), Some("proxy_admin"));
    let (status, body) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], INVALID_FILE_TYPE);
}

#[tokio::test]
async fn does_not_inspect_the_image_bytes() {
    let harness = harness(setup(json("{}")));
    let content = b"not an image at all";
    let request = upload(multipart(Some("logo.jpeg"), content), Some("proxy_admin"));
    let (status, body) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&fs::read(stored_path(&body)).unwrap(), content);
}

#[tokio::test]
async fn keeps_the_destination_independent_of_the_filename() {
    let harness = harness(setup(json("{}")));
    let request = upload(
        multipart(Some("../../outside.png"), b"bytes"),
        Some("proxy_admin"),
    );
    let (status, body) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::OK);
    let filename = body["filename"].as_str().expect("a filename");
    assert!(is_generated_name(filename), "{filename}");
    assert_eq!(
        Path::new(stored_path(&body)),
        harness.state.uploads.join(filename)
    );
}

#[tokio::test]
async fn leaves_the_theme_unchanged() {
    let harness = harness(setup(json("{}")));
    let request = upload(multipart(Some("logo.png"), b"bytes"), Some("proxy_admin"));
    let (upload_status, _upload_body) = send(harness.keyed.clone(), request).await;
    assert_eq!(upload_status, StatusCode::OK);
    assert!(saved_configs(&harness.storage).is_empty());
    assert!(environment_saves(&harness.storage).is_empty());
    assert!(audits(&harness.audit).is_empty());
    let (status, body) = send(harness.public.clone(), get_theme()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["values"],
        json(r#"{"logo_url": null, "logo_url_dark": null, "favicon_url": null}"#)
    );
}

#[tokio::test]
async fn reports_a_disk_failure() {
    let blocker = tempfile::tempdir().expect("a blocker directory");
    let blocker_file = blocker.path().join("blocker");
    fs::write(&blocker_file, b"x").expect("the blocker file");
    let mut case = setup(json("{}"));
    case.uploads = Some(blocker_file.join(UPLOADS_DIRECTORY));
    let harness = harness(case);
    let request = upload(multipart(Some("logo.png"), b"bytes"), Some("proxy_admin"));
    let (status, body) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        json(r#"{"error": {"message": "Internal server error", "type": "internal_server_error"}}"#)
    );
}

#[tokio::test]
async fn rejects_a_body_over_the_request_cap() {
    let harness = harness(setup(json("{}")));
    let body = vec![b'x'; MAX_REQUEST_BYTES.saturating_add(1)];
    let request = upload_with_type(
        "multipart/form-data; boundary=testboundary",
        body,
        Some("proxy_admin"),
    );
    let (status, response) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response,
        json(r#"{"detail": "File size too large. Maximum size is 5MB."}"#)
    );
}

#[tokio::test]
async fn rejects_a_body_that_is_not_multipart() {
    let harness = harness(setup(json("{}")));
    let request = upload_with_type("application/json", b"{}".to_vec(), Some("proxy_admin"));
    let (status, body) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, json(r#"{"detail": "Invalid multipart form data."}"#));
}

#[tokio::test]
async fn rejects_a_body_without_a_file_part() {
    let harness = harness(setup(json("{}")));
    let body = b"--testboundary\r\nContent-Disposition: form-data; name=\"other\"\r\n\r\nx\r\n--testboundary--\r\n".to_vec();
    let request = upload_with_type(
        "multipart/form-data; boundary=testboundary",
        body,
        Some("proxy_admin"),
    );
    let (status, response) = send(harness.keyed.clone(), request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response,
        json(r#"{"detail": "Invalid multipart form data."}"#)
    );
}

#[test]
fn uploads_directory_is_named_uploads() {
    assert!(uploads_directory().ends_with(UPLOADS_DIRECTORY));
}
