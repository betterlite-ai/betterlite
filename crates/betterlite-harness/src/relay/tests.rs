#![cfg(test)]

use std::sync::{Arc, Mutex};

use http::HeaderMap;
use http::header::HeaderValue;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};

use crate::context::GatewayTarget;
use crate::endpoint::cost::{CostError, CostPerToken};
use crate::endpoint::random::RandomBytes;
use crate::endpoint::{EndpointSetup, ModelEndpoint};
use crate::types::{Harness, JsonObject};

pub(crate) const GATEWAY_KEY: &str = "sk-gateway-key";
pub(crate) const SDK_KEY: &str = "sk-sdk-key";
pub(crate) const ENDPOINT_MODEL: &str = "gpt-4o";

pub(crate) fn dec(text: &str) -> Decimal {
    Decimal::from_str_exact(text).unwrap()
}

pub(crate) fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(*name, HeaderValue::from_str(value).unwrap());
    }
    map
}

pub(crate) fn header_text(headers: &HeaderMap, name: &str) -> String {
    headers.get(name).unwrap().to_str().unwrap().to_owned()
}

pub(crate) fn gateway() -> GatewayTarget {
    GatewayTarget {
        api_base: String::from("http://127.0.0.1:4000"),
        api_key: SecretString::from(GATEWAY_KEY.to_owned()),
    }
}

pub(crate) fn sdk_setup() -> EndpointSetup {
    EndpointSetup {
        harness: Harness::ClaudeCode,
        model: None,
        gateway: None,
        api_key: None,
        api_base: None,
        metadata: JsonObject::new(),
    }
}

pub(crate) fn gateway_setup() -> EndpointSetup {
    let mut setup = sdk_setup();
    setup.gateway = Some(gateway());
    setup.model = Some(String::from(ENDPOINT_MODEL));
    setup.api_key = Some(SecretString::from(SDK_KEY.to_owned()));
    setup
}

pub(crate) fn endpoint_with<P>(setup: EndpointSetup, prices: Arc<P>) -> Arc<ModelEndpoint>
where
    P: CostPerToken + 'static,
{
    Arc::new(ModelEndpoint::new(setup, prices, &FixedRandom(0x11)).unwrap())
}

pub(crate) fn fixed_prices(text: &str) -> Arc<FixedPrices> {
    Arc::new(FixedPrices(dec(text)))
}

pub(crate) fn token_text(endpoint: &ModelEndpoint) -> String {
    endpoint.token.expose_secret().to_owned()
}

pub(crate) struct FixedPrices(pub(crate) Decimal);

impl CostPerToken for FixedPrices {
    fn cost_per_token(
        &self,
        _model: &str,
        _input_tokens: u64,
        _output_tokens: u64,
    ) -> Result<Decimal, CostError> {
        Ok(self.0)
    }
}

pub(crate) struct TokenPrices {
    pub(crate) per_token: Decimal,
    pub(crate) models: Mutex<Vec<String>>,
}

impl TokenPrices {
    pub(crate) fn new(per_token: Decimal) -> Self {
        Self {
            per_token,
            models: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn models(&self) -> Vec<String> {
        self.models.lock().unwrap().clone()
    }
}

impl CostPerToken for TokenPrices {
    fn cost_per_token(
        &self,
        model: &str,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Result<Decimal, CostError> {
        let mut seen = match self.models.lock() {
            Ok(seen) => seen,
            Err(poisoned) => poisoned.into_inner(),
        };
        seen.push(model.to_owned());
        drop(seen);
        let units = input_tokens.saturating_add(output_tokens);
        Ok(Decimal::from(units).saturating_mul(self.per_token))
    }
}

pub(crate) struct FixedRandom(pub(crate) u8);

impl RandomBytes for FixedRandom {
    fn fill(&self, buffer: &mut [u8]) -> Result<(), getrandom::Error> {
        buffer.fill(self.0);
        Ok(())
    }
}
