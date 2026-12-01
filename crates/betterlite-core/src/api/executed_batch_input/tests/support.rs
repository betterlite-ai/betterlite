#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::request_body_safety::{FormMetadataExtractor, ModelGrantLookup, ModelGrants};
use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use chrono::{DateTime, Utc};
use tokio::runtime::Builder;

use crate::api::api_boundaries::ApiLimits;
use crate::api::model_credentials::CredentialSource;

use super::super::BatchInputLine;
use super::super::input::{ExecutedBatchInputCall, ExecutedBatchInputInput};
use super::super::parse::BatchEndpoint;
use super::super::provider::FilesApiProbe;
use super::super::result::{ExecutedBatchInputResult, UpstreamValue};
use super::super::row::RowError;
use super::super::service::{ExecutedBatchInput, ExecutedBatchInputError};
use super::super::transition::BatchStatus;

pub(super) const CHAT: &str = "/v1/chat/completions";
pub(super) const NOW: i64 = 1_800_000_000;
pub(super) const CHAT_ROW: &str = r#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":{"model":"hosted_vllm/llama","messages":[]}}"#;

pub(super) fn locked<Value>(mutex: &Mutex<Value>) -> MutexGuard<'_, Value> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn block_on<Output, Fut>(future: Fut) -> Output
where
    Fut: Future<Output = Output>,
{
    Builder::new_current_thread()
        .build()
        .expect("the test runtime builds")
        .block_on(future)
}

pub(super) fn body(text: &str) -> JsonObject {
    serde_json::from_str::<JsonObject>(text).expect("the test body is JSON")
}

pub(super) fn moment(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 0).expect("the test timestamp is valid")
}

pub(super) fn row_json(custom_id: &str, url: &str, row_body: &str) -> String {
    format!(r#"{{"custom_id":"{custom_id}","method":"POST","url":"{url}","body":{row_body}}}"#)
}

#[derive(Debug, thiserror::Error)]
#[error("the scripted credential source failed")]
pub(super) struct SourceFailure;

pub(super) struct ScriptedSource {
    pub(super) credentials: Option<JsonObject>,
    pub(super) failing: bool,
    pub(super) asked: Mutex<Vec<(String, Option<String>)>>,
}

impl CredentialSource for ScriptedSource {
    type Error = SourceFailure;

    fn credentials_with_provider(
        &self,
        model_id: &str,
        team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, Self::Error> {
        locked(&self.asked).push((model_id.to_owned(), team_id.map(str::to_owned)));
        if self.failing {
            return Err(SourceFailure);
        }
        Ok(self.credentials.clone())
    }
}

pub(super) struct ScriptedProbe {
    pub(super) answers: Mutex<VecDeque<bool>>,
    pub(super) seen: Mutex<Vec<(String, Option<String>)>>,
}

#[async_trait]
impl FilesApiProbe for ScriptedProbe {
    async fn lacks_files_api(&self, api_base: &str, api_key: Option<&str>) -> bool {
        locked(&self.seen).push((api_base.to_owned(), api_key.map(str::to_owned)));
        locked(&self.answers).pop_front().unwrap_or(false)
    }
}

#[derive(Debug)]
struct NoGrants;

impl ModelGrantLookup for NoGrants {
    fn grants(&self, _model_group: &str) -> ModelGrants<'_> {
        ModelGrants::Absent
    }
}

#[derive(Debug)]
struct NoMetadata;

impl FormMetadataExtractor for NoMetadata {
    fn top_level_names(&self, _form_data: &JsonObject, _prefix: &str) -> Vec<String> {
        Vec::new()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Envelope {
    pub status: i64,
    pub error_type: String,
    pub param: Option<String>,
    pub code: String,
}

#[derive(Clone, Copy)]
pub(super) struct ParseInput<'text> {
    pub content: &'text str,
    pub endpoint: BatchEndpoint,
    pub model: &'text str,
    pub allow: bool,
}

fn resolved_provider(result: ExecutedBatchInputResult) -> Option<String> {
    let ExecutedBatchInputResult::ResolveProvider { provider } = result else {
        panic!("the resolve call answers its own tag");
    };
    provider
}

pub(super) struct Fixture {
    pub(super) catalog: Arc<ModelCatalog>,
    pub(super) environment: BTreeMap<String, String>,
    pub(super) known: BTreeSet<String>,
    pub(super) custom: BTreeSet<String>,
    pub(super) source: ScriptedSource,
    pub(super) probe: ScriptedProbe,
}

impl Fixture {
    pub(super) fn new(
        environment: &[(&str, &str)],
        credentials: Option<&str>,
        probes: &[bool],
        failing: bool,
    ) -> Self {
        let mut bundled = BundledCatalog::default();
        let catalog = bundled.get();
        let environment_by_name = environment
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        Self {
            catalog,
            environment: environment_by_name,
            known: BTreeSet::new(),
            custom: BTreeSet::new(),
            source: ScriptedSource {
                credentials: credentials.map(body),
                failing,
                asked: Mutex::new(Vec::new()),
            },
            probe: ScriptedProbe {
                answers: Mutex::new(probes.iter().copied().collect()),
                seen: Mutex::new(Vec::new()),
            },
        }
    }

    pub(super) fn context(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: self.catalog.as_ref(),
            known_model_names: &self.known,
            custom_providers: &self.custom,
            environment: &self.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }

    fn call(
        &self,
        call: ExecutedBatchInputCall,
    ) -> Result<ExecutedBatchInputResult, ExecutedBatchInputError<SourceFailure>> {
        let context = self.context();
        let grants = NoGrants;
        let metadata = NoMetadata;
        let allowed_hosts: [AllowedDestination; 0] = [];
        let service = ExecutedBatchInput {
            credentials: &self.source,
            probe: &self.probe,
            resolution: &context,
            grants: &grants,
            metadata: &metadata,
            allowed_hosts: &allowed_hosts,
            max_fallbacks: 0,
            limits: ApiLimits::default(),
        };
        block_on(service.run(&ExecutedBatchInputInput { call }))
    }

    pub(super) fn provider(&self, credentials: &JsonObject) -> Option<String> {
        self.provider_decision(ExecutedBatchInputCall::Provider {
            credentials: credentials.clone(),
        })
    }

    pub(super) fn provider_for(&self, credentials: &JsonObject) -> Option<String> {
        self.provider_decision(ExecutedBatchInputCall::ProviderFor {
            credentials: credentials.clone(),
        })
    }

    fn provider_decision(&self, call: ExecutedBatchInputCall) -> Option<String> {
        match self.call(call).expect("a provider decision cannot fail") {
            ExecutedBatchInputResult::Provider { provider }
            | ExecutedBatchInputResult::ProviderFor { provider } => provider,
            _other @ ExecutedBatchInputResult::Upstream { .. }
            | _other @ ExecutedBatchInputResult::ResolveProvider { .. }
            | _other @ ExecutedBatchInputResult::Decoded { .. }
            | _other @ ExecutedBatchInputResult::DecodeRefused
            | _other @ ExecutedBatchInputResult::ParseLines { .. }
            | _other @ ExecutedBatchInputResult::ParseInvalid { .. }
            | _other @ ExecutedBatchInputResult::Transition { .. }
            | _other @ ExecutedBatchInputResult::RunnerLost { .. }
            | _other @ ExecutedBatchInputResult::StopWatch { .. }
            | _other @ ExecutedBatchInputResult::BatchError { .. }
            | _other @ ExecutedBatchInputResult::RowError { .. } => {
                panic!("a provider call answers a provider decision")
            }
        }
    }

    pub(super) fn upstream(
        &self,
        credentials: &JsonObject,
        provider: &str,
    ) -> Option<UpstreamValue> {
        let result = self
            .call(ExecutedBatchInputCall::Upstream {
                credentials: credentials.clone(),
                provider: provider.to_owned(),
            })
            .expect("upstream resolution cannot fail");
        let ExecutedBatchInputResult::Upstream { upstream } = result else {
            panic!("the upstream call answers its own tag");
        };
        upstream
    }

    pub(super) fn resolve(
        &self,
        model: &str,
        team_id: Option<&str>,
    ) -> Result<Option<String>, ExecutedBatchInputError<SourceFailure>> {
        let result = self.call(ExecutedBatchInputCall::ResolveProvider {
            model: model.to_owned(),
            team_id: team_id.map(str::to_owned),
        })?;
        Ok(resolved_provider(result))
    }

    pub(super) fn decode(&self, raw: &str) -> Option<BatchInputLine> {
        let result = self
            .call(ExecutedBatchInputCall::Decode {
                raw: raw.to_owned(),
            })
            .expect("decoding cannot fail");
        match result {
            ExecutedBatchInputResult::Decoded { line } => Some(line),
            ExecutedBatchInputResult::DecodeRefused => None,
            _other @ ExecutedBatchInputResult::Provider { .. }
            | _other @ ExecutedBatchInputResult::Upstream { .. }
            | _other @ ExecutedBatchInputResult::ProviderFor { .. }
            | _other @ ExecutedBatchInputResult::ResolveProvider { .. }
            | _other @ ExecutedBatchInputResult::ParseLines { .. }
            | _other @ ExecutedBatchInputResult::ParseInvalid { .. }
            | _other @ ExecutedBatchInputResult::Transition { .. }
            | _other @ ExecutedBatchInputResult::RunnerLost { .. }
            | _other @ ExecutedBatchInputResult::StopWatch { .. }
            | _other @ ExecutedBatchInputResult::BatchError { .. }
            | _other @ ExecutedBatchInputResult::RowError { .. } => {
                panic!("a decode call answers its own tag")
            }
        }
    }

    fn parse(&self, input: ParseInput<'_>) -> ExecutedBatchInputResult {
        self.call(ExecutedBatchInputCall::Parse {
            content: input.content.to_owned(),
            endpoint: input.endpoint,
            model: input.model.to_owned(),
            allow_client_side_credentials: input.allow,
        })
        .expect("parsing cannot hit a byte limit here")
    }

    pub(super) fn parse_invalid(&self, input: ParseInput<'_>) -> Option<usize> {
        let ExecutedBatchInputResult::ParseInvalid { line_number } = self.parse(input) else {
            panic!("the fixture content is invalid");
        };
        line_number
    }

    pub(super) fn parse_lines(&self, input: ParseInput<'_>) -> Vec<BatchInputLine> {
        let ExecutedBatchInputResult::ParseLines { lines } = self.parse(input) else {
            panic!("the fixture content is valid");
        };
        lines
    }

    pub(super) fn transition(&self, current: &str, requested: BatchStatus) -> BatchStatus {
        let result = self
            .call(ExecutedBatchInputCall::Transition {
                current_status: current.to_owned(),
                requested,
            })
            .expect("a transition cannot fail");
        let ExecutedBatchInputResult::Transition { status } = result else {
            panic!("the transition call answers its own tag");
        };
        status
    }

    pub(super) fn lost(&self, status: &str, updated_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        let result = self
            .call(ExecutedBatchInputCall::RunnerLost {
                status: status.to_owned(),
                updated_at,
                now,
            })
            .expect("a liveness check cannot fail");
        let ExecutedBatchInputResult::RunnerLost { lost } = result else {
            panic!("the liveness call answers its own tag");
        };
        lost
    }

    pub(super) fn watch(
        &self,
        interval: f64,
        statuses: &[Option<&str>],
        ticks: &[f64],
    ) -> (Vec<bool>, usize) {
        let scripted = statuses
            .iter()
            .map(|status| status.map(str::to_owned))
            .collect();
        let result = self
            .call(ExecutedBatchInputCall::StopWatch {
                interval_seconds: interval,
                statuses: scripted,
                ticks: ticks.to_vec(),
            })
            .expect("the stop watch cannot fail");
        let ExecutedBatchInputResult::StopWatch { stopped, loads } = result else {
            panic!("the stop watch call answers its own tag");
        };
        (stopped, loads)
    }

    pub(super) fn batch_error(&self, status_code: i64, message: &str) -> Envelope {
        let result = self
            .call(ExecutedBatchInputCall::BatchError {
                status_code,
                message: message.to_owned(),
            })
            .expect("building an exception cannot fail");
        let ExecutedBatchInputResult::BatchError {
            status,
            error_type,
            param,
            code,
        } = result
        else {
            panic!("the error call answers its own tag");
        };
        Envelope {
            status,
            error_type,
            param,
            code,
        }
    }

    pub(super) fn row_error(&self, status: Option<i64>, message: &str) -> RowError {
        let result = self
            .call(ExecutedBatchInputCall::RowError {
                status_code: status,
                message: message.to_owned(),
            })
            .expect("building a row error cannot fail");
        let ExecutedBatchInputResult::RowError { status_code, body } = result else {
            panic!("the row error call answers its own tag");
        };
        RowError { status_code, body }
    }
}
