use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::cost_settings_routes::decode::CostManagementBody;
use crate::cost_settings_routes::decode::CostManagementKind;
use crate::cost_settings_routes::decode::decode_cost_management_body;
use crate::cost_settings_routes::validate::validate_discount;
use crate::cost_settings_routes::validate::validate_margin;

#[rstest]
fn replays_the_cost_management_corpus(#[files("fuzz/corpus/cost_management/*")] path: PathBuf) {
    let bytes = fs::read(&path).unwrap();
    for kind in [
        CostManagementKind::Discount,
        CostManagementKind::Margin,
        CostManagementKind::BlockUnpriced,
    ] {
        let Ok(body) = decode_cost_management_body(&bytes, kind) else {
            continue;
        };
        match body {
            CostManagementBody::Discount(amounts) => {
                let _validation = validate_discount(&amounts);
            }
            CostManagementBody::Margin(amounts) => {
                let _validation = validate_margin(&amounts);
            }
            CostManagementBody::BlockUnpriced { .. } => (),
        }
    }
}
