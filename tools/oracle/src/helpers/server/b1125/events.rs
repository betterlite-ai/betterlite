use crate::websocket_oracle::Frame;
use betterlite_models::decisions::Json;

pub(super) fn same_text(left: &Frame, right: &Frame) -> bool {
    let decode = |frame: &Frame| serde_json::from_str::<Json>(frame.text.as_deref()?).ok();
    left.text == right.text
        || decode(left)
            .zip(decode(right))
            .is_some_and(|(expected, observed)| event_matches(&expected, &observed))
}

// A fixture may mark a generated session, event, or item id. Every other key and array position must match.
fn event_matches(expected: &Json, observed: &Json) -> bool {
    match (expected, observed) {
        (Json::Text(mark), Json::Text(id)) if mark == "$generated" => !id.is_empty(),
        (Json::Object(fields), Json::Object(values)) => {
            fields.len() == values.len()
                && fields.iter().all(|(field, value)| {
                    let item = values.get(field);
                    item.is_some_and(|found| event_matches(value, found))
                })
        }
        (Json::List(items), Json::List(actual)) => {
            let mut pairs = items.iter().zip(actual);
            items.len() == actual.len() && pairs.all(|(want, got)| event_matches(want, got))
        }
        _ => expected == observed,
    }
}
