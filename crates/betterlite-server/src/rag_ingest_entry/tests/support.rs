use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_config::credentials::CredentialValues;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::types::ProxyTrust;
use betterlite_core::rag::gemini_ingestion::port::{
    GeminiReply, GeminiTransport, TransportError, TransportRequest,
};
use betterlite_core::rag::ingestion::credentials::{CredentialLookup, CredentialLookupError};
use betterlite_core::rag::ingestion::ocr::{OcrError, OcrOperation, OcrRequest, OcrResponse};
use betterlite_core::rag::ingestion::upload::{FetchedResponse, UrlFetch, UrlFetchError};
use betterlite_core::rag::openai_ingestion::{
    AttachFile, CreateStore, FileUploadPort, PortError as IngestionPortError, UploadFile,
    VectorFilePort, VectorStorePort,
};
use betterlite_core::rag::vertex_ingestion::ports::{
    GetRequest, HttpReply, JsonRequest, MultipartRequest, PortError as VertexPortError,
    VertexRagHttp, VertexTokenPort,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_rag::bedrock_ingestion::client::clock::Clock;
use betterlite_rag::bedrock_ingestion::client::credentials::RagCredentialResolver;
use betterlite_rag::bedrock_provisioning::transport::HttpRagTransport;
use betterlite_rag::s3_vectors_workflow::dimension::{EmbedError, RagEmbedder};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use secrecy::SecretString;

use crate::rag_ingest_entry::registry::deps::{IdSource, RagIngestDeps};

pub(crate) fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

pub(crate) fn environment() -> BTreeMap<String, String> {
    BTreeMap::from([("AWS_REGION".to_owned(), "us-east-1".to_owned())])
}

pub(crate) struct FixedIds;

impl IdSource for FixedIds {
    fn hex8(&self) -> String {
        "deadbeef".to_owned()
    }
}

pub(crate) struct SystemTimeClock;

impl Clock for SystemTimeClock {
    fn now(&self) -> SystemTime {
        // a time Default::default cannot produce, so a step that forwards the clock is told apart
        SystemTime::UNIX_EPOCH
            .checked_add(Duration::from_secs(42))
            .expect("a representable time")
    }
}

pub(crate) struct NoOcr;

#[async_trait]
impl OcrOperation for NoOcr {
    async fn aocr(&self, _request: OcrRequest) -> Result<OcrResponse, OcrError> {
        Ok(OcrResponse::default())
    }
}

pub(crate) struct PageOcr;

#[async_trait]
impl OcrOperation for PageOcr {
    async fn aocr(&self, _request: OcrRequest) -> Result<OcrResponse, OcrError> {
        Ok(OcrResponse::from_pages(vec!["page text".to_owned()]))
    }
}

pub(crate) struct BodyFetch;

#[async_trait]
impl UrlFetch for BodyFetch {
    async fn fetch(&self, _url: &str) -> Result<FetchedResponse, UrlFetchError> {
        Ok(FetchedResponse {
            status: 200,
            headers: http::HeaderMap::new(),
            body: b"hello".to_vec(),
        })
    }
}

pub(crate) struct NoCredentials;

impl CredentialLookup for NoCredentials {
    fn credential_values(
        &self,
        credential_name: &str,
    ) -> Result<CredentialValues, CredentialLookupError> {
        Err(CredentialLookupError::NotFound {
            credential_name: credential_name.to_owned(),
        })
    }
}

pub(crate) struct OneEmbedding;

#[async_trait]
impl RagEmbedder for OneEmbedding {
    async fn embed(&self, _model: &str, input: Vec<String>) -> Result<Vec<Vec<f64>>, EmbedError> {
        Ok(input.iter().map(|_| vec![0.5_f64]).collect())
    }
}

pub(crate) struct NoStores;

#[async_trait]
impl VectorStorePort for NoStores {
    async fn create_store(
        &self,
        _request: CreateStore<'_>,
    ) -> Result<Option<String>, IngestionPortError> {
        Ok(Some("vs-1".to_owned()))
    }
}

pub(crate) struct NoAttach;

#[async_trait]
impl VectorFilePort for NoAttach {
    async fn attach(&self, _request: AttachFile<'_>) -> Result<(), IngestionPortError> {
        Ok(())
    }
}

pub(crate) struct NoUpload;

#[async_trait]
impl FileUploadPort for NoUpload {
    async fn upload(&self, _request: UploadFile<'_>) -> Result<String, IngestionPortError> {
        Ok("file-1".to_owned())
    }
}

pub(crate) struct NoGemini;

#[async_trait]
impl GeminiTransport for NoGemini {
    async fn send(&self, _request: TransportRequest) -> Result<GeminiReply, TransportError> {
        Ok(GeminiReply {
            status: 200,
            headers: http::HeaderMap::new(),
            body: b"{}".to_vec(),
        })
    }
}

pub(crate) struct NoToken;

#[async_trait]
impl VertexTokenPort for NoToken {
    async fn access_token(
        &self,
        _credentials: Option<&ConfiguredCredentials>,
        _project: Option<&str>,
    ) -> Result<(SecretString, String), VertexPortError> {
        Ok((SecretString::from("token".to_owned()), "project".to_owned()))
    }
}

pub(crate) struct NoVertexHttp;

#[async_trait]
impl VertexRagHttp for NoVertexHttp {
    async fn post_json(&self, _request: JsonRequest<'_>) -> Result<HttpReply, VertexPortError> {
        Ok(HttpReply {
            status: 200,
            body: b"{}".to_vec(),
        })
    }

    async fn get(&self, _request: GetRequest<'_>) -> Result<HttpReply, VertexPortError> {
        Ok(HttpReply {
            status: 200,
            body: b"{}".to_vec(),
        })
    }

    async fn post_multipart(
        &self,
        _request: MultipartRequest<'_>,
    ) -> Result<HttpReply, VertexPortError> {
        Ok(HttpReply {
            status: 200,
            body: b"{}".to_vec(),
        })
    }
}

pub(crate) struct NoAws;

#[async_trait]
impl RagCredentialResolver for NoAws {
    async fn credentials(
        &self,
        _settings: &AwsSettings,
        _region: &str,
    ) -> Result<Credentials, CredentialError> {
        Ok(Credentials {
            access_key_id: SecretString::from("key".to_owned()),
            secret_access_key: SecretString::from("secret".to_owned()),
            session_token: None,
        })
    }
}

pub(crate) fn deps() -> RagIngestDeps {
    RagIngestDeps {
        ocr: Arc::new(NoOcr),
        uploader: Arc::new(BodyFetch),
        credentials: Arc::new(NoCredentials),
        embedder: Arc::new(OneEmbedding),
        openai_store: Arc::new(NoStores),
        openai_vector_file: Arc::new(NoAttach),
        openai_file_upload: Arc::new(NoUpload),
        gemini: Arc::new(NoGemini),
        vertex_token: Arc::new(NoToken),
        vertex_http: Arc::new(NoVertexHttp),
        transport: HttpRagTransport {
            client: Arc::new(client()),
        },
        aws_credentials: Arc::new(NoAws),
        clock: Arc::new(SystemTimeClock),
        ids: Arc::new(FixedIds),
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
        environment: environment(),
        vertex_settings: VertexSettings::default(),
    }
}

pub(crate) fn redactor() -> Redactor {
    Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()
}
