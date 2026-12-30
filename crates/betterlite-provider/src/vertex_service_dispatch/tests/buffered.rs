#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::api::file_content_stream::target::ContentReply;
use betterlite_logging::gcs_client::gcs_storage_auth::initialization_behaviors::initialize;
use betterlite_logging::gcs_mock::auth::{
    AccessToken, EnsureAccessToken, GetTokenAndUrl, TokenAndUrl, VertexAuth,
};
use betterlite_logging::gcs_mock::client::{GcsHttpClient, GcsHttpResponse};
use betterlite_logging::gcs_mock::request::GcsRequest;
use betterlite_openai::files::records::FileContentRequest;
use betterlite_vertex::vertex_batch_download::records::ConversionContext;
use http::HeaderMap;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use uuid::Uuid;

use crate::vertex_service_dispatch::{download::buffered, files::Storage};

#[derive(Clone, Debug)]
struct Bucket;

#[async_trait]
impl VertexAuth for Bucket {
    type Error = io::Error;
    async fn ensure_access_token_async(
        &self,
        request: EnsureAccessToken,
    ) -> Result<AccessToken, Self::Error> {
        assert_eq!(request.credentials.unwrap().expose_secret(), "chosen.json");
        Ok(AccessToken {
            token: SecretString::from("read"),
            project_id: "p".to_owned(),
        })
    }
    fn ensure_access_token(&self, _request: EnsureAccessToken) -> Result<AccessToken, Self::Error> {
        Err(io::Error::other("expected async authorization"))
    }
    fn get_token_and_url(&self, request: GetTokenAndUrl) -> Result<TokenAndUrl, Self::Error> {
        Ok(TokenAndUrl {
            token: request.auth_header.unwrap(),
            url: "https://storage.googleapis.com".to_owned(),
        })
    }
}

#[async_trait]
impl GcsHttpClient for Bucket {
    type Error = Infallible;
    async fn send(&self, request: GcsRequest) -> Result<GcsHttpResponse, Self::Error> {
        let GcsRequest::Get(read) = request else {
            panic!("expected a download");
        };
        assert!(
            read.url
                .starts_with("https://storage.googleapis.com/storage/v1/b/docs/o/")
        );
        assert!(read.url.ends_with("?alt=media"));
        assert_eq!(read.headers["authorization"], "Bearer read");
        Ok(GcsHttpResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: b"fetched".to_vec(),
            url: read.url,
            elapsed: Duration::ZERO,
        })
    }
}

#[tokio::test]
async fn buffered_read_uses_the_deployment_and_returns_binary_content() {
    let base = initialize(Arc::new(BTreeMap::new()), None, Bucket, Bucket).unwrap();
    let request = FileContentRequest {
        file_id: "gs://docs/litellm-vertex-files/f".to_owned(),
        extra_headers: IndexMap::new(),
        extra_body: IndexMap::new(),
        timeout: None,
    };
    let mut storage = Storage::default();
    storage.buckets.deployment = Some("docs".to_owned());
    storage.account = Some(SecretString::from("chosen.json"));
    let mut conversion = ConversionContext {
        now: 100,
        ids: Box::new(Uuid::nil),
    };
    let reply = buffered(&base, &request, &storage, false, &mut conversion)
        .await
        .unwrap();
    let ContentReply::Buffered(content) = reply else {
        panic!("expected a buffered file");
    };
    assert_eq!(content.status, 200);
    assert_eq!(content.body, b"fetched");
    assert_eq!(content.headers["content-length"], "7");
}
