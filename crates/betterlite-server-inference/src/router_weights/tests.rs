#![cfg(test)]

use std::convert::Infallible;
use std::mem::replace;

use betterlite_config::sections::router_weights::Group;
use betterlite_models::decisions::Json;
use betterlite_router::simple_shuffle::Candidate;
use rand::TryRng;
use rstest::rstest;

use super::{decode, select};

struct Draws(u64, u64);
impl TryRng for Draws {
    type Error = Infallible;
    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Ok(replace(&mut self.0, self.1).max(1))
    }
    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(u32::MAX)
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        dest.fill(0);
        Ok(())
    }
}

const FIRST: Candidate = Candidate {
    weight: 1,
    rpm: 0,
    tpm: 0,
};
const SECOND: Candidate = Candidate {
    weight: 0,
    rpm: 1,
    tpm: 0,
};
const POOL: [(&str, Candidate); 2] = [("a", FIRST), ("b", SECOND)];

#[rstest]
#[case::before("1", "3", 0x3fff_ffff_ffff_ffff, 0, 0)]
#[case::exact("1", "3", 0x4000_0000_0000_0000, 0, 1)]
#[case::tiny("1", "1099511627776", 0xfff0_0000_0000_0000, 1, 0)]
#[case::tiny_rounds_down("1", "1099511627776", 0, 0, 1)]
#[case::overflow("1e308", "1e308", 0x8000_0000_0000_0000, 0, 1)]
#[case::zero("0", "1", 0, 0, 1)]
fn scoped_draw(
    #[case] first: &str,
    #[case] second: &str,
    #[case] offset: u64,
    #[case] sample: u64,
    #[case] expected: usize,
) {
    let body = format!(r#"{{"weights":{{"g":{{"a":{first},"b":{second}}}}}}}"#);
    let settings = serde_json::from_str(&body).unwrap();
    let groups = decode(&settings).unwrap().unwrap();
    let mut draws = Draws(offset, sample);
    assert_eq!(select(&POOL, &groups["g"], &mut draws).unwrap(), expected);
}

#[test]
fn no_eligible_override() {
    assert_eq!(select(&POOL, &Group::new(), &mut Draws(0, 0)).unwrap(), 0);
    assert_eq!(decode(&Json::Null).unwrap(), None);
}
