#![cfg(test)]

use std::collections::BTreeMap;

use crate::proxy_cli::deps::ports::TokenAuthApplier as _;
use betterlite_db::database_tokens::settings::TokenToggles;

use super::EnvironmentTokens;

fn environment(pooled: bool) -> BTreeMap<String, String> {
    let pairs = [
        ("DATABASE_HOST", "db.example.com"),
        ("DATABASE_PORT", "5432"),
        ("DATABASE_USERNAME", "service"),
        ("DATABASE_NAME", "proxy"),
        ("AWS_ACCESS_KEY_ID", "AKIAFIXTURE"),
        ("AWS_SECRET_ACCESS_KEY", "fixture-secret"),
        ("AWS_REGION", "us-east-1"),
        ("IAM_TOKEN_DB_AUTH", "true"),
    ];
    let mut environment: BTreeMap<String, String> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    if pooled {
        environment.insert(
            "LITELLM_PGBOUNCER_POOLED_DATABASE_URL".to_owned(),
            "true".to_owned(),
        );
    }
    environment
}

#[tokio::test]
async fn environment_tokens_write_the_minted_writer_url() {
    let applier = EnvironmentTokens;
    let toggles = TokenToggles {
        iam_token_db_auth: true,
        azure_postgresql_auth: false,
    };
    let mut environment = environment(false);
    let environment = tokio::task::spawn_blocking(move || {
        applier.apply(&mut environment, toggles).unwrap();
        environment
    })
    .await
    .expect("the applier runs away from the runtime");
    let url = environment
        .get("DATABASE_URL")
        .expect("the token applier writes DATABASE_URL");
    assert!(url.contains("db.example.com:5432"));
    assert!(url.contains("Action%3Dconnect"));
    assert!(url.contains("DBUser%3Dservice"));
    assert!(url.contains("X-Amz-Credential%3DAKIAFIXTURE"));

    let mut pooled = environment(true);
    let before = pooled.clone();
    let pooled = tokio::task::spawn_blocking(move || {
        EnvironmentTokens.apply(&mut pooled, toggles).unwrap();
        pooled
    })
    .await
    .expect("the applier runs away from the runtime");
    assert_eq!(pooled, before);
}
