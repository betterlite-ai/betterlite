use std::mem;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, OriginalUri, Request};
use axum::http::{Extensions, Method, Uri};
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::api::file_azure_storage::Settings as AzureSettings;
use betterlite_core::api::request_body::RequestBodyInput;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use tokio_util::task::TaskTracker;

use super::PREFIXES;
use crate::api::request_intake::IntakeServiceEventRecorder;
use crate::auth::auth_identity::AuthContext;
use crate::proxy_logging::ports::batch::GuardrailsOnlyPreCallPort;
use crate::state::ServerState;

pub(super) struct Native<'path> {
    pub(super) prefix: &'path str,
    pub(super) methods: &'static [&'static str],
}

// Starlette uses the first partial match for Allow, then continues looking for a full match.
pub(super) fn resolve(path: &str) -> Option<Native<'_>> {
    let (provider, resource) = path.split_once("/v1/")?;
    if !PREFIXES.contains(&provider) {
        return None;
    }
    let (name, item) = resource
        .split_once('/')
        .map_or((resource, None), |(name, id)| (name, Some(id)));
    let methods: &[&str] = match (name, item) {
        ("batches" | "files", None) => &["POST", "GET"],
        ("files", Some(_)) => &["GET", "DELETE"],
        ("batches", Some(id)) if id.ends_with("/cancel") => &["GET", "POST"],
        ("batches", Some(_)) => &["GET"],
        _ => return None,
    };
    Some(Native {
        prefix: path.strip_suffix(item.unwrap_or_default())?,
        methods,
    })
}

impl Native<'_> {
    // Only the ASCII route prefix needs decoding. Keep the original escaped ID and query together.
    pub(super) fn prepare(&self, request: &mut Request) -> Option<()> {
        let uri = request.uri();
        if uri.path().starts_with(self.prefix) {
            return Some(());
        }
        let target = uri.path_and_query()?.as_str();
        let tail = self.prefix.bytes().try_fold(target, |rest, _byte| {
            let width = if rest.starts_with('%') { 3 } else { 1 };
            rest.get(width..)
        })?;
        let mut parts = uri.clone().into_parts();
        parts.path_and_query = Some(format!("{}{tail}", self.prefix).parse().ok()?);
        *request.uri_mut() = Uri::from_parts(parts).ok()?;
        if *request.method() == Method::POST && !self.prefix.ends_with('/') {
            prepare_create(request.extensions_mut());
        }
        Some(())
    }
}

// Axum appends private wildcard captures on rematch, so an escaped collection POST needs a fresh map for Path<String>.
fn prepare_create(extensions: &mut Extensions) {
    let mut previous = mem::take(extensions);
    carry::<AuthContext>(&mut previous, extensions);
    carry::<UserAPIKeyAuth>(&mut previous, extensions);
    carry::<Arc<ServerState>>(&mut previous, extensions);
    carry::<RequestBodyInput>(&mut previous, extensions);
    carry::<ReservationSlot<ReservationHandle>>(&mut previous, extensions);
    carry::<Arc<dyn GuardrailsOnlyPreCallPort>>(&mut previous, extensions);
    carry::<AzureSettings>(&mut previous, extensions);
    carry::<OriginalUri>(&mut previous, extensions);
    carry::<ConnectInfo<SocketAddr>>(&mut previous, extensions);
    carry::<TaskTracker>(&mut previous, extensions);
    carry::<Arc<IntakeServiceEventRecorder>>(&mut previous, extensions);
}

fn carry<T>(previous: &mut Extensions, target: &mut Extensions)
where
    T: Clone + Send + Sync + 'static,
{
    if let Some(value) = previous.remove::<T>() {
        target.insert(value);
    }
}
