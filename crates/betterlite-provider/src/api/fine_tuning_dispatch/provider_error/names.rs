use betterlite_models::request_pricing::custom_fields::CUSTOM_PRICING_FIELDS;
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_vertex::google_native_content::map::camel_to_snake;
use percent_encoding::percent_decode_str;

pub(super) fn credential_names() -> SensitiveDataMasker {
    let mut classifier = SensitiveDataMasker::with_patterns(
        [
            "apikey",
            "sig",
            "signature",
            "accesstoken",
            "refreshtoken",
            "clientsecret",
            "idtoken",
            "bearertoken",
        ],
        Vec::<String>::new(),
    );
    // The global cost override also exempts credentials such as cost_api_token.
    classifier.non_sensitive_overrides.remove("cost");
    classifier
}

fn public_field(name: &str) -> bool {
    matches!(
        name,
        "authorization_uri"
            | "authorization_url"
            | "authorization_endpoint"
            | "token_count"
            | "token_cost"
            | "cost_per_token"
            | "input_dbu_cost_per_token"
            | "output_dbu_cost_per_token"
            | "actual_token_cost"
            | "input_token_cost"
            | "output_token_cost"
            | "prompt_token_cost"
            | "completion_token_cost"
            | "total_token_cost"
            // These catalog rates are absent from the narrower custom pricing list.
            | "input_cost_per_audio_token_priority"
            | "input_cost_per_token_above_32k_tokens"
            | "input_cost_per_token_above_256k_tokens"
            | "output_cost_per_token_above_32k_tokens"
            | "output_cost_per_token_above_256k_tokens"
            | "cache_read_input_token_cost_above_32k_tokens"
            | "cache_read_input_token_cost_above_128k_tokens"
            | "cache_read_input_token_cost_above_256k_tokens"
            | "cache_creation_input_token_cost_above_32k_tokens"
            | "cache_creation_input_token_cost_above_128k_tokens"
            | "cache_creation_input_token_cost_above_256k_tokens"
            | "cache_creation_input_token_cost_above_1hr_above_200k_tokens"
    ) || (name.contains("cost") && CUSTOM_PRICING_FIELDS.contains(&name))
}

pub(super) fn sensitive(name: &str, classifier: &SensitiveDataMasker) -> bool {
    let clean = name.replace(['\t', '\r', '\n'], "");
    let decoded = percent_decode_str(&clean).decode_utf8_lossy();
    // Challenge attributes are case-insensitive. Splitting capitals first would break AUTHORIZATION_URI.
    let lower = decoded.to_ascii_lowercase().replace('-', "_");
    if public_field(&lower) {
        return false;
    }
    let normalized = camel_to_snake(&decoded).replace('-', "_");
    if public_field(&normalized) {
        return false;
    }
    if let Some(prefix) = normalized
        .strip_suffix("_token_count")
        .or_else(|| lower.strip_suffix("_token_count"))
    {
        return classifier.is_sensitive_key(prefix, &[]);
    }
    classifier.is_sensitive_key(&lower, &[]) || classifier.is_sensitive_key(&normalized, &[])
}
