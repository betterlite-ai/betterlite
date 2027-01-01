#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use betterlite_models::provider_defaults_a::environment::EnvironmentLookup as _;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use tokio::runtime::Handle;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;

use super::{ManagedEnvironment, Withheld};

const KEY: &str = "OPENAI_API_KEY";

#[rstest]
#[case::withheld(KEY, Some(Withheld::Audio), None, &[], true)]
#[case::base_url("OPENAI_BASE_URL", Some(Withheld::Audio), None, &[], true)]
#[case::api_base("OPENAI_API_BASE", Some(Withheld::Audio), None, &[], true)]
#[case::organization("OPENAI_ORGANIZATION", Some(Withheld::Audio), None, &[], true)]
#[case::hosted(KEY, Some(Withheld::Organization), Some("managed-key"), &[KEY], false)]
#[case::live_map("OPENAI_BASE_URL", None, Some("http://live.test/v1"), &[], false)]
#[tokio::test]
async fn managed_lookup_reads_the_live_secrets(
    #[case] name: &'static str,
    #[case] withheld: Option<Withheld>,
    #[case] expected: Option<&str>,
    #[case] reads: &[&str],
    #[case] asked: bool,
) {
    let reader = Arc::new(RecordingReader::default());
    let answers = BTreeMap::from([(KEY.to_owned(), "managed-key".to_owned())]);
    *reader.answers.lock().unwrap() = answers;
    let live = BTreeMap::from([
        (
            "OPENAI_BASE_URL".to_owned(),
            "http://live.test/v1".to_owned(),
        ),
        (KEY.to_owned(), "live-key".to_owned()),
    ]);
    let hosted = Some(vec![KEY.to_owned()]);
    let environment = Arc::new(AsyncMutex::new(live));
    let lookup = ManagedEnvironment {
        secrets: live_with_reader(Arc::clone(&reader), hosted, environment),
        runtime: Handle::current(),
        withheld,
        asked: AtomicBool::new(false),
    };
    let mut jobs = JoinSet::new();
    jobs.spawn_blocking(move || (lookup.lookup(name), lookup.asked.into_inner()));
    let (found, flagged) = jobs.join_next().await.unwrap().unwrap();
    assert_eq!(found.as_deref(), expected);
    assert_eq!(flagged, asked);
    assert_eq!(reader.reads.lock().unwrap().as_slice(), reads);
}
