use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::rag::gemini_ingestion::port::{
    GeminiReply, GeminiTransport, TransportError, TransportRequest,
};
use betterlite_core::rag::ingestion::IngestionPorts;
use betterlite_core::rag::ingestion::credentials::CredentialLookup;
use betterlite_core::rag::ingestion::ocr::OcrOperation;
use betterlite_core::rag::ingestion::upload::UrlFetch;
use betterlite_core::rag::openai_ingestion::{FileUploadPort, VectorFilePort, VectorStorePort};
use betterlite_core::rag::vertex_ingestion::ports::{VertexRagHttp, VertexTokenPort};
use betterlite_rag::bedrock_ingestion::client::clock::Clock;
use betterlite_rag::bedrock_ingestion::client::credentials::RagCredentialResolver;
use betterlite_rag::bedrock_provisioning::transport::HttpRagTransport;
use betterlite_rag::s3_vectors_workflow::dimension::{EmbedError, RagEmbedder};
use betterlite_redact::secret::Redactor;
use uuid::Uuid;

// Every port the five providers need, built once at startup and borrowed for one ingest call
pub struct RagIngestDeps {
    pub ocr: Arc<dyn OcrOperation>,
    pub uploader: Arc<dyn UrlFetch>,
    pub credentials: Arc<dyn CredentialLookup>,
    pub embedder: Arc<dyn RagEmbedder>,
    pub openai_store: Arc<dyn VectorStorePort>,
    pub openai_vector_file: Arc<dyn VectorFilePort>,
    pub openai_file_upload: Arc<dyn FileUploadPort>,
    pub gemini: Arc<dyn GeminiTransport>,
    pub vertex_token: Arc<dyn VertexTokenPort>,
    pub vertex_http: Arc<dyn VertexRagHttp>,
    pub transport: HttpRagTransport,
    pub aws_credentials: Arc<dyn RagCredentialResolver>,
    pub clock: Arc<dyn Clock>,
    pub ids: Arc<dyn IdSource>,
    pub redactor: Arc<Redactor>,
    pub environment: BTreeMap<String, String>,
    pub vertex_settings: VertexSettings,
}

// the signed-AWS ports Bedrock and S3 Vectors share, built from the one resolver, clock and transport
pub struct SharedAwsPorts<'deps> {
    pub resolver: Box<dyn RagCredentialResolver + 'deps>,
    pub clock: Box<dyn Clock + 'deps>,
    pub transport: HttpRagTransport,
}

// Python's uuid4().hex[:8], which names the Bedrock and S3 Vectors resources of one ingest call
pub trait IdSource: Send + Sync {
    fn hex8(&self) -> String;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct UuidIds;

impl IdSource for UuidIds {
    fn hex8(&self) -> String {
        Uuid::new_v4()
            .simple()
            .to_string()
            .chars()
            .take(8)
            .collect()
    }
}

impl RagIngestDeps {
    #[must_use]
    pub fn ingestion_ports(&self) -> IngestionPorts {
        IngestionPorts {
            ocr: Arc::clone(&self.ocr),
            uploader: Arc::clone(&self.uploader),
            credentials: Arc::clone(&self.credentials),
        }
    }

    #[must_use]
    pub fn shared_aws_ports(&self) -> SharedAwsPorts<'_> {
        SharedAwsPorts {
            resolver: Box::new(SharedResolver(Arc::clone(&self.aws_credentials))),
            clock: Box::new(SharedClock(Arc::clone(&self.clock))),
            transport: HttpRagTransport {
                client: Arc::clone(&self.transport.client),
            },
        }
    }
}

pub struct SharedEmbedder(pub Arc<dyn RagEmbedder>);

#[async_trait]
impl RagEmbedder for SharedEmbedder {
    async fn embed(&self, model: &str, input: Vec<String>) -> Result<Vec<Vec<f64>>, EmbedError> {
        self.0.embed(model, input).await
    }
}

pub struct SharedResolver<'deps>(pub Arc<dyn RagCredentialResolver + 'deps>);

#[async_trait]
impl RagCredentialResolver for SharedResolver<'_> {
    async fn credentials(
        &self,
        settings: &AwsSettings,
        region: &str,
    ) -> Result<Credentials, CredentialError> {
        self.0.credentials(settings, region).await
    }
}

pub struct SharedClock<'deps>(pub Arc<dyn Clock + 'deps>);

impl Clock for SharedClock<'_> {
    fn now(&self) -> SystemTime {
        self.0.now()
    }
}
