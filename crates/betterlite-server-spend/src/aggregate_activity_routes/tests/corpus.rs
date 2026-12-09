// the seeds only have to be survived; what they parse to is pinned by the route tests
#[rstest]
fn replays_the_aggregate_activity_query_corpus(
    #[files("fuzz/corpus/aggregate_activity_query/*")] path: PathBuf,
) {
    let bytes = fs::read(&path).expect("a corpus seed is readable");
    drop(parse_query(&bytes));
}
