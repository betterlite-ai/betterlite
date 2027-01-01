use std::fs;
use std::path::PathBuf;

use betterlite_models::capture_rate::settings::SpendCaptureProvider;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::spend::capture_route::query::decode_capture_query;

#[rstest]
fn replays_the_capture_query_corpus(
    #[files("fuzz/corpus/capture_query/*")]
    #[files("src/spend/capture_route/tests/fixtures/*.txt")]
    path: PathBuf,
) {
    let bytes = fs::read(path).expect("corpus seed is readable");
    let decoded = decode_capture_query(&bytes);
    let again = decode_capture_query(&bytes);
    match (&decoded, &again) {
        (Ok(first), Ok(second)) => {
            assert_eq!(first, second);
            assert!(first.threshold > Decimal::ZERO);
            assert!(first.threshold <= Decimal::ONE);
            assert_eq!(first.provider, SpendCaptureProvider::Openai);
        }
        (Err(first), Err(second)) => assert_eq!(first, second),
        (Ok(_), Err(_)) | (Err(_), Ok(_)) => {
            panic!("two decodes of one corpus seed disagree");
        }
    }
}
