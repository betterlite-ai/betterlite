#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;

use super::database_configured;

const URL: &str = "postgresql://user:pass@localhost:5432/betterlite";

fn config(text: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(text)
    .expect("the test config loads")
}

fn configured(text: &str, environment: &[(&str, &str)]) -> Config {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<String, String>>();
    ConfigLoader { lookup }
        .load(text)
        .expect("the test config loads")
}

// the pending-registration write needs a database from either the config or the environment
#[test]
fn database_configured_reads_both_urls() {
    let absent = config("general_settings:\n  master_key: secret-master-key\n");
    assert!(!database_configured(&absent));
    let empty = config("general_settings:\n  database_url: \"\"\n");
    assert!(!database_configured(&empty));
    let from_config = config(&format!("general_settings:\n  database_url: \"{URL}\"\n"));
    assert!(database_configured(&from_config));
    let from_environment = configured(
        "general_settings:\n  master_key: secret-master-key\n",
        &[("DATABASE_URL", URL)],
    );
    assert!(database_configured(&from_environment));
}
