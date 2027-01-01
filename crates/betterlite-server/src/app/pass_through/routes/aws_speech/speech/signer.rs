use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::embedding_call::Clock;
use betterlite_bedrock::signing::error::SigningError;
use betterlite_bedrock::signing::executor::AwsSigningExecutor;
use betterlite_bedrock::signing::headers::replace;
use betterlite_bedrock::signing::json_post::{JsonPost, sign_aws_json_post};
use betterlite_bedrock::signing::request::AwsSignedRequest;
use betterlite_sigv4::sign::{Signable, SigningMode, sign_request};
use betterlite_transcribe::live::ProbeError;
use betterlite_transcribe::live::signing::AwsSigner;

use crate::bedrock_comprehend_routes::ports::AwsCredentials;

const TRANSCRIBE_SERVICE: &str = "transcribe";
const S3_SERVICE: &str = "s3";
const CONTENT_LENGTH: &str = "Content-Length";

// run_aws_signing: get_credentials for the region on the request task, the signature on the bounded signing pool
#[derive(Clone)]
pub struct SpeechSigner {
    pub credentials: Arc<dyn AwsCredentials>,
    pub signing: Arc<AwsSigningExecutor>,
    pub clock: Arc<dyn Clock>,
}

// the two Transcribe signatures, owned so they move onto the signing pool
enum SpeechCall {
    JsonPost {
        body: String,
        headers: Vec<(String, String)>,
    },
    S3Get,
}

impl SpeechCall {
    fn sign(
        self,
        url: String,
        region: &str,
        credentials: &Credentials,
        now: SystemTime,
    ) -> Result<AwsSignedRequest, SigningError> {
        match self {
            Self::JsonPost { body, headers } => {
                let mut signed = sign_aws_json_post(JsonPost {
                    service_name: TRANSCRIBE_SERVICE,
                    region: Some(region),
                    url: &url,
                    body: &body,
                    headers: &headers,
                    credentials,
                    now,
                })?;
                // the signer counts characters, which equals the bytes only for json.dumps' ASCII text; this body is UTF-8
                replace(
                    &mut signed.headers,
                    CONTENT_LENGTH.to_owned(),
                    body.len().to_string(),
                );
                Ok(signed)
            }
            Self::S3Get => {
                let headers = sign_request(&Signable {
                    method: "GET",
                    url: &url,
                    headers: &[],
                    body: &[],
                    service: S3_SERVICE,
                    region,
                    credentials,
                    mode: SigningMode::SigV4Auth,
                    now,
                })?;
                Ok(AwsSignedRequest {
                    method: "GET".to_owned(),
                    url,
                    headers,
                    body: Vec::new(),
                })
            }
        }
    }
}

impl SpeechSigner {
    async fn signed(
        &self,
        region: &str,
        url: &str,
        call: SpeechCall,
    ) -> Result<AwsSignedRequest, ProbeError> {
        let credentials = self
            .credentials
            .credentials(Some(region))
            .await
            .map_err(|source| ProbeError::Credentials(Box::new(source)))?;
        let now = self.clock.now();
        let region_name = region.to_owned();
        let target = url.to_owned();
        let signed = self
            .signing
            .run(move || call.sign(target, &region_name, &credentials, now))
            .await
            .map_err(ProbeError::Signing)?;
        signed.map_err(ProbeError::Signing)
    }
}

#[async_trait]
impl AwsSigner for SpeechSigner {
    async fn sign_json_post(
        &self,
        region: &str,
        url: &str,
        body: &str,
        headers: &[(String, String)],
    ) -> Result<AwsSignedRequest, ProbeError> {
        let call = SpeechCall::JsonPost {
            body: body.to_owned(),
            headers: headers.to_vec(),
        };
        self.signed(region, url, call).await
    }

    async fn sign_s3_get(&self, region: &str, url: &str) -> Result<AwsSignedRequest, ProbeError> {
        self.signed(region, url, SpeechCall::S3Get).await
    }
}
