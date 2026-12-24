#![cfg(test)]

use betterlite_postgres_fixture::search_tools::SearchSeed;
use rstest::rstest;

use crate::OracleError;
use crate::tests::case_corpus::{decode_corpus_case, replay_case_corpus};

#[rstest]
#[case::absent("absent", Ok(None))]
#[case::empty("empty", Ok(Some(SearchSeed::Empty)))]
#[case::catalog("catalog", Ok(Some(SearchSeed::Catalog)))]
#[case::grants("grants", Ok(Some(SearchSeed::Grants)))]
#[case::unknown("unknown-variant", Err(()))]
#[case::map("wrong-type", Err(()))]
#[case::sequence("sequence", Err(()))]
#[case::truncated("truncated", Err(()))]
fn search_case_decode(#[case] file: &str, #[case] expected: Result<Option<SearchSeed>, ()>) {
    let seed = decode_corpus_case("search_case", file)
        .map(|case| case.database.unwrap().seed.search_tools);
    match expected {
        Ok(dataset) => assert_eq!(seed.unwrap(), dataset),
        Err(()) => assert!(matches!(seed, Err(OracleError::CaseParse { .. }))),
    }
}

#[test]
fn replays_the_search_case_corpus() {
    replay_case_corpus("search_case");
}
