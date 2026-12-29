#![cfg(test)]

mod vertex_routes;

use axum::http::StatusCode;

use self::vertex_routes::{UPLOAD_ROW, app, call, upload_request};

#[tokio::test]
async fn direct_vertex_upload_without_team_reports_missing_bucket() {
    let source = "
config: |
  general_settings: {master_key: oracle-master}
env: {}
";
    let gateway = app(source, "http://127.0.0.1:1");
    let response = call(
        gateway,
        upload_request(None, UPLOAD_ROW),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(
        response.contains("GCS bucket_name is required"),
        "{response}"
    );
}
