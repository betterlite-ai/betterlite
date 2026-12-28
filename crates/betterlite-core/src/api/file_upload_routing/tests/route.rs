#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_config::api::provider_settings_list::SettingsListError;
use betterlite_config::sections::file_upload_routing::Settings;
use betterlite_db::auxiliary_repository::file_content::ManagedFileContentRepository;
use betterlite_models::decisions::Json;
use betterlite_openai::files::records::CreatePurpose;

use crate::api::file_storage_service::error::StorageServiceError;
use crate::api::file_storage_service::tests::publisher;
use crate::api::file_storage_service::tests::support::{Recorder, backend_deps, upload_deps};
use crate::api::file_upload_routing::error::{RouteError, UploadPolicyError};
use crate::api::file_upload_routing::executed::ExecutedProbe;
use crate::api::file_upload_routing::route::{
    RouteDeps, RouteRequest, RoutedFile, route_create_file,
};
use crate::api::managed_file_routes::provider::Provider;

use super::support::{
    Balancer, Fail, Grants, Probe, Providers, Resolution, Router, Sent, file_write, locked, object,
    upload,
};

const OPENAI: &str = r#"{"custom_llm_provider":"openai","model":"gpt-4o","api_key":"sk-model","api_base":"http://model.test/v1"}"#;
const VLLM: &str = r#"{"custom_llm_provider":"hosted_vllm","model":"hosted_vllm/llama","api_base":"http://vllm.test/v1"}"#;

type Outcome = Result<RoutedFile, RouteError<Fail, Fail, Fail, Fail>>;

struct NoProviders;

impl ProviderModels for NoProviders {
    fn valid_models(
        &self,
        _provider: Option<&str>,
        _parameters: Option<&ModelParameters>,
    ) -> Option<Vec<String>> {
        None
    }
}

// one route call: the request's destination arguments, and what the router and settings hold
struct Route<'case> {
    router: Option<&'case Router>,
    files: Settings,
    probes: &'case [bool],
    model: Option<&'case str>,
    targets: &'case [&'case str],
    storage: Option<&'case str>,
    router_model: Option<&'case str>,
    database: bool,
}

impl<'case> Route<'case> {
    fn new(router: Option<&'case Router>) -> Self {
        Self {
            router,
            files: Settings::default(),
            probes: &[],
            model: None,
            targets: &[],
            storage: None,
            router_model: None,
            database: false,
        }
    }

    async fn run(&self, balancer: Option<&Balancer>) -> (Outcome, Vec<Sent>) {
        let resolution = Resolution::new();
        let context = resolution.context();
        let probe = Probe::default();
        locked(&probe.answers).extend(self.probes.iter().copied());
        let write = file_write(
            Providers {
                file_id: "file-abc".to_owned(),
                sent: Mutex::new(Vec::new()),
            },
            &context,
        );
        let (providers, snapshot) = (NoProviders, CredentialSnapshot::default());
        let expansion = ExpansionContext {
            providers: &providers,
            credentials: &snapshot,
            deployments: None,
        };
        let grants = Grants::default();
        let deps = RouteDeps {
            router: self.router,
            balancer,
            grants: &grants,
            probe: ExecutedProbe {
                probe: &probe,
                context: &context,
            },
            expansion: &expansion,
            write: &write,
            storage: upload_deps(backend_deps(
                &Recorder::new(&[]),
                self.database
                    .then(|| ManagedFileContentRepository::new(None, publisher())),
                BTreeMap::new(),
            )),
            files: &self.files,
        };
        let outcome = self.send(deps).await;
        (outcome, locked(&write.providers.sent).clone())
    }

    async fn send(
        &self,
        deps: RouteDeps<'_, Router, Grants, Providers, ManagedFileContentRepository<'_>, Balancer>,
    ) -> Outcome {
        let names: Vec<String> = self.targets.iter().map(|name| (*name).to_owned()).collect();
        let identity = super::support::principal();
        let request = RouteRequest {
            upload: upload(CreatePurpose::Batch),
            principal: &identity,
            team_id: None,
            target_model_names: &names,
            is_router_model: self.router_model.is_some(),
            router_model: self.router_model,
            custom_llm_provider: Provider::Hint("openai"),
            model: self.model,
            target_storage: self.storage,
        };
        route_create_file(deps, request).await
    }
}

fn proxy(outcome: Outcome) -> (String, Option<String>, String) {
    let exception = match outcome {
        Err(
            RouteError::Policy(UploadPolicyError::Proxy(exception))
            | RouteError::Storage(StorageServiceError::Proxy(exception)),
        ) => exception,
        other => panic!("expected a ProxyException, got {other:?}"),
    };
    (
        exception.message.clone(),
        exception.param.clone(),
        exception.code.clone(),
    )
}

#[tokio::test]
async fn litellm_db_is_not_a_storage_a_caller_picks() {
    let router = Router::with(&[("m", OPENAI)]);
    let mut route = Route::new(Some(&router));
    route.storage = Some("litellm_db");
    route.model = Some("m");
    let (outcome, sent) = route.run(None).await;
    let (message, param, code) = proxy(outcome);
    assert_eq!(
        message,
        "target_storage=litellm_db is not a storage a caller can pick: LiteLLM chooses it on its own for the batch input files of a model whose batches it runs itself, so upload with purpose=batch and name that model instead of target_storage"
    );
    assert_eq!(
        (param.as_deref(), code.as_str()),
        (Some("target_storage"), "400")
    );
    assert!(sent.is_empty() && router.reads().is_empty());
}

#[tokio::test]
async fn other_explicit_storage_wins_over_the_model() {
    let router = Router::with(&[("m", OPENAI)]);
    let mut route = Route::new(Some(&router));
    route.storage = Some("s3_storage");
    route.model = Some("m");
    let (outcome, sent) = route.run(None).await;
    assert_eq!(proxy(outcome).1.as_deref(), Some("target_storage"));
    assert!(sent.is_empty());
}

#[tokio::test]
async fn an_executed_batch_model_routes_to_litellm_db() {
    let router = Router::with(&[("m", VLLM)]);
    let mut route = Route::new(Some(&router));
    route.model = Some("m");
    route.probes = &[true];
    let (outcome, sent) = route.run(None).await;
    let (message, param, _) = proxy(outcome);
    assert_eq!(
        message,
        "Storage backend litellm_db requires a database-connected proxy"
    );
    assert_eq!(param.as_deref(), Some("target_storage"));
    assert!(sent.is_empty());
    route.database = true;
    let (connected, written) = route.run(None).await;
    let (refusal, named, _) = proxy(connected);
    assert_eq!(
        refusal,
        "Uploading with target_model_names requires a database-connected proxy, and this proxy has no database configured"
    );
    assert_eq!(named.as_deref(), Some("target_model_names"));
    assert!(written.is_empty());
}

#[tokio::test]
async fn the_named_model_uploads_with_its_credentials_and_encodes_the_id() {
    let router = Router::with(&[("m", OPENAI)]);
    let mut route = Route::new(Some(&router));
    route.model = Some("m");
    route.targets = &["n"];
    let (outcome, sent) = route.run(None).await;
    let Ok(RoutedFile::Provider(file)) = outcome else {
        panic!("the provider answers");
    };
    assert_eq!(file.id, "file-bGl0ZWxsbTpmaWxlLWFiYzttb2RlbCxt");
    assert_eq!(sent[0].api_base.as_deref(), Some("http://model.test/v1"));
    assert_eq!(sent[0].api_key.as_deref(), Some("sk-model"));
}

#[tokio::test]
async fn targets_without_a_model_need_the_managed_files_hook() {
    let router = Router::default();
    let mut route = Route::new(Some(&router));
    route.targets = &["n"];
    let (outcome, sent) = route.run(None).await;
    let Err(RouteError::Policy(UploadPolicyError::Proxy(exception))) = outcome else {
        panic!("the managed hook is missing");
    };
    assert_eq!(
        (exception.message.as_str(), exception.error_type.as_str()),
        ("Managed files hook not found", "internal_server_error")
    );
    assert_eq!(
        (exception.param.as_deref(), exception.code.as_str()),
        (None, "500")
    );
    assert!(sent.is_empty());
}

#[tokio::test]
async fn the_legacy_balancer_takes_a_known_router_model_only_when_enabled() {
    let mut route = Route::new(None);
    route.router_model = Some("gpt");
    route.files.batch_loadbalancing = true;
    let balancer = Balancer::default();
    let (outcome, _) = route.run(Some(&balancer)).await;
    assert!(matches!(outcome, Ok(RoutedFile::Provider(file)) if file.id == "file-balanced"));
    assert_eq!(locked(&balancer.models).clone(), ["gpt"]);
    let (missing, _) = route.run(None).await;
    assert!(matches!(missing, Err(RouteError::RouterMissing)));
    assert_eq!(
        RouteError::<Fail, Fail, Fail, Fail>::RouterMissing.to_string(),
        "LLM Router not initialized. Ensure models added to proxy."
    );
}

#[tokio::test]
async fn files_settings_need_a_value_before_the_provider_upload() {
    let (outcome, sent) = Route::new(None).run(None).await;
    assert!(matches!(
        outcome,
        Err(RouteError::Settings(SettingsListError::Unset { .. }))
    ));
    assert!(sent.is_empty());
}

#[tokio::test]
async fn the_matching_files_settings_record_sets_the_upload_credentials() {
    let mut route = Route::new(None);
    let record = object(
        r#"{"custom_llm_provider":"openai","api_key":"sk-files","api_base":"http://files.test/v1"}"#,
    );
    route.files.files_settings = Some(vec![Json::Object(record)]);
    route.files.batch_loadbalancing = true;
    let (outcome, sent) = route.run(None).await;
    assert!(matches!(outcome, Ok(RoutedFile::Provider(file)) if file.id == "file-abc"));
    assert_eq!(sent[0].api_key.as_deref(), Some("sk-files"));
    assert_eq!(sent[0].api_base.as_deref(), Some("http://files.test/v1"));
}
