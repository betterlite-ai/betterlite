use crate::bedrock_interactive_dispatch::responses::Operation;
use betterlite_bedrock::responses::{images::collect_remote_image_urls, request::FetchMode};
use betterlite_prompts::{media::inline::RemoteMediaFetcher, media_fetch::error::ImageFetchError};
use std::collections::BTreeMap;
use tokio::sync::OnceCell;

// B681 requests one URL at a time. Defer the batch until B657 has validated its URL limit.
pub(super) struct Media<Fetcher> {
    fetcher: Fetcher,
    batch: Option<Vec<String>>,
    data: OnceCell<BTreeMap<String, String>>,
}

impl<Fetcher: RemoteMediaFetcher + Sync> RemoteMediaFetcher for Media<Fetcher> {
    async fn convert_url(&self, url: &str) -> Result<String, ImageFetchError> {
        let Some(urls) = &self.batch else {
            return self.fetcher.convert_url(url).await;
        };
        let values = self
            .data
            .get_or_try_init(|| async {
                let encoded = self.convert_urls(urls).await?;
                Ok::<_, ImageFetchError>(urls.iter().cloned().zip(encoded).collect())
            })
            .await?;
        values
            .get(url)
            .cloned()
            .ok_or_else(|| ImageFetchError::Rejected {
                url: url.to_owned(),
            })
    }
    async fn convert_urls(&self, urls: &[String]) -> Result<Vec<String>, ImageFetchError> {
        self.fetcher.convert_urls(urls).await
    }
}

pub(super) fn bind<Fetcher, Capabilities>(
    call: Operation<'_, (), Capabilities>,
    mode: FetchMode,
    fetcher: Fetcher,
) -> Operation<'_, Media<Fetcher>, Capabilities> {
    let batch = match mode {
        FetchMode::Each => None,
        FetchMode::Batch => Some(collect_remote_image_urls(call.body.input)),
    };
    Operation {
        aws: call.aws,
        body: call.body,
        model: call.model,
        model_cost: call.model_cost,
        fetcher: Media {
            fetcher,
            batch,
            data: OnceCell::new(),
        },
        capabilities: call.capabilities,
        drop_params: call.drop_params,
        bundled: call.bundled,
        deadline: call.deadline,
    }
}
