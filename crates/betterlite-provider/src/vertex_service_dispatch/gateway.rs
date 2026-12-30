use super::{
    BatchOperation as Job, Services, VertexServicePrepared as Deployment,
    VertexServiceResult as Reply, batches::run_batch, native::NativeError,
};
use betterlite_core::api::batch_list_route::page::BatchListRouteResult as Page;
use betterlite_core::api::batch_provider_cancel::{
    BatchCancelDispatch, CancelTarget,
    http::{DispatchFailure as CancelFailure, sdk_timeout},
};
use betterlite_core::api::batch_provider_create::{
    BatchProviderCreateCall as Create, ProviderBatchCall, VertexCredentials,
    error::BatchProviderCreateError as CreateFailure, http::BatchTransport,
    transports::BatchCreateTransport,
};
use betterlite_core::api::batch_provider_list::call::{
    BatchListWindow as Window, VertexBatchListCall as List,
};
use betterlite_core::api::batch_provider_read::{
    BatchReadDispatch,
    call::{BatchProviderReadCall as Read, VertexReadCredentials},
    http::DispatchFailure as ReadFailure,
};
use betterlite_core::genai_setup::params::VertexCredentials as ListCredentials;
use betterlite_http::user_url::{fetch::UserUrlFetcher, validate::SystemResolver};
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::xai_batches::transformation::BatchListObject;
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::vertex_batch_create::fetch::SafeGet;
use jiff::tz::TimeZone;
use secrecy::ExposeSecret as _;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use uuid::Uuid;

#[derive(Clone)]
pub struct Gateway {
    pub fallback: BatchTransport,
    pub urls: UserUrlFetcher<SystemResolver>,
    pub credentials: Arc<CredentialCache>,
}

// The zone batch timestamps convert in and the display ID each create draws, kept apart from deployment selection.
pub struct LocalGateway<'gateway, Ids> {
    pub gateway: &'gateway Gateway,
    pub local: LocalTimeContext,
    pub display_ids: Ids,
}

// Production batch calls run in the system zone and name each create with a fresh UUID v4.
impl<'gateway> From<&'gateway Gateway> for LocalGateway<'gateway, fn() -> Uuid> {
    fn from(gateway: &'gateway Gateway) -> Self {
        Self {
            gateway,
            local: LocalTimeContext {
                zone: TimeZone::system(),
            },
            display_ids: Uuid::new_v4,
        }
    }
}

fn single(reply: Reply) -> Result<BatchObject, NativeError> {
    let Reply::Batch(batch) = reply else {
        return Err(NativeError::Unsupported);
    };
    Ok(*batch)
}

impl<Ids: Fn() -> Uuid + Send + Sync> LocalGateway<'_, Ids> {
    async fn job(
        &self,
        entry: Deployment,
        job: Job<'_>,
        timeout: Option<Duration>,
    ) -> Result<Reply, NativeError> {
        let (client, urls) = (&self.gateway.fallback.client, &self.gateway.urls);
        let fetcher = SafeGet { urls, client };
        let services = Services {
            transport: client,
            fetcher: &fetcher,
            credentials: &self.gateway.credentials,
            local: &self.local,
        };
        Ok(run_batch(&entry, job, timeout, &services).await?)
    }

    pub async fn page(&self, entry: Deployment, window: &Window) -> Result<Page, NativeError> {
        let (after, limit) = (window.after.as_deref(), window.limit);
        let job = Job::List { after, limit };
        let Reply::Batches(page) = self.job(entry, job, None).await? else {
            return Err(NativeError::Unsupported);
        };
        Ok(Page {
            data: page.data,
            object: Some(BatchListObject::List),
            first_id: Some(page.first_id),
            last_id: Some(page.last_id),
            has_more: Some(page.has_more),
            next_page_token: Some(page.next_page_token),
            extra: BTreeMap::new(),
        })
    }
}

impl Gateway {
    pub async fn list(&self, window: Window, call: List) -> Result<Page, NativeError> {
        let account = match call.vertex_credentials {
            Some(ListCredentials::Path(path)) => Some(path),
            Some(ListCredentials::ServiceAccount(fields)) => Some(serde_json::to_string(&fields)?),
            None => None,
        };
        let base = Some(call.api_base);
        let entry = Deployment::resolved(base, call.vertex_project, call.vertex_location, account)?;
        LocalGateway::<fn() -> Uuid>::from(self)
            .page(entry, &window)
            .await
    }
}

fn create_deployment(input: &ProviderBatchCall) -> Result<Deployment, NativeError> {
    let account = match &input.vertex_credentials {
        Some(VertexCredentials::Text(text)) => Some(text.expose_secret().to_owned()),
        Some(VertexCredentials::Fields(fields)) => {
            let document: BTreeMap<_, _> = fields
                .iter()
                .map(|(key, value)| (key, value.expose_secret()))
                .collect();
            Some(serde_json::to_string(&document)?)
        }
        None => None,
    };
    let mut entry = Deployment::resolved(
        input.api_base.clone(),
        input.vertex_project.clone(),
        input.vertex_location.clone(),
        account,
    )?;
    entry.custom_endpoint = input.custom_endpoint.unwrap_or_default();
    Ok(entry)
}

impl<Ids: Fn() -> Uuid + Send + Sync> BatchCreateTransport for LocalGateway<'_, Ids> {
    async fn create(&self, call: &Create) -> Result<BatchObject, CreateFailure> {
        let Create::VertexAi(input) = call else {
            return self.gateway.fallback.create(call).await;
        };
        let failure = |error: NativeError| CreateFailure::Provider {
            status: error.status(),
        };
        let entry = create_deployment(input).map_err(failure)?;
        let job = Job::Create {
            request: &input.body,
            display_id: (self.display_ids)(),
        };
        let reply = self.job(entry, job, None).await;
        reply.and_then(single).map_err(failure)
    }
}
impl<Ids: Fn() -> Uuid + Send + Sync> BatchReadDispatch for LocalGateway<'_, Ids> {
    type Error = ReadFailure;
    async fn retrieve(&self, call: &Read) -> Result<BatchObject, ReadFailure> {
        use VertexReadCredentials::{Path, ServiceAccount};
        let Read::VertexAi(input) = call else {
            return self.gateway.fallback.retrieve(call).await;
        };
        let failure = |error: NativeError| ReadFailure::Status {
            status: error.status(),
            message: error.to_string(),
        };
        let account = match &input.vertex_credentials {
            Some(Path(path)) => Some(path.expose_secret().to_owned()),
            Some(ServiceAccount(fields)) => {
                let text = serde_json::to_string(fields).map_err(NativeError::Encode);
                Some(text.map_err(failure)?)
            }
            None => None,
        };
        let (base, batch_id) = (Some(input.api_base.clone()), &input.batch_id);
        let (project, location) = (input.vertex_project.clone(), input.vertex_location.clone());
        let entry = Deployment::resolved(base, project, location, account).map_err(failure)?;
        let job = Job::Retrieve { batch_id };
        let reply = self.job(entry, job, None).await;
        reply.and_then(single).map_err(failure)
    }
}
impl<Ids: Fn() -> Uuid + Send + Sync> BatchCancelDispatch for LocalGateway<'_, Ids> {
    type Error = CancelFailure;
    async fn cancel(&self, target: CancelTarget<'_>) -> Result<BatchObject, CancelFailure> {
        let CancelTarget::Vertex(input) = target else {
            return self.gateway.fallback.cancel(target).await;
        };
        let failure = |error: NativeError| CancelFailure::Status {
            status: error.status(),
            message: error.to_string(),
            body: None,
        };
        let base = input.api_base.map(str::to_owned);
        let project = input.vertex_project.map(str::to_owned);
        let location = input.vertex_location.map(str::to_owned);
        let (credentials, batch_id) = (input.vertex_credentials, input.values.batch_id);
        let account = credentials.map(|key| key.expose_secret().to_owned());
        let entry = Deployment::resolved(base, project, location, account).map_err(failure)?;
        let job = Job::Cancel { batch_id };
        let timeout = sdk_timeout(input.values.timeout).duration()?;
        let reply = self.job(entry, job, Some(timeout)).await;
        reply.and_then(single).map_err(failure)
    }
}

impl BatchCreateTransport for Gateway {
    async fn create(&self, call: &Create) -> Result<BatchObject, CreateFailure> {
        LocalGateway::<fn() -> Uuid>::from(self).create(call).await
    }
}
impl BatchReadDispatch for Gateway {
    type Error = ReadFailure;
    async fn retrieve(&self, call: &Read) -> Result<BatchObject, ReadFailure> {
        LocalGateway::<fn() -> Uuid>::from(self)
            .retrieve(call)
            .await
    }
}
impl BatchCancelDispatch for Gateway {
    type Error = CancelFailure;
    async fn cancel(&self, target: CancelTarget<'_>) -> Result<BatchObject, CancelFailure> {
        LocalGateway::<fn() -> Uuid>::from(self)
            .cancel(target)
            .await
    }
}
