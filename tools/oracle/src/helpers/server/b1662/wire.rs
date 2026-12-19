use axum::body::Body;
use axum::http::Request;
use axum::http::header::CONTENT_TYPE;
use betterlite_oracle_helper_api::error::HelperError;
use serde_json::Value;

use super::fakes;

pub(crate) const UPLOADS_TOKEN: &str = "<uploads>";
const GENERATED_PREFIX: &str = "logo_";

pub(crate) fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: "Internal".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

pub(crate) fn json_request(
    method: &str,
    uri: &str,
    payload: &[u8],
    role: Option<&str>,
) -> Result<Request<Body>, Box<HelperError>> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(CONTENT_TYPE, "application/json");
    if let Some(role_name) = role {
        builder = builder.extension(fakes::auth_context(role_name)?);
    }
    builder
        .body(Body::from(payload.to_vec()))
        .map_err(|error| failure(error.to_string()))
}

// the multipart body a browser sends for one file part, always under the same boundary
pub(crate) fn multipart_request(
    filename: Option<&str>,
    content: &[u8],
    role: Option<&str>,
) -> Result<Request<Body>, Box<HelperError>> {
    let mut body = Vec::new();
    body.extend_from_slice(b"--b\r\n");
    match filename {
        Some(name) => {
            body.extend_from_slice(b"Content-Disposition: form-data; name=\"file\"; filename=\"");
            body.extend_from_slice(name.as_bytes());
            body.extend_from_slice(b"\"\r\n\r\n");
        }
        None => body.extend_from_slice(b"Content-Disposition: form-data; name=\"file\"\r\n\r\n"),
    }
    body.extend_from_slice(content);
    body.extend_from_slice(b"\r\n--b--\r\n");
    let mut builder = Request::builder()
        .method("POST")
        .uri("/upload/logo")
        .header(CONTENT_TYPE, "multipart/form-data; boundary=b");
    if let Some(role_name) = role {
        builder = builder.extension(fakes::auth_context(role_name)?);
    }
    builder
        .body(Body::from(body))
        .map_err(|error| failure(error.to_string()))
}

// logo_<uuid4().hex><extension>: the hex is random, so both sides replace it with <uuid>
pub(crate) fn normalized_name(filename: &str) -> String {
    let Some(rest) = filename.strip_prefix(GENERATED_PREFIX) else {
        return filename.to_owned();
    };
    let Some(dot) = rest.rfind('.') else {
        return filename.to_owned();
    };
    let Some(identifier) = rest.get(..dot) else {
        return filename.to_owned();
    };
    let extension = rest.get(dot..).unwrap_or_default();
    let generated =
        identifier.len() == 32 && identifier.bytes().all(|byte| byte.is_ascii_hexdigit());
    if generated {
        format!("{GENERATED_PREFIX}<uuid>{extension}")
    } else {
        filename.to_owned()
    }
}

// the installation root differs, so file_path keeps only the uploads folder and the generated name
pub(crate) fn normalize_upload_body(body: &mut Value) {
    let Value::Object(fields) = body else {
        return;
    };
    let Some(Value::String(filename)) = fields.get("filename").cloned() else {
        return;
    };
    let name = normalized_name(&filename);
    if fields.contains_key("file_path") {
        fields.insert(
            "file_path".to_owned(),
            Value::String(format!("{UPLOADS_TOKEN}/{name}")),
        );
    }
    fields.insert("filename".to_owned(), Value::String(name));
}
