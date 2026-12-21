use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_prompts::dotprompt_templates::preview::render;

use super::decode::{DecodeError, decode_preview_body, decode_prompt_upload};

pub(crate) fn exercise(data: &[u8]) {
    let limits = ApiLimits::default();
    match data {
        [b'J', body @ ..] => match decode_preview_body(body, &limits) {
            Ok(request) => drop(render(request)),
            Err(DecodeError::Json { issue, .. }) => drop(serde_json::to_vec(&issue)),
            Err(_) => {}
        },
        [b'M', high, low, rest @ ..] => {
            let length = u16::from_be_bytes([*high, *low]);
            if let Some((media, body)) = rest.split_at_checked(usize::from(length)) {
                drop(decode_prompt_upload(media, body, &limits));
            }
        }
        _ => {}
    }
}
