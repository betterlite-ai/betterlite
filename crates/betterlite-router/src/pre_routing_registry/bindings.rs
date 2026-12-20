use super::attempt::{bucket, stamp};
use super::{LookupError, Request, RouteEmbedder, Snapshot};
use crate::router_predicates::JsonMap;
use crate::routing_state_store::{RoutingStateStore, StoreResult};
use crate::routing_value_store::{PinValue, RouteKey, RouteValue, RoutingValueStore, StoreRead};
use betterlite_logging::datadog_llm_obs::values::{as_text, mapping_field};
use betterlite_models::decisions::Json;
use std::slice::from_ref;
const TTL: Option<f64> = Some(3600.0);
pub enum Bindings<'store> {
    Local(&'store RoutingValueStore),
    Redis(&'store RoutingStateStore),
}
fn observe<T>(result: StoreResult<T>) -> Option<T> {
    let read = result.inspect_err(|_| tracing::warn!("session store unavailable"));
    let observed = read.ok()?;
    if let Some(warning) = observed.warning {
        tracing::warn!(?warning, "session router store");
    }
    Some(observed.value)
}
impl Bindings<'_> {
    async fn read(&self, key: &RouteKey) -> Option<String> {
        match self {
            Self::Redis(redis) => observe(redis.batch_get_json(from_ref(key)).await)?.pop()?,
            Self::Local(local) => match local.get(key) {
                Ok(StoreRead::Value(RouteValue::Pin(pin))) => Some(pin.model_id),
                Ok(StoreRead::Missing | StoreRead::Value(_)) => None,
                Err(_) => {
                    tracing::warn!("session router read failed");
                    None
                }
            },
        }
    }
    async fn save(&self, key: &RouteKey, name: Option<&str>) {
        match (self, name) {
            (Self::Redis(redis), Some(model)) => {
                let _written = observe(redis.set_json(key, &model, TTL).await);
            }
            (Self::Redis(redis), None) => {
                let _deleted = observe(redis.refresh_ttl(key, Some(0.0)).await);
            }
            (Self::Local(local), None) => local.delete(key),
            (Self::Local(local), Some(model)) => {
                let model_id = model.to_owned();
                let pin = RouteValue::Pin(PinValue { model_id });
                if local.set(key, &pin, TTL).is_err() {
                    tracing::warn!("cannot bind session router");
                }
            }
        }
    }
}
pub(super) fn session(kwargs: &JsonMap) -> Option<(RouteKey, bool)> {
    if matches!(kwargs.get("fallback_depth"), Some(Json::Number(num)) if num.as_u64() != Some(0)) {
        return None;
    }
    let proxy = mapping_field(kwargs, "proxy_server_request")?;
    let fields = mapping_field(proxy, "headers")?;
    let header = |name: &str| {
        fields
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .find_map(|(_, value)| as_text(value))
    };
    let id = header("x-claude-code-session-id")?;
    let valid = id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
    if id.len() < 8 || !valid {
        return None;
    }
    let meta = mapping_field(kwargs, bucket(kwargs))?;
    let hash = as_text(meta.get("user_api_key_hash")?).filter(|text| !text.is_empty())?;
    let key = RouteKey::parse(&format!("claude_code_session_router:v1:{hash}:{id}")).ok()?;
    Some((key, header("x-claude-code-agent-id").is_some()))
}
impl<E: RouteEmbedder + 'static> Snapshot<E> {
    pub async fn resolve(
        &self,
        model: &str,
        kwargs: &mut JsonMap,
        store: &Bindings<'_>,
        request: &Request<'_>,
    ) -> Result<String, LookupError> {
        let requested = self.registered(model).to_owned();
        if request.compaction || self.empty() {
            return Ok(requested);
        }
        let Some((key, agent)) = session(kwargs) else {
            return Ok(requested);
        };
        if agent {
            let Some(alias) = store.read(&key).await else {
                return Ok(requested);
            };
            let name = self.registered(&alias).to_owned();
            if self.select(&name, request)?.is_none() {
                store.save(&key, None).await;
                return Ok(requested);
            }
            store.save(&key, Some(&alias)).await;
            stamp(kwargs, "model_group", Some(Json::Text(alias)));
            return Ok(name);
        }
        if self.select(&requested, request)?.is_some() {
            store.save(&key, Some(model)).await;
        }
        Ok(requested)
    }
}
