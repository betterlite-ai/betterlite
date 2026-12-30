use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use rstest::rstest;

use crate::api::batch_limit_descriptors::input::BatchLimitPrincipal;
use crate::api::batch_precall::cache::{BatchRedisCache, BatchRedisWarm};
use crate::api::batch_precall::input::{BatchPrecallCall, BatchPrecallInput, BatchRetrieveCall};
use crate::api::batch_precall::result::BatchPrecallResult;
use crate::api::request_destination::RequestData;

use super::support::{
    CACHE_KEY, KEY, RemoteAnswer, Rig, batch_response, envelope, retrieve_input,
    retrieve_input_with_metadata,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Split {
    MemoryHit,
    WarmFromRedis,
    BackingStoreHit,
    NotRedis,
    NoCache,
    ScanRaised,
    ScanLogged,
    MissingMetadata,
    Keyless,
}

// what one pass leaves behind: its answer and every cache call it made, so both paths compare whole
#[derive(Debug, PartialEq, Eq)]
struct Trace {
    data: RequestData,
    cached: Option<Json>,
    warm: BatchRedisWarm,
    memory: BTreeMap<String, Json>,
    sets: Vec<String>,
    pipelines: Vec<Vec<String>>,
    scans: Vec<String>,
    batches: Vec<Vec<String>>,
    hits: Vec<String>,
}

fn split_rig(split: Split) -> Rig {
    let mut rig = Rig::new();
    rig.verbose_stdout = true;
    let stored = envelope(Some(10.0_f64), batch_response());
    match split {
        Split::MemoryHit | Split::NoCache => {
            rig.memory.store(CACHE_KEY, stored);
        }
        Split::WarmFromRedis => {
            rig.remote.scan = RemoteAnswer::Value(vec![String::from(CACHE_KEY)]);
            rig.remote.batch_get = RemoteAnswer::Value(vec![(String::from(CACHE_KEY), stored)]);
        }
        Split::BackingStoreHit => {
            rig.remote.get = RemoteAnswer::Value(Some(stored));
        }
        Split::NotRedis => {
            rig.remote.redis = false;
            rig.remote.get = RemoteAnswer::Value(Some(stored));
        }
        Split::ScanRaised => {
            rig.remote.scan = RemoteAnswer::Http {
                status: 400,
                detail: Json::Text(String::from("the scan was rejected")),
            };
            rig.remote.get = RemoteAnswer::Value(Some(stored));
        }
        Split::ScanLogged => {
            rig.remote.scan = RemoteAnswer::Failed(String::from("redis is down"));
        }
        Split::MissingMetadata | Split::Keyless => {}
    }
    rig
}

fn split_call(split: Split, max_age: Option<i64>) -> BatchRetrieveCall {
    let input = if split == Split::MissingMetadata {
        retrieve_input_with_metadata(None)
    } else {
        retrieve_input(Some(CACHE_KEY), max_age)
    };
    let BatchPrecallCall::Retrieve(mut call) = input.call else {
        panic!("the retrieve input carries a retrieve call");
    };
    if split == Split::Keyless {
        call.principal = BatchLimitPrincipal(BTreeMap::new());
    }
    call
}

fn trace(rig: &Rig, data: RequestData, cached: Option<Json>, warm: BatchRedisWarm) -> Trace {
    Trace {
        data,
        cached,
        warm,
        memory: rig.memory.values.lock().unwrap().clone(),
        sets: rig.memory.set_keys(),
        pipelines: rig.memory.pipeline_keys(),
        scans: rig.remote.scan_patterns(),
        batches: rig.remote.batch_keys(),
        hits: rig.remote.hits(),
    }
}

async fn through_retrieve(split: Split, max_age: Option<i64>) -> Trace {
    let rig = split_rig(split);
    let input = BatchPrecallInput {
        call: BatchPrecallCall::Retrieve(split_call(split, max_age)),
    };
    let result = if split == Split::NoCache {
        rig.run_without_remote(&input).await
    } else {
        rig.run(&input).await
    };
    let BatchPrecallResult::Retrieve(retrieved) = result.unwrap() else {
        panic!("a retrieve answers with the retrieve result");
    };
    let warm = BatchRedisWarm {
        raised: retrieved.raised,
        diagnostics: retrieved.diagnostics,
        printed: retrieved.printed,
    };
    trace(&rig, retrieved.data, retrieved.cached, warm)
}

// the hook's order: warm under the caller's namespace, then read the preset key unless the warm-up raised
#[rstest]
#[case::memory_hit(Split::MemoryHit, None)]
#[case::within_max_age(Split::MemoryHit, Some(100))]
#[case::past_max_age(Split::MemoryHit, Some(30))]
#[case::warm_from_redis(Split::WarmFromRedis, None)]
#[case::backing_store_hit(Split::BackingStoreHit, None)]
#[case::not_redis(Split::NotRedis, None)]
#[case::no_cache(Split::NoCache, None)]
#[case::scan_raised(Split::ScanRaised, None)]
#[case::scan_logged(Split::ScanLogged, None)]
#[case::missing_metadata(Split::MissingMetadata, None)]
#[case::keyless(Split::Keyless, None)]
#[tokio::test]
async fn batch_redis_halves_match_retrieve(#[case] split: Split, #[case] max_age: Option<i64>) {
    let rig = split_rig(split);
    let call = split_call(split, max_age);
    let cache = BatchRedisCache {
        memory: &rig.memory,
        remote: (split != Split::NoCache).then_some(&rig.remote),
        verbose_stdout: rig.verbose_stdout,
        clock: &rig.clock,
        limits: rig.limits,
    };
    let mut data = call.data;
    let api_key = (split != Split::Keyless).then_some(KEY);
    let warm = cache.warm(api_key, &call.call_type, &mut data).await;
    let cached = if warm.raised.is_none()
        && let Some(key) = &call.cache_key
    {
        cache.read(key, max_age).await
    } else {
        None
    };
    let halves = trace(&rig, data, cached, warm);
    assert_eq!(halves, through_retrieve(split, max_age).await);
}

// the read alone: a memory hit skips Redis, a Redis hit is warmed back for a minute, and without litellm.cache even a memory entry is a miss
#[rstest]
#[case::memory_hit(Split::MemoryHit, true, None)]
#[case::backing_store_hit(Split::BackingStoreHit, true, Some(CACHE_KEY))]
#[case::no_cache(Split::NoCache, false, None)]
#[tokio::test]
async fn batch_redis_read_alone(
    #[case] split: Split,
    #[case] found: bool,
    #[case] hit: Option<&str>,
) {
    let rig = split_rig(split);
    let cache = BatchRedisCache {
        memory: &rig.memory,
        remote: (split != Split::NoCache).then_some(&rig.remote),
        verbose_stdout: false,
        clock: &rig.clock,
        limits: rig.limits,
    };
    let cached = cache.read(CACHE_KEY, None).await;
    let hits: Vec<String> = hit.into_iter().map(String::from).collect();
    assert_eq!(cached.is_some(), found);
    assert_eq!(rig.remote.hits(), hits);
    assert_eq!(rig.memory.set_keys(), hits);
    assert_eq!(rig.memory.set_ttls(), vec![60.0_f64; hits.len()]);
}
