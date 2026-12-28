use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::Verification;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{Resolve, UrlValidator};
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_prompts::anthropic_results::tool_result::FileBlocks;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::bedrock_images::remote::{RemoteImage, TRANSPORT_LIMITS};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_prompts::media_fetch::error::ImageFetchError;

const MAX_DOWNLOAD_SIZE_MB: f64 = 50.0;

use super::failure;

pub(super) fn remote() -> Result<RemoteImage<Refusing>, Box<HelperError>> {
    let policy =
        Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).map_err(failure)?);
    let client =
        ProxiedClient::build(base_builder(), &policy, TRANSPORT_LIMITS).map_err(failure)?;
    let hosts: Vec<String> = Vec::new();
    let validator = UrlValidator::new(Refusing, &hosts, &Verification::Enabled);
    Ok(RemoteImage {
        client,
        urls: UserUrlFetcher {
            validator,
            validation: true,
        },
        deadline: TRANSPORT_LIMITS.read_timeout,
        max_download_size_mb: MAX_DOWNLOAD_SIZE_MB,
    })
}

// Oracle cases carry supplied bytes only, so the seam never resolves a host.
#[derive(Debug, Clone, Copy)]
pub(super) struct Refusing;

#[async_trait::async_trait]
impl Resolve for Refusing {
    async fn resolve(&self, _host: &str, _port: u16) -> io::Result<Vec<SocketAddr>> {
        Err(io::Error::other("the oracle helper resolves no host"))
    }
}

pub(super) struct NoFileBlocks;

impl FileBlocks for NoFileBlocks {
    type Failure = Infallible;

    fn file_block(&self, element: &Object) -> Result<Object, Infallible> {
        Ok(element.clone())
    }
}

pub(super) struct RefusingFetcher;

impl RemoteMediaFetcher for RefusingFetcher {
    fn convert_url(&self, url: &str) -> impl Future<Output = Result<String, ImageFetchError>> {
        ready(Err(ImageFetchError::Rejected {
            url: url.to_owned(),
        }))
    }

    async fn convert_urls(&self, urls: &[String]) -> Result<Vec<String>, ImageFetchError> {
        for url in urls {
            self.convert_url(url).await?;
        }
        Ok(Vec::new())
    }
}
