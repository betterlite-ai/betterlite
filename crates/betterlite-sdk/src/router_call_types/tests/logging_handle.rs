use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_models::decisions::Json;

use super::Fake;
use crate::call_setup::RequestMap;
use crate::call_wrapper::state::LoggingHandle;
use crate::rag_query_call::pipeline::tests::logging_handle;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::executors::GenericExecutors;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_call_types::RouterCallTypes;
use crate::router_completion::tests::logging_handle::{handle_counts, request_handles};
use crate::router_generic::tests::support::{Harness, harness};

const FILE_DELETE: &str = "afile_delete";

// the afile_delete executor the table hands the walk, keeping every request an attempt gives it
#[derive(Default)]
struct Recorded(Mutex<Vec<GenericRequest>>);

#[async_trait]
impl GenericCallExecutor for Recorded {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        self.0.lock().unwrap().push(request);
        Ok(GenericOutcome::Json(Json::Null))
    }
}

// afile_delete through the table's Generic route into RouterGeneric's walk, then the walk's retry and a fallback hop
async fn walk_three_attempts(logging: Option<LoggingHandle>) -> Vec<Option<LoggingHandle>> {
    let Harness { fakes, router, .. } = harness();
    let recorded = Arc::new(Recorded::default());
    let executor: Arc<dyn GenericCallExecutor> = Arc::<Recorded>::clone(&recorded);
    let fake = Arc::new(Fake::default());
    let table = Arc::new(RouterCallTypes {
        generic: Arc::new(router),
        executors: GenericExecutors::new(vec![(String::from(FILE_DELETE), executor)]).unwrap(),
        assistants: Arc::<Fake>::clone(&fake),
        moderation: Arc::<Fake>::clone(&fake),
        responses: Arc::<Fake>::clone(&fake),
        search: Arc::<Fake>::clone(&fake),
        container: Arc::<Fake>::clone(&fake),
        embeddings: fake,
    });
    let args: RequestMap = serde_json::from_str(r#"{"model":"my-group"}"#).unwrap();
    let request = GenericRequest {
        call_type: String::from(FILE_DELETE),
        args,
        logging,
        caller: None,
    };
    table
        .call_with(request)
        .await
        .expect("the first attempt answers");
    let run = fakes.fallbacks.runs.lock().unwrap()[0].run.clone();
    let attempt = Arc::clone(&fakes.fallbacks.runs.lock().unwrap()[0].attempt);
    attempt
        .call(run.request.clone())
        .await
        .expect("the retried attempt answers");
    let mut hop = run.request;
    hop.insert(String::from("model"), Json::Text(String::from("my-backup")));
    attempt.call(hop).await.expect("the fallback hop answers");
    let calls = recorded.0.lock().unwrap();
    request_handles(&calls)
}

#[tokio::test]
async fn logging_handle_reaches_the_first_attempt_its_retry_and_a_fallback_hop() {
    let handle = logging_handle();
    let seen = walk_three_attempts(Some(handle.clone())).await;
    assert_eq!(handle_counts(&seen, &handle), (3, 0));
}

#[tokio::test]
async fn logging_handle_stays_none_when_the_call_was_given_none() {
    let seen = walk_three_attempts(None).await;
    assert_eq!(handle_counts(&seen, &logging_handle()), (0, 3));
}
