use betterlite_auth::auth_user_lookup::cache::UserCache as _;

#[test]
fn testing_user_lookup_cache_reports_a_sixty_second_management_ttl() {
    let lookup = user_lookup().unwrap();
    assert_eq!(lookup.cache.management_ttl().to_bits(), 60.0_f64.to_bits());
}
