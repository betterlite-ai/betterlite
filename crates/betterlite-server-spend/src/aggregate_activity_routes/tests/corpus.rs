// the seeds only have to be survived; what they parse to is pinned by the route tests
#[rstest]
fn replays_the_aggregate_activity_query_corpus(
    #[files("fuzz/corpus/aggregate_activity_query/*")] path: PathBuf,
) {
    let bytes = fs::read(&path).expect("a corpus seed is readable");
    let parsed = parse_query(&bytes);
    assert_eq!(parsed.len(), 6, "one parse per entity shape");
}
