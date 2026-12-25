#![no_main]

use betterlite_server_spend::cost_settings_routes::decode::CostManagementBody;
use betterlite_server_spend::cost_settings_routes::decode::CostManagementKind;
use betterlite_server_spend::cost_settings_routes::decode::decode_cost_management_body;
use betterlite_server_spend::cost_settings_routes::validate::validate_discount;
use betterlite_server_spend::cost_settings_routes::validate::validate_margin;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    for kind in [
        CostManagementKind::Discount,
        CostManagementKind::Margin,
        CostManagementKind::BlockUnpriced,
    ] {
        let Ok(body) = decode_cost_management_body(data, kind) else {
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
});
