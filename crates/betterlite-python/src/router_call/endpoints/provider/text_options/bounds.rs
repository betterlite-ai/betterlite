use super::super::fields::argument;
use crate::router_call::endpoints::destination::Budget;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;

pub(in crate::router_call::endpoints) fn check_text_options(
    args: &RequestMap,
) -> Result<(), GenericError> {
    for field in ["provider_specific_header", "additional_drop_params"] {
        let Some(value) = args.get(field) else {
            continue;
        };
        let mut budget = Budget {
            nodes: 1024,
            bytes: TransportLimits::DEFAULT.header_bytes,
        };
        if matches!(value, Json::List(items) if items.len() > 256) || budget.charge(value).is_none()
        {
            return Err(argument(
                field,
                "at most 256 entries, 1024 JSON values and 64 KiB of keys and values",
            ));
        }
    }
    Ok(())
}
