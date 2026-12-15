use std::sync::Arc;

use futures_util::future::BoxFuture;

use super::super::callback::LiveCallback;
use super::super::error::DispatchError;
use super::Slot;

pub(in crate::guardrail_dispatch) enum Pending<'ports> {
    Ready {
        callback: Arc<LiveCallback>,
        prior: Option<Slot>,
        name: String,
    },
    New {
        slot: Slot,
        prior: Option<Slot>,
        build: BoxFuture<'ports, Result<Arc<LiveCallback>, DispatchError>>,
        name: String,
    },
}

pub(in crate::guardrail_dispatch) struct Resolution {
    pub(super) id: String,
    pub(super) callback: Option<Arc<LiveCallback>>,
    pub(super) previous: Option<Arc<LiveCallback>>,
    pub(super) failed: bool,
}

pub(in crate::guardrail_dispatch) async fn resolve(pending: Pending<'_>, id: String) -> Resolution {
    match pending {
        Pending::Ready {
            callback,
            prior,
            name,
        } => Resolution {
            id,
            callback: Some(callback),
            previous: previous_callback(prior.as_ref(), &name),
            failed: false,
        },
        Pending::New {
            slot,
            prior,
            build,
            name,
        } => {
            let attempted = slot.get_or_try_init(|| build).await;
            let previous = previous_callback(prior.as_ref(), &name);
            match attempted {
                Ok(callback) => Resolution {
                    id,
                    callback: Some(Arc::clone(callback)),
                    previous,
                    failed: false,
                },
                Err(error) => {
                    tracing::error!(guardrail=%name,%error,"guardrail initialization failed");
                    Resolution {
                        id,
                        callback: None,
                        previous,
                        failed: true,
                    }
                }
            }
        }
    }
}

fn previous_callback(prior: Option<&Slot>, name: &str) -> Option<Arc<LiveCallback>> {
    prior.and_then(|old| {
        old.get()
            .filter(|callback| callback.base.settings.guardrail_name.as_deref() == Some(name))
            .cloned()
    })
}
