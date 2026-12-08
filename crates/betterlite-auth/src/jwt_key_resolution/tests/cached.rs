use betterlite_config::sections::jwt_settings::records::UnregisteredClientBehavior::FallbackTeamMapping;

use super::super::ports::Resolution;
use super::support::{
    TestCache, TestIdentity, events, exposed, failing_source, key, lookup_deps, recorded, settings,
};
use super::{cache_key, resolve_with};

// a cache entry holding the mapping's token hash answers on its own, without touching the database
#[tokio::test]
async fn cached_token_hash_resolves_without_a_mapping_lookup() {
    let events = events();
    let settings = settings(FallbackTeamMapping, Some("role"));
    let cache = TestCache::new(&events);
    cache.seed(&cache_key(None), "hash-cached");
    let identity = TestIdentity::with_key(&events, "hash-cached", key("hash-cached", None, None));
    let source = failing_source(&events);
    let deps = lookup_deps(&settings, Some(&source), &cache, &identity);
    let Resolution::Key(mapped) = resolve_with(r#"{"role":"admin"}"#, &deps).await.unwrap() else {
        panic!("the cached mapping answers without a query");
    };
    assert_eq!(exposed(mapped.view.token.token.as_ref()), "hash-cached");
    assert_eq!(
        recorded(&events),
        vec![
            format!("cache get {}", cache_key(None)),
            "identity resolve hash-cached".to_owned(),
        ]
    );
}
