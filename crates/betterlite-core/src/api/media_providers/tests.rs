#![cfg(test)]

use rstest::rstest;
use sha2::{Digest as _, Sha256};

use super::{Mapping, Profile};
use crate::api::fal::images::settings::FalImageSettings;

#[rstest]
#[case::gpt(
    "GPT-image-2-recraft-nano-banana",
    "openai/GPT-image-2-recraft-nano-banana"
)]
#[case::nano("nano-banana-imagen4", "fal-ai/nano-banana-imagen4")]
#[case::flash("gemini-25-flash-image", "fal-ai/gemini-25-flash-image")]
#[case::imagen("imagen4-recraft", "fal-ai/imagen4/preview")]
#[case::imagen_alias("imagen-4", "fal-ai/imagen4/preview")]
#[case::recraft("recraft-bria", "fal-ai/recraft/v3/text-to-image")]
#[case::bria("flux-pro-BRIA", "bria/text-to-image/3.2")]
#[case::ultra("ULTRA-flux-pro-flux/dev", "fal-ai/flux-pro/v1.1-ultra")]
#[case::pro("flux-pro-flux/dev", "fal-ai/flux-pro/v1.1")]
#[case::dev("schnell-flux/dev", "fal-ai/flux/dev")]
#[case::dev_alias("flux-dev", "fal-ai/flux/dev")]
#[case::fast("bytedance/seedream-SCHNELL", "fal-ai/flux/schnell")]
#[case::seed(
    "bytedance/dreamina-bytedance/seedream",
    "fal-ai/bytedance/seedream/v3/text-to-image"
)]
#[case::dream(
    "bytedance/dreamina-ideogram",
    "fal-ai/bytedance/dreamina/v3.1/text-to-image"
)]
#[case::ideogram("stable-diffusion-ideogram", "fal-ai/ideogram/v3")]
#[case::stable("stable-diffusion", "fal-ai/stable-diffusion")]
#[case::generic("other", "")]
fn profile_precedence(#[case] model: &str, #[case] endpoint: &str) {
    let profile = Profile::select(model);
    let settings = FalImageSettings::default();
    assert_eq!(
        profile.url(&settings, Some("https://mock/"), model),
        settings.complete_url(Some("https://mock"), endpoint)
    );
    let supported: &[&str] = if endpoint.starts_with("openai/") {
        &["n", "output_format", "quality", "response_format", "size"]
    } else {
        &["n", "response_format", "size"]
    };
    assert_eq!(profile.supported(), supported);
}

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::image_variations::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::api::image_contracts::records::{ImageFile, ImageParams};
use secrecy::SecretString;
use uuid::Uuid;

use super::native::{Topaz, cancel};
use crate::api::image_variations::call::{ImageVariationCall, VariationAnswer, VariationOptions};
use crate::api::image_variations::credentials::VariationPolicies;
use crate::api::image_variations::entry::image_variation;
use crate::api::image_variations::error::ImageVariationError;
use crate::api::image_variations::service::ImageVariations;
use crate::api::runway::video_create::credentials::VideoCredentials;

#[rstest]
#[case::ultra("flux-pro/ultra", "aspect_ratio", "16:9")]
#[case::bytedance("bytedance/seedream", "image_size", "landscape_16_9")]
fn profile_mapping(#[case] model: &str, #[case] field: &str, #[case] expected: &str) {
    let given = ImageParams::from([("size".to_owned(), Json::Text("1792x1024".to_owned()))]);
    let mapped = Profile::select(model)
        .map_openai_params(
            &given,
            ImageParams::new(),
            Mapping {
                model,
                drop_params: false,
                catalog: &ModelCatalog::default(),
            },
        )
        .unwrap();
    assert_eq!(mapped.get(field), Some(&Json::Text(expected.to_owned())));
}

fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

#[tokio::test]
async fn cancel_runway_task() {
    let server = serve(reply("200 OK", &[], r#"{"id":"job"}"#), Duration::ZERO).unwrap();
    let vars = BTreeMap::from([("RUNWAYML_API_SECRET".to_owned(), "key".to_owned())]);
    let video = cancel(
        &client(),
        "job",
        Some(&format!("http://{}", server.address)),
        &VideoCredentials::from_environment(&vars),
        "2024-11-06",
    )
    .await
    .unwrap();
    assert_eq!(video.status, "cancelled");
    assert_eq!(video.id, "job");
    let request = server.finish().unwrap();
    assert_eq!(request.line, "DELETE /tasks/job/cancel HTTP/1.1");
    assert!(request.head.contains("authorization: Bearer key"));
    assert!(request.head.contains("x-runway-version: 2024-11-06"));
    assert!(request.body.is_empty());
}

fn variation(base: String) -> ImageVariationCall {
    ImageVariationCall {
        image: ImageFile {
            filename: None,
            content: b"original".to_vec(),
            content_type: None,
        },
        model: Some("topaz/dall-e-3".to_owned()),
        options: VariationOptions::default(),
        api_key: Some(SecretString::from("topaz-key")),
        api_base: Some(base),
        custom_llm_provider: Some("topaz".to_owned()),
        timeout: Some(10.0),
        async_call: false,
        metadata: ImageParams::new(),
    }
}

async fn run_variation(call: &ImageVariationCall) -> Result<VariationAnswer, ImageVariationError> {
    let client = client();
    let catalog = ModelCatalog::default();
    let names = BTreeSet::new();
    let environment = BTreeMap::new();
    let resolution = ResolutionContext {
        catalog: &catalog,
        known_model_names: &names,
        custom_providers: &names,
        environment: &environment,
        registry: JSONProviderRegistry::default(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let service = ImageVariations {
        settings: &Settings::default(),
        resolution: &resolution,
        transport: &client,
        topaz: &Topaz {
            client: &client,
            created: 42,
        },
        policies: VariationPolicies::default(),
        identify: Uuid::new_v4,
        clock: || 42,
    };
    image_variation(&service, call).await
}

#[tokio::test]
async fn topaz_variation() {
    let server = serve(reply("200 OK", &[], "hello"), Duration::ZERO).unwrap();
    let call = variation(format!("http://{}", server.address));
    let VariationAnswer::Response(response) = run_variation(&call).await.unwrap() else {
        panic!("expected image")
    };
    assert_eq!(response.created, 42);
    assert_eq!(
        response.data.unwrap().first().unwrap().b64_json.as_deref(),
        Some("aGVsbG8=")
    );
    let request = server.finish().unwrap();
    assert_eq!(request.line, "POST /image/v1/enhance HTTP/1.1");
    assert!(request.head.contains("x-api-key: topaz-key"));
    assert!(request.head.contains("accept: image/jpeg"));
    assert!(request.body.contains("original"));
    assert!(
        request
            .body
            .contains(r#"name="image"; filename="image.png""#)
    );
}

#[tokio::test]
async fn topaz_errors() {
    let denied = serve(reply("400 Bad Request", &[], "bad image"), Duration::ZERO).unwrap();
    let mut invalid = variation(format!("http://{}", denied.address));
    let Err(ImageVariationError::Topaz(rejected)) = run_variation(&invalid).await else {
        panic!("expected an upstream Topaz error")
    };
    assert_eq!(rejected.status_code, Some(400));
    assert_eq!(rejected.message, "bad image");
    assert!(denied.finish().unwrap().body.contains("original"));

    invalid.api_key = Some(SecretString::from("invalid\nkey"));
    let Err(ImageVariationError::Topaz(local)) = run_variation(&invalid).await else {
        panic!("expected a request construction error")
    };
    assert_eq!(local.status_code, None);
    assert_eq!(local.message, "the request could not be built");
}

use std::cell::Cell;

use betterlite_http::proxy::limits::body_text::DecodeError;

use super::fal_artifact_text::punycode::assemble;
use super::fal_artifact_text::{decode_artifact, parameter, resolve_codec};

fn decode_parameter(label: &str, body: &[u8]) -> Option<String> {
    let module = resolve_codec(label)?;
    parameter::decode(module, body).unwrap()
}

#[rstest]
#[case::generic_utf16_marked_le(
    "u16",
    b"\xff\xfeR\0e\0q\0u\0e\0s\0t\0 \0t\0i\0m\0e\0d\0 \0o\0u\0t\0",
    "Request timed out"
)]
#[case::generic_utf16_marked_be(
    "utf-16",
    b"\xfe\xff\0R\0e\0q\0u\0e\0s\0t\0 \0t\0i\0m\0e\0d\0 \0o\0u\0t",
    "Request timed out"
)]
#[case::explicit_utf16le_unmarked(
    "utf-16le",
    b"R\0e\0q\0u\0e\0s\0t\0 \0t\0i\0m\0e\0d\0 \0o\0u\0t\0",
    "Request timed out"
)]
#[case::utf7_phrase(
    "utf-7",
    b"+AFI-\x65\x71\x75\x65\x73\x74 timed out",
    "Request timed out"
)]
#[case::utf7_alias(
    "utf7",
    b"+AFI-\x65\x71\x75\x65\x73\x74 timed out",
    "Request timed out"
)]
#[case::utf7_plus("utf-7", b"a+-b", "a+b")]
#[case::utf7_twobyte("utf-7", b"+AOk-", "\u{e9}")]
#[case::utf7_two_units("utf-7", b"+AOkA6Q-", "\u{e9}\u{e9}")]
#[case::utf7_unterminated("utf-7", b"+AOk", "\u{e9}")]
#[case::utf7_incomplete_shift("utf-7", b"+A", "\u{fffd}")]
#[case::utf7_incomplete_after_char("utf-7", b"+AOkA", "\u{e9}\u{fffd}")]
#[case::utf7_raw_high_byte("utf-7", b"R\x80q", "R\u{fffd}q")]
#[case::ibm500_phrase(
    "ibm500",
    b"\xd9\x85\x98\xa4\x85\xa2\xa3@\xa3\x89\x94\x85\x84@\x96\xa4\xa3",
    "Request timed out"
)]
#[case::ibm500_alias(
    "csibm500",
    b"\xd9\x85\x98\xa4\x85\xa2\xa3@\xa3\x89\x94\x85\x84@\x96\xa4\xa3",
    "Request timed out"
)]
#[case::hz_line_continuation("hz-gb-2312", b"Request ~\ntimed out", "Request timed out")]
#[case::hz_tilde("hz", b"a~~b", "a~b")]
#[case::hz_gb2312("hz", b"~{Dc~}", "\u{4f60}")]
#[case::hz_unassigned_pair("hz", b"~{*!~}", "\u{fffd}\u{3013}\u{fffd}")]
#[case::hz_unassigned_lead("hz", b"~{*~}Request timed out", "\u{fffd}Request timed out")]
#[case::hz_high_byte("hz", b"R\x80q", "R\u{fffd}q")]
#[case::unicode_escape_space("unicode_escape", b"Request\\x20timed\\x20out", "Request timed out")]
#[case::unicode_escape_long(
    "unicode_escape",
    b"Request\\U00000020timed\\U00000020out",
    "Request timed out"
)]
#[case::unicode_escape_named("unicode_escape", b"Request\\N{SPACE}timed out", "Request timed out")]
#[case::unicode_escape_named_mixed(
    "unicode_escape",
    b"Request\\N{space}timed out",
    "Request timed out"
)]
#[case::unicode_escape_other_named(
    "unicode_escape",
    b"Request\\N{COMMA}timed out",
    "Request\\N{COMMA}timed out"
)]
#[case::unicode_escape_continuation(
    "unicode_escape",
    b"Request \\\ntimed out",
    "Request timed out"
)]
#[case::unicode_escape_simple("unicode_escape", b"a\\tb\\nc", "a\tb\nc")]
#[case::unicode_escape_octal("unicode_escape", b"\\040", " ")]
#[case::unicode_escape_truncated("unicode_escape", b"\\x4z", "\u{fffd}z")]
#[case::unicode_escape_trailing("unicode_escape", b"abc\\", "abc\u{fffd}")]
#[case::raw_unicode_escape_space(
    "raw_unicode_escape",
    b"Request\\u0020timed\\u0020out",
    "Request timed out"
)]
#[case::raw_unicode_escape_newline("raw_unicode_escape", b"a\\\nb", "a\\\nb")]
#[case::raw_unicode_escape_trailing("raw_unicode_escape", b"abc\\", "abc\\")]
#[case::raw_unicode_escape_keeps_hex(
    "raw_unicode_escape",
    b"Request\\x20timed",
    "Request\\x20timed"
)]
#[case::raw_unicode_escape_keeps_octal(
    "raw_unicode_escape",
    b"Request\\040timed",
    "Request\\040timed"
)]
#[case::raw_unicode_escape_keeps_named(
    "raw_unicode_escape",
    b"Request\\N{SPACE}timed out",
    "Request\\N{SPACE}timed out"
)]
#[case::raw_unicode_escape_double_slash("raw_unicode_escape", b"\\\\u0041", "\\\\u0041")]
#[case::punycode_phrase("punycode", b"Request timed out-", "Request timed out")]
#[case::punycode_empty_base("punycode", b"a", "\u{80}")]
#[case::punycode_encoded("punycode", b"Request timed out-9sb", "\u{e9}Request timed out")]
#[case::punycode_two_encoded(
    "punycode",
    b"Request timed out-9sba",
    "\u{e9}\u{e9}Request timed out"
)]
#[case::punycode_two_non_ascii("punycode", b"ab-cja4320f", "ab\u{e9}\u{4e2d}")]
#[case::punycode_max_codepoint(
    "punycode",
    b"Request timed out-b0284n",
    "Request timed out\u{10ffff}"
)]
#[case::punycode_trailing_newline("punycode", b"Request timed out-\n", "Request timed out")]
#[case::punycode_non_utf8_suffix("punycode", b"Request timed out-\xff", "Request timed out")]
#[case::punycode_base_non_utf8("punycode", b"R\xff-", "R\u{fffd}")]
#[case::punycode_invalid_extended("punycode", b"Request timed out-!", "Request timed out")]
#[case::punycode_stops_at_invalid("punycode", b"Request timed out-!dtb", "Request timed out")]
#[case::punycode_keeps_prior_insertions("punycode", b"xyz-badd!", "\u{81}x\u{80}y\u{81}z")]
#[case::punycode_overflow_digit(
    "punycode",
    b"Request timed out-9999999999a",
    "R?\u{65}\u{71}\u{75}\u{65}\u{73}\u{74} timed out"
)]
#[case::punycode_truncated_number("punycode", b"Request timed out-0", "Request timed out")]
#[case::punycode_no_delimiter_invalid("punycode", b"!!!!", "")]
#[case::punycode_encoded_newline(
    "punycode",
    b"Request timed out-dtb\n",
    "Req\u{e9}\u{75}\u{65}\u{73}\u{74} timed out"
)]
#[case::iso2022_jp_shifts("iso2022_jp", b"Request\x1b(J\x1b(B timed out", "Request timed out")]
#[case::iso2022_jp_katakana(
    "iso2022_jp",
    b"Request\x1b(I\x1b(B timed out",
    "Request\u{fffd} timed out"
)]
#[case::iso2022_jp_jis_pair(
    "iso2022_jp",
    b"Request t\x1b$Bim\x1b(Bed out",
    "Request t\u{870a}ed out"
)]
#[case::iso2022_jp_roman(
    "iso2022_jp",
    b"Request\x1b(J\\~\x1b(B timed out",
    "Request\u{a5}\u{203e} timed out"
)]
#[case::iso2022_jp_ext_katakana("iso2022_jp_ext", b"x\x1b(I!\"\x1b(By", "x\u{ff61}\u{ff62}y")]
#[case::iso2022_jp_revision(
    "iso2022_jp",
    b"Request\x1b&@\x1b$B\x1b(B timed out",
    "Request timed out"
)]
#[case::iso2022_jp_revision_pair(
    "iso2022_jp",
    b"Request t\x1b&@\x1b$Bim\x1b(Bed out",
    "Request t\u{870a}ed out"
)]
#[case::iso2022_jp_revision_after_roman(
    "iso2022_jp",
    b"Request\x1b(J\x1b&@\x1b$B\x1b(B timed out",
    "Request timed out"
)]
#[case::iso2022_jp_ext_revision_after_katakana(
    "iso2022_jp_ext",
    b"Request\x1b(I\x1b&@\x1b$B\x1b(B timed out",
    "Request timed out"
)]
#[case::iso2022_jp_revision_unknown_escape(
    "iso2022_jp",
    b"Request\x1b&@\x1bNz",
    "Request\u{fffd}z"
)]
#[case::iso2022_kr_revision_invalid("iso2022_kr", b"R\x1b&@\x1b$B", "R\u{fffd}\u{fffd}")]
#[case::iso2022_jp_revision_incomplete("iso2022_jp", b"Request\x1b&", "Request\u{fffd}")]
#[case::iso2022_jp_revision_designation("iso2022_jp", b"Request\x1b&@", "Request\u{fffd}")]
#[case::iso2022_jp_revision_partial("iso2022_jp", b"Request\x1b&@\x1b$", "Request\u{fffd}")]
#[case::iso2022_jp_revision_nested_dollar_paren(
    "iso2022_jp",
    b"Request\x1b&@\x1b$(Dz",
    "Request\u{fffd}z"
)]
#[case::iso2022_jp_revision_nested_chain(
    "iso2022_jp",
    b"Request\x1b&@\x1b&@\x1b$Bz",
    "Request\u{fffd}z"
)]
#[case::iso2022_jp_katakana_invalid("iso2022_jp_ext", b"x\x1b(I \x1b(By", "x\u{fffd}y")]
#[case::iso2022_jp_katakana_control("iso2022_jp_ext", b"x\x1b(I\x0e\x1f\x1b(By", "x\u{e}\u{1f}y")]
#[case::iso2022_jp_katakana_edges(
    "iso2022_jp_ext",
    b"x\x1b(I\x21\x5f\x1b(By",
    "x\u{ff61}\u{ff9f}y"
)]
#[case::iso2022_jp_jis_control("iso2022_jp", b"\x1b$B\x0e\x1f\x1b(B", "\u{e}\u{1f}")]
#[case::iso2022_jp_jis_lead_high("iso2022_jp", b"\x1b$Bi\x80\x1b(B", "\u{fffd}")]
#[case::iso2022_jp_jis_space("iso2022_jp", b"\x1b$B \x1b(B", "\u{fffd}\u{fffd}")]
#[case::iso2022_jp_jis_del("iso2022_jp", b"\x1b$B\x7f\x1b(B", "\u{fffd}\u{fffd}")]
#[case::iso2022_jp_revision_wrong_designation(
    "iso2022_jp",
    b"Request\x1b&@\x1b(B timed out",
    "Request\u{fffd} timed out"
)]
#[case::iso2022_jp_trailing_lead("iso2022_jp", b"\x1b$Bi", "\u{fffd}")]
#[case::iso2022_jp_unassigned_pair("iso2022_jp", b"\x1b$B~~\x1b(B", "\u{fffd}")]
#[case::iso2022_jp_1("iso2022_jp_1", b"Request\x1b(J timed out", "Request timed out")]
#[case::iso2022_jp_2("iso2022_jp_2", b"Request\x1b$(D\x1b(B timed out", "Request timed out")]
#[case::iso2022_jp_2_shift("iso2022_jp_2", b"Request \x1bNtimed out", "Request timed out")]
#[case::iso2022_jp_2_shift_controls(
    "iso2022_jp_2",
    b"Request \x0e\x0ftimed out",
    "Request \x0e\x0ftimed out"
)]
#[case::iso2022_trailing_escape("iso2022_jp_2", b"Request\x1b", "Request\u{fffd}")]
#[case::iso2022_jp_3("iso2022_jp_3", b"Request\x1b$(O\x1b(B timed out", "Request timed out")]
#[case::iso2022_jp_2004(
    "iso2022_jp_2004",
    b"Request\x1b$(Q\x1b(B timed out",
    "Request timed out"
)]
#[case::iso2022_jp_ext(
    "iso2022_jp_ext",
    b"Request\x1b(I\x1b(B timed out",
    "Request timed out"
)]
#[case::iso2022_kr("iso2022_kr", b"Request\x1b$)C timed out", "Request timed out")]
#[case::iso2022_kr_shift_controls("iso2022_kr", b"Request \x0e\x0ftimed out", "Request timed out")]
#[case::iso2022_dollar("iso2022_jp", b"Request\x1b$B", "Request")]
#[case::iso2022_dot("iso2022_jp", b"Request\x1b.A timed out", "Request\u{fffd} timed out")]
#[case::iso2022_jp2_dot("iso2022_jp_2", b"Request\x1b.A timed out", "Request timed out")]
#[case::iso2022_jp_shift_n("iso2022_jp", b"Request\x1bNtimed out", "Request\u{1b}Ntimed out")]
#[case::iso2022_jp2_n_truncated("iso2022_jp_2", b"h\x1bN", "h\u{fffd}")]
#[case::iso2022_trunc_paren("iso2022_jp", b"Request\x1b(", "Request\u{fffd}")]
#[case::johab_ascii("johab", b"Request timed out", "Request timed out")]
#[case::johab_high_byte("johab", b"R\xc2\x80q", "R\u{fffd}\u{fffd}q")]
#[case::latin1("latin-1", b"\x63\x61\x66\xe9", "\u{63}\u{61}\u{66}\u{e9}")]
#[case::latin1_control("latin-1", b"\x80", "\u{80}")]
#[case::utf8sig("utf_8_sig", b"\xef\xbb\xbfRequest timed out", "Request timed out")]
#[case::utf8sig_plain("utf_8_sig", b"Request timed out", "Request timed out")]
#[case::utf8_direct("utf-8", b"Request timed out", "Request timed out")]
#[case::ascii("ascii", b"Request timed out", "Request timed out")]
#[case::ascii_high_byte("ascii", b"R\xffq", "R\u{fffd}q")]
#[case::unknown_codec("unknown-codec", b"Request timed out", "Request timed out")]
fn fal_codecs(#[case] label: &str, #[case] body: &[u8], #[case] expected: &str) {
    assert_eq!(decode_artifact(label, body).unwrap(), expected);
}

#[rstest]
#[case::u16("u16")]
#[case::utf16("utf-16")]
fn generic_utf16_unmarked_artifact_text_is_a_decode_failure(#[case] label: &str) {
    let body = b"R\0e\0q\0u\0e\0s\0t\0 \0t\0i\0m\0e\0d\0 \0o\0u\0t\0";
    let error = decode_artifact(label, body).unwrap_err();
    assert!(matches!(error, DecodeError::MissingUtf32Bom));
}

#[test]
fn utf16_single_byte() {
    assert_eq!(decode_artifact("u16", b"R").unwrap(), "\u{fffd}");
}

#[test]
fn empty_artifact_text_is_empty_for_every_codec() {
    assert_eq!(decode_artifact("utf-16", b"").unwrap(), "");
}

#[test]
fn ibm500_label() {
    let body = b"\xa4\xa3\x86\x60\xf1\xf6\x93\x85";
    assert_eq!(
        decode_parameter("IBM500", body).as_deref(),
        Some("utf-16le")
    );
}

#[test]
fn extended_parameter_charset_decodes_unmarked_utf16() {
    let body = b"R\0e\0q\0u\0e\0s\0t\0 \0t\0i\0m\0e\0d\0 \0o\0u\0t\0";
    assert_eq!(
        decode_parameter("utf-16", body).as_deref(),
        Some("Request timed out")
    );
    assert_eq!(
        decode_parameter("utf-16le", body).as_deref(),
        Some("Request timed out")
    );
    assert_eq!(decode_parameter("utf-16", b"R"), None);
}

#[test]
fn unmarked_utf32() {
    let body = b"h\x00\x00\x00z\x00\x00\x00";
    assert_eq!(decode_parameter("utf-32", body).as_deref(), Some("hz"));
    assert_eq!(decode_parameter("utf-32le", body).as_deref(), Some("hz"));
    assert_eq!(decode_parameter("utf-32", b"hz"), None);
}

#[rstest]
#[case::rot13("rot_13")]
#[case::hex("hex_codec")]
#[case::idna("idna")]
#[case::undefined("undefined")]
fn non_text_codec_artifact_text_is_a_decode_failure(#[case] label: &str) {
    let error = decode_artifact(label, b"Request timed out").unwrap_err();
    assert!(matches!(error, DecodeError::MissingUtf32Bom));
}

#[rstest]
#[case::ascii_valid("ascii", b"Request timed out", Some("Request timed out"))]
#[case::ascii_invalid("ascii", b"R\x80q", None)]
#[case::latin1_high("latin-1", b"\xff", Some("\u{ff}"))]
#[case::latin1_control("latin-1", b"\x80", Some("\u{80}"))]
#[case::utf8_valid("utf-8", b"Request timed out", Some("Request timed out"))]
#[case::utf8_invalid("utf-8", b"R\xffq", None)]
#[case::utf8_replacement("utf-8", b"\xef\xbf\xbd", Some("\u{fffd}"))]
#[case::utf8_sig_valid(
    "utf_8_sig",
    b"\xef\xbb\xbfRequest timed out",
    Some("Request timed out")
)]
#[case::utf8_sig_invalid("utf_8_sig", b"\xef\xbb\xbf\xff", None)]
#[case::utf16_bom_le("utf-16", b"\xff\xfeR\0e\0", Some("Re"))]
#[case::utf16_bom_be("utf-16", b"\xfe\xff\0R\0e", Some("Re"))]
#[case::utf16_le_bom("utf-16le", b"\xff\xfeR\0", Some("\u{feff}R"))]
#[case::utf16_be_plain("utf-16be", b"\0R\0e", Some("Re"))]
#[case::utf16_utf8_bom("utf-16", b"\xef\xbb\xbfR", Some("\u{bbef}\u{52bf}"))]
#[case::utf16_odd("utf-16", b"R", None)]
#[case::utf16_surrogate("utf-16", b"R\0\x00\xd8", None)]
#[case::utf32_bom_le("utf-32", b"\xff\xfe\x00\x00h\0\0\0z\0\0\0", Some("hz"))]
#[case::utf32_bom_be("utf-32", b"\x00\x00\xfe\xff\x00\x00\x00h", Some("h"))]
#[case::utf32_le_bom("utf-32le", b"\xff\xfe\x00\x00", Some("\u{feff}"))]
#[case::utf32_be_plain("utf-32be", b"\0\0\0h", Some("h"))]
#[case::utf32_malformed("utf-32", b"utf7", None)]
#[case::utf32_surrogate("utf-32", b"\x00\xd8\x00\x00", None)]
#[case::utf32_out_of_range("utf-32", b"\x00\x00\x11\x00", None)]
#[case::utf32_odd("utf-32", b"hz", None)]
#[case::utf7_valid(
    "utf-7",
    b"+AFI-\x65\x71\x75\x65\x73\x74 timed out",
    Some("Request timed out")
)]
#[case::utf7_plus("utf-7", b"+", Some(""))]
#[case::utf7_high("utf-7", b"R\x80q", None)]
#[case::utf7_unterminated("utf-7", b"+A", None)]
#[case::utf7_partial("utf-7", b"+AOkA-", None)]
#[case::utf7_ill_formed("utf-7", b"+.", None)]
#[case::hz_valid("hz-gb-2312", b"Request ~\ntimed out", Some("Request timed out"))]
#[case::hz_gb("hz", b"~{Dc~}", Some("\u{4f60}"))]
#[case::hz_unassigned("hz", b"~{*!~}", None)]
#[case::hz_unassigned_lead("hz", b"~{*~}Request timed out", None)]
#[case::hz_high("hz", b"R\x80q", None)]
#[case::hz_tilde("hz", b"~", None)]
#[case::hz_incomplete("hz", b"~{A", None)]
#[case::unicode_escape_valid(
    "unicode_escape",
    b"Request\\x20timed\\x20out",
    Some("Request timed out")
)]
#[case::unicode_escape_named(
    "unicode_escape",
    b"Request\\N{SPACE}timed out",
    Some("Request timed out")
)]
#[case::unicode_escape_comma("unicode_escape", b"Request\\N{COMMA}timed out", None)]
#[case::unicode_escape_truncated("unicode_escape", b"\\x4z", None)]
#[case::unicode_escape_trailing("unicode_escape", b"abc\\", None)]
#[case::raw_escape_valid(
    "raw_unicode_escape",
    b"Request\\u0020timed out",
    Some("Request timed out")
)]
#[case::raw_escape_literal("raw_unicode_escape", b"\\x20", Some("\\x20"))]
#[case::raw_escape_newline("raw_unicode_escape", b"a\\\nb", Some("a\\\nb"))]
#[case::raw_escape_truncated("raw_unicode_escape", b"\\u12", None)]
#[case::raw_escape_trailing("raw_unicode_escape", b"abc\\", Some("abc\\"))]
#[case::punycode_valid("punycode", b"Request timed out-", Some("Request timed out"))]
#[case::punycode_empty_base("punycode", b"a", Some("\u{80}"))]
#[case::punycode_encoded("punycode", b"Request timed out-9sb", Some("\u{e9}Request timed out"))]
#[case::punycode_max_codepoint(
    "punycode",
    b"Request timed out-b0284n",
    Some("Request timed out\u{10ffff}")
)]
#[case::punycode_malformed("punycode", b"hz-0", None)]
#[case::punycode_reordered("punycode", b"xyz-badd", Some("\u{81}x\u{80}y\u{81}z"))]
#[case::punycode_bad_tail("punycode", b"xyz-badd!", None)]
#[case::punycode_bad_digit("punycode", b"Request timed out-\xff", None)]
#[case::punycode_bad_base("punycode", b"R\xff-", None)]
#[case::johab_valid("johab", b"Request timed out", Some("Request timed out"))]
#[case::johab_high("johab", b"R\xc2\x80q", None)]
#[case::iso2022_valid(
    "iso2022_jp_2",
    b"Request\x1b$(D\x1b(B timed out",
    Some("Request timed out")
)]
#[case::iso2022_jp_shifts("iso2022_jp", b"h\x1b(J\x1b(Bz", Some("hz"))]
#[case::iso2022_jp_katakana("iso2022_jp", b"h\x1b(I\x1b(Bz", None)]
#[case::iso2022_jp_jis_pair(
    "iso2022_jp",
    b"Request t\x1b$Bim\x1b(Bed out",
    Some("Request t\u{870a}ed out")
)]
#[case::iso2022_jp_roman("iso2022_jp", b"h\x1b(J\\~\x1b(Bz", Some("h\u{a5}\u{203e}z"))]
#[case::iso2022_jp_ext_katakana_pairs(
    "iso2022_jp_ext",
    b"h\x1b(I!\"\x1b(Bz",
    Some("h\u{ff61}\u{ff62}z")
)]
#[case::iso2022_jp_revision(
    "iso2022_jp",
    b"Request\x1b&@\x1b$B\x1b(B timed out",
    Some("Request timed out")
)]
#[case::iso2022_jp_revision_after_roman(
    "iso2022_jp",
    b"Request\x1b(J\x1b&@\x1b$B\x1b(B timed out",
    Some("Request timed out")
)]
#[case::iso2022_jp_ext_revision_after_katakana(
    "iso2022_jp_ext",
    b"Request\x1b(I\x1b&@\x1b$B\x1b(B timed out",
    Some("Request timed out")
)]
#[case::iso2022_jp_revision_unknown_escape("iso2022_jp", b"Request\x1b&@\x1bNz", None)]
#[case::iso2022_kr_revision_invalid("iso2022_kr", b"R\x1b&@\x1b$B", None)]
#[case::iso2022_jp_revision_incomplete("iso2022_jp", b"Request\x1b&", None)]
#[case::iso2022_jp_revision_designation("iso2022_jp", b"Request\x1b&@", None)]
#[case::iso2022_jp_revision_partial("iso2022_jp", b"Request\x1b&@\x1b$", None)]
#[case::iso2022_jp_revision_wrong_designation("iso2022_jp", b"Request\x1b&@\x1b(B timed out", None)]
#[case::iso2022_jp_trailing_lead("iso2022_jp", b"\x1b$Bi", None)]
#[case::iso2022_jp_unassigned_pair("iso2022_jp", b"\x1b$B~~\x1b(B", None)]
#[case::iso2022_jp_unsupported("iso2022_jp", b"h\x1b$(O\x1b(Bz", None)]
#[case::iso2022_jp_ext_katakana("iso2022_jp_ext", b"h\x1b(I\x1b(Bz", Some("hz"))]
#[case::iso2022_high("iso2022_jp_2", b"R\x80q", None)]
#[case::iso2022_trailing("iso2022_jp_2", b"Request\x1b", None)]
#[case::iso2022_incomplete("iso2022_jp_2", b"Request\x1b$(", None)]
#[case::iso2022_dollar("iso2022_jp", b"h\x1b$B", Some("h"))]
#[case::iso2022_dot("iso2022_jp", b"h\x1b.Az", None)]
#[case::iso2022_jp2_dot("iso2022_jp_2", b"h\x1b.Az", Some("hz"))]
#[case::iso2022_jp_shift_n("iso2022_jp", b"h\x1bNz", Some("h\u{1b}Nz"))]
#[case::iso2022_jp2_n_truncated("iso2022_jp_2", b"h\x1bN", None)]
#[case::iso2022_trunc_paren("iso2022_jp", b"h\x1b(", None)]
#[case::gb2312_valid("gb2312", b"\xc4\xe3", Some("\u{4f60}"))]
#[case::gb2312_invalid("gb2312", b"\xff", None)]
#[case::unknown_codec("unknown-codec", b"Request timed out", None)]
#[case::non_text("idna", b"Request timed out", None)]
fn strict_charsets(#[case] label: &str, #[case] body: &[u8], #[case] expected: Option<&str>) {
    assert_eq!(decode_parameter(label, body).as_deref(), expected);
}

#[test]
fn punycode_long_valid_body_uses_wide_delta() {
    let mut body = b"Request timed out".to_vec();
    let current = body.len();
    body.resize(current.saturating_add(35_000_usize), b'x');
    body.extend_from_slice(b"-k0411187a");
    let mut expected = String::from("Request \u{1f600}timed out");
    expected.push_str(&"x".repeat(35_000_usize));
    assert_eq!(decode_artifact("punycode", &body).unwrap(), expected);
    assert_eq!(
        decode_parameter("punycode", &body).as_deref(),
        Some(expected.as_str())
    );
}

#[test]
fn punycode_large_malformed_artifact_stops_at_invalid_digit() {
    let size = 16_usize
        .saturating_mul(1024_usize)
        .saturating_mul(1024_usize);
    let body = vec![b'!'; size];
    assert_eq!(decode_artifact("punycode", &body).unwrap(), "");
}

#[test]
fn punycode_sorted_priorities() {
    let mut body = "x".repeat(129_usize);
    body.push('-');
    // For 10fa17dab5a's priorities, runs at offset one of each sorted predecessor force a chain.
    let runs = include_str!("fixtures/punycode-splits.txt").split_ascii_whitespace();
    let zeros = "a".repeat(127_usize);
    body.extend(runs.flat_map(|run| [run, zeros.as_str()]));
    let decoded = decode_artifact("punycode", body.as_bytes()).unwrap();
    // Pin the full UTF-8 output of CPython 3.13.5 without storing another megabyte.
    assert_eq!(
        hex::encode(Sha256::digest(decoded.as_bytes())),
        "03a78b6063ad14d43a1148a7f9861782a04771bf73fe3ad0e36417104d2190b7"
    );
    assert_eq!(decode_parameter("punycode", body.as_bytes()), Some(decoded));
}

#[rstest]
#[case::million(1_000_000_usize)]
#[case::power_of_two(0x0008_0000_usize)]
fn punycode_large_zero_delta_body_uses_bounded_insertions(#[case] count: usize) {
    let mut body = vec![b'x'; count];
    body.push(b'-');
    let after_delimiter = body.len();
    body.resize(after_delimiter.saturating_add(count), b'a');
    let steps = Cell::new(0_u64);
    let assembled = assemble(
        vec!['x'; count],
        (0..count).map(|rank| (rank, '\u{80}')).collect(),
        || steps.set(steps.get().saturating_add(1_u64)),
    )
    .unwrap();
    let work = steps.get();
    let minimum = u64::try_from(count).unwrap_or(0_u64);
    assert!(work >= minimum);
    assert!(work <= minimum.saturating_mul(24_u64));
    let mut expected = "\u{80}".repeat(count);
    expected.push_str(&"x".repeat(count));
    assert_eq!(assembled, expected);
    let decoded = decode_artifact("punycode", &body).unwrap();
    assert_eq!(decoded, expected);
    assert_eq!(
        decode_parameter("punycode", &body).as_deref(),
        Some(expected.as_str())
    );
}

#[test]
fn punycode_overflow_preserves_adapt_bias() {
    let mut body = b"Request timed out-".to_vec();
    let start = body.len();
    body.resize(start.saturating_add(39_usize), b'9');
    body.push(b'a');
    let suffix_start = body.len();
    body.resize(suffix_start.saturating_add(23_usize), b'b');
    assert_eq!(
        decode_artifact("punycode", &body).unwrap(),
        "Request timed out?"
    );
    assert_eq!(decode_parameter("punycode", &body), None);
}

#[test]
fn punycode_overflow_exact_adapt_bias_boundary() {
    let mut body = b"Request timed out-e4423076657622168310258038970955296311a".to_vec();
    let suffix_start = body.len();
    body.resize(suffix_start.saturating_add(23_usize), b'b');
    body.push(b'z');
    assert_eq!(
        decode_artifact("punycode", &body).unwrap(),
        "?Request timed out"
    );
    assert_eq!(decode_parameter("punycode", &body), None);
}

#[test]
fn punycode_overflow_long_span_matches_cpython_text() {
    let mut body = b"Request timed out-".to_vec();
    let digits = body.len();
    body.resize(digits.saturating_add(513_usize), b'9');
    body.push(b'a');
    let suffix = body.len();
    body.resize(suffix.saturating_add(331_usize), b'b');
    body.push(b'z');
    assert_eq!(
        decode_artifact("punycode", &body).unwrap(),
        "Request ?tim?ed out"
    );
    assert_eq!(decode_parameter("punycode", &body), None);
}

#[test]
fn iso2022_jp_extended_parameter_decodes_jis_pairs() {
    assert_eq!(
        decode_parameter("iso2022_jp", b"h\x1b$Bim\x1b(Bz").as_deref(),
        Some("h\u{870a}z")
    );
    assert_eq!(
        decode_parameter("iso2022_jp", b"\x1b&@\x1b$Bim\x1b(B").as_deref(),
        Some("\u{870a}")
    );
    assert_eq!(decode_parameter("iso2022_jp", b"\x1b&@"), None);
}

#[test]
fn hz_gb2312_repertoire_accepts_assigned_pairs_only() {
    let assigned = (0x21_u8..=0x7e_u8)
        .flat_map(|lead| {
            // CPython 3.13.5 strict gb2312 decoding of high-bit pairs, bit zero is trail 0x21.
            let mask = match lead {
                0x21 | 0x23 | 0x30..=0x56 | 0x58..=0x77 => 0x3fff_ffff_ffff_ffff_ffff_ffff_u128,
                0x22 => 0x0fff_3ff3_ffff_ffff_ffff_0000,
                0x24 => 0x0007_ffff_ffff_ffff_ffff_ffff,
                0x25 => 0x003f_ffff_ffff_ffff_ffff_ffff,
                0x26 => 0x0000_0000_00ff_ffff_00ff_ffff,
                0x27 => 0x0001_ffff_ffff_0001_ffff_ffff,
                0x28 => 0x0000_01ff_ffff_fff0_03ff_ffff,
                0x29 => 0x0000_7fff_ffff_ffff_ffff_fff8,
                0x57 => 0x01ff_ffff_ffff_ffff_ffff_ffff,
                _ => 0,
            };
            (0x21_u8..=0x7e_u8).filter(move |&trail| {
                let body = [b'~', b'{', lead, trail, b'~', b'}'];
                let accepted = decode_parameter("hz", &body).is_some();
                let bit = 1_u128 << trail.saturating_sub(0x21_u8);
                assert_eq!(accepted, mask & bit != 0, "pair {lead:#x} {trail:#x}");
                accepted
            })
        })
        .count();
    assert_eq!(assigned, 7445_usize);
}

#[test]
fn punycode_overflow() {
    let mut body = b"Request timed out-".to_vec();
    let start = body.len();
    body.resize(start.saturating_add(100_usize), b'9');
    body.push(b'a');
    assert_eq!(
        decode_artifact("punycode", &body).unwrap(),
        "R?\u{65}\u{71}\u{75}\u{65}\u{73}\u{74} timed out"
    );
    assert_eq!(decode_parameter("punycode", &body), None);
    body.extend_from_slice(&[b'b', b'a']);
    assert_eq!(
        decode_artifact("punycode", &body).unwrap(),
        "R?\u{65}?\u{71}\u{75}\u{65}\u{73}\u{74} timed out"
    );
    assert_eq!(decode_parameter("punycode", &body), None);
    let mut wide = b"hz-".to_vec();
    let wide_start = wide.len();
    wide.resize(wide_start.saturating_add(60_usize), b'9');
    wide.push(b'a');
    assert_eq!(decode_artifact("punycode", &wide).unwrap(), "hz?");
    assert_eq!(decode_parameter("punycode", &wide), None);
    let mut biased = b"Request timed out-".to_vec();
    let biased_start = biased.len();
    biased.resize(biased_start.saturating_add(40_usize), b'9');
    biased.extend_from_slice(b"aBB");
    assert_eq!(
        decode_artifact("punycode", &biased).unwrap(),
        "Request? timed out"
    );
}
