use std::collections::BTreeMap;
use std::sync::Arc;

use crate::database_startup::tokens::SdkAzureTokens;
use crate::database_startup::tokens::{
    ProductionTokenError, production_credentials, production_token_providers,
};
use betterlite_azure::azure_default_chain::error::DefaultChainError;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::database_refresh_loop::minting::{DatabaseTokenMinter, TokenMinter};
use betterlite_db::database_tokens::endpoint::IAMEndpoint;
use betterlite_db::database_tokens::expiry::TokenAuthKind;
use betterlite_db::database_tokens::provider::{AzureProviderFactory, AzureTokenProvider};
use betterlite_db::database_tokens::strategy::{
    DatabaseTokenAuth, DatabaseTokenError, RdsIamTokenAuth,
};
use secrecy::ExposeSecret as _;
use secrecy::SecretString;
use tokio::runtime::Handle;
use tokio::task::JoinSet;

struct UnusedAzureFactory;

struct UnusedAzureProvider;

impl AzureTokenProvider for UnusedAzureProvider {
    type Error = DefaultChainError;

    fn token(&self) -> Result<SecretString, Self::Error> {
        Err(DefaultChainError::Credential {
            unavailable: true,
            message: "the unused test provider was called".to_owned(),
        })
    }
}

impl AzureProviderFactory for UnusedAzureFactory {
    type Provider = UnusedAzureProvider;
    type Error = DefaultChainError;

    fn build(&self, _scope: &str) -> Result<Arc<Self::Provider>, Self::Error> {
        Err(DefaultChainError::Credential {
            unavailable: true,
            message: "the unused test provider was built".to_owned(),
        })
    }
}

fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn config(pairs: &[(&str, &str)]) -> betterlite_config::types::Config {
    ConfigLoader {
        lookup: environment(pairs),
    }
    .load("")
    .expect("the test configuration loads")
}

#[tokio::test]
async fn rds_tokens_sign_inside_the_runtime() {
    let pairs = [
        ("AWS_ACCESS_KEY_ID", "AKIAFIXTURE"),
        ("AWS_SECRET_ACCESS_KEY", "fixture-secret"),
        ("AWS_REGION", "us-east-1"),
        ("AWS_REGION_NAME", "us-east-1"),
        ("AWS_EC2_METADATA_DISABLED", "true"),
        ("IAM_TOKEN_DB_AUTH", "true"),
    ];
    let providers =
        production_token_providers(&config(&pairs), &environment(&pairs), Handle::current())
            .expect("the RDS providers build from production settings");
    let minter = Arc::new(DatabaseTokenMinter {
        auth: Some(DatabaseTokenAuth::<UnusedAzureFactory>::Rds(
            RdsIamTokenAuth {
                provider: providers.rds,
            },
        )),
    });
    let endpoint = IAMEndpoint {
        host: "db.example.com".to_owned(),
        port: "5432".to_owned(),
        user: "service".to_owned(),
        name: "proxy".to_owned(),
        schema: None,
    };
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || minter.token(&endpoint));
    let minted = tasks
        .join_next()
        .await
        .expect("the blocking mint task was spawned")
        .expect("the blocking mint task joins")
        .expect("the RDS provider mints");
    let token = minted.expect("RDS auth produces a token");
    assert!(token.expose_secret().contains("db.example.com%3A5432"));
    assert!(token.expose_secret().contains("DBUser%3Dservice"));
    assert!(
        token
            .expose_secret()
            .contains("X-Amz-Credential%3DAKIAFIXTURE")
    );
    assert!(token.expose_secret().contains("Action%3Dconnect"));
}

#[tokio::test]
async fn azure_tokens_request_the_postgresql_scope() {
    use crate::redis_cloud_auth::tests::production_grants;
    use crate::redis_cloud_auth::tests::production_io;
    use crate::redis_cloud_auth::tests::support::FakeIo;
    use betterlite_azure::azure_default_chain::environment::ChainEnvironment;
    use betterlite_db::database_tokens::provider::AZURE_POSTGRESQL_SCOPE;

    let pairs = [
        ("AZURE_CREDENTIAL", "ClientSecretCredential"),
        ("AZURE_CLIENT_ID", "client"),
        ("AZURE_TENANT_ID", "tenant"),
        ("AZURE_CLIENT_SECRET", "secret"),
    ];
    let variables = environment(&pairs);
    let settings = config(&pairs);
    let chain = ChainEnvironment::from_settings(&settings.sections.azure_default_chain, &variables);
    let io: Arc<FakeIo> = production_io(
        r#"{"access_token":"azure-test-token","expires_in":3600}"#,
        1,
    );
    let grants = Arc::new(production_grants(&io, chain.clone()));
    let factory = SdkAzureTokens {
        grants: Some(grants),
        environment: chain,
    };
    let provider = factory
        .build(AZURE_POSTGRESQL_SCOPE)
        .expect("the client secret provider builds");
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || provider.token());
    let token = tasks
        .join_next()
        .await
        .expect("the Azure mint task was spawned")
        .expect("the Azure mint task joins")
        .expect("the Azure token mints");
    assert_eq!(token.expose_secret(), "azure-test-token");
    let forms = io.forms();
    assert_eq!(forms.len(), 1);
    assert!(
        forms[0]
            .iter()
            .any(|(name, value)| { name == "scope" && value == AZURE_POSTGRESQL_SCOPE })
    );
}

#[tokio::test]
async fn azure_tokens_refuse_an_incomplete_credential() {
    use crate::redis_cloud_auth::tests::production_grants;
    use crate::redis_cloud_auth::tests::production_io;
    use betterlite_azure::azure_default_chain::environment::ChainEnvironment;
    use betterlite_db::database_tokens::provider::AZURE_POSTGRESQL_SCOPE;

    let pairs = [
        ("AZURE_CREDENTIAL", "ClientSecretCredential"),
        ("AZURE_CLIENT_ID", "client"),
        ("AZURE_CLIENT_SECRET", "secret"),
    ];
    let variables = environment(&pairs);
    let settings = config(&pairs);
    let chain = ChainEnvironment::from_settings(&settings.sections.azure_default_chain, &variables);
    let io = production_io(r#"{"access_token":"unused","expires_in":3600}"#, 1);
    let factory = SdkAzureTokens {
        grants: Some(Arc::new(production_grants(&io, chain.clone()))),
        environment: chain,
    };
    let Err(refused) = factory.build(AZURE_POSTGRESQL_SCOPE) else {
        panic!("a client secret credential without a tenant does not build");
    };
    assert!(matches!(
        refused,
        DefaultChainError::MissingEnvironment {
            variable: "AZURE_TENANT_ID"
        }
    ));
    assert!(io.forms().is_empty());
}

#[tokio::test]
async fn production_azure_tokens_prepare_the_configured_provider() {
    let pairs = [
        ("AZURE_POSTGRESQL_AUTH", "true"),
        ("AZURE_CREDENTIAL", "ClientSecretCredential"),
        ("AZURE_CLIENT_ID", "client"),
        ("AZURE_TENANT_ID", "tenant"),
        ("AZURE_CLIENT_SECRET", "secret"),
    ];
    let settings = config(&pairs);
    let variables = environment(&pairs);
    let providers = production_token_providers(&settings, &variables, Handle::current())
        .expect("the Azure grants are prepared from production settings");
    providers
        .azure
        .provider()
        .expect("the production Azure provider builds");

    let disabled = production_token_providers(&config(&[]), &environment(&[]), Handle::current())
        .expect("disabled token providers need no Azure grants");
    assert!(matches!(
        disabled.azure.provider(),
        Err(DefaultChainError::Construction { .. })
    ));
}

#[tokio::test]
async fn production_credentials_follow_the_token_switches() {
    let env = [
        ("DATABASE_HOST", "db.example.com"),
        ("DATABASE_PORT", "5432"),
        ("DATABASE_USERNAME", "service"),
        ("DATABASE_NAME", "proxy"),
        ("AWS_ACCESS_KEY_ID", "AKIAFIXTURE"),
        ("AWS_SECRET_ACCESS_KEY", "fixture-secret"),
        ("AWS_REGION", "us-east-1"),
        ("AWS_EC2_METADATA_DISABLED", "true"),
        ("IAM_TOKEN_DB_AUTH", "true"),
    ];
    let variables = environment(&env);
    let settings = config(&env);
    let credentials = production_credentials(&settings, &variables, Handle::current())
        .expect("the RDS strategy resolves");
    assert_eq!(credentials.writer_token_auth, Some(TokenAuthKind::Rds));
    assert_eq!(credentials.reader_token_auth, Some(TokenAuthKind::Rds));
    let endpoint = IAMEndpoint {
        host: "db.example.com".to_owned(),
        port: "5432".to_owned(),
        user: "service".to_owned(),
        name: "proxy".to_owned(),
        schema: None,
    };
    let minter = Arc::clone(&credentials.minter);
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || minter.token(&endpoint));
    let token = tasks
        .join_next()
        .await
        .expect("the production mint task was spawned")
        .expect("the production mint task joins")
        .expect("the production minter resolves RDS credentials")
        .expect("RDS auth produces a token");
    assert!(token.expose_secret().contains("db.example.com%3A5432"));
    assert!(token.expose_secret().contains("DBUser%3Dservice"));
    assert!(
        token
            .expose_secret()
            .contains("X-Amz-Credential%3DAKIAFIXTURE")
    );

    let pooled_env = [
        ("DATABASE_HOST", "db.example.com"),
        ("DATABASE_PORT", "5432"),
        ("DATABASE_USERNAME", "service"),
        ("DATABASE_NAME", "proxy"),
        ("IAM_TOKEN_DB_AUTH", "true"),
        ("LITELLM_PGBOUNCER_POOLED_DATABASE_URL", "true"),
    ];
    let pooled = production_credentials(
        &config(&pooled_env),
        &environment(&pooled_env),
        Handle::current(),
    )
    .expect("pooled writer keeps reader token auth");
    assert_eq!(pooled.writer_token_auth, None);
    assert_eq!(pooled.reader_token_auth, Some(TokenAuthKind::Rds));

    let conflict_env = [
        ("IAM_TOKEN_DB_AUTH", "true"),
        ("AZURE_POSTGRESQL_AUTH", "true"),
    ];
    let conflict = production_credentials(
        &config(&conflict_env),
        &environment(&conflict_env),
        Handle::current(),
    );
    assert!(matches!(
        conflict,
        Err(ProductionTokenError::Strategy {
            source: DatabaseTokenError::Conflict { .. }
        })
    ));

    let no_tokens = production_credentials(&config(&[]), &environment(&[]), Handle::current())
        .expect("no token switches resolve to password auth");
    assert_eq!(no_tokens.writer_token_auth, None);
    assert_eq!(no_tokens.reader_token_auth, None);
}
