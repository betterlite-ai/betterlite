use super::super::billable_event;
use super::{Counter, args, chat_usage, chat_view, lookup, prefetch_target};
use crate::cost::call_price::model_names::{ends_before_breakdown, normalized_usage};
use crate::cost::image_dispatch::policy::ImageResponseView;
use crate::cost::prepare::{DictionaryResponse, ResponseView, TypedResponse};
use crate::cost::realtime::RealtimeBilling;
use crate::cost::usage::{BillingUsage, ResponseKind};
use crate::routes::CallType;
use betterlite_models::cost_usage::transcription::{
    TranscriptionTokenDetails, TranscriptionTokens, TranscriptionUsage,
};
use betterlite_models::decisions::openai::DecisionUsage;
use betterlite_models::decisions::systemone::DecisionsUsage;
use betterlite_models::image_cost::ImageBilling;
use betterlite_models::usage_sum::Usage as SumUsage;

#[tokio::test]
async fn websocket_partitions_prefetch_the_request_model() {
    let record = RealtimeBilling {
        results: vec![
            billable_event("priority", "8", "2"),
            billable_event("flex", "3", "1"),
        ],
        usage: SumUsage::default(),
        service_tier: None,
    };
    let usage = chat_usage(11, 3);
    let response = ResponseView::Realtime {
        record: &record,
        usage: &usage,
    };
    let mut call = args(Some(&response));
    call.billing.call_type = Some(CallType::PrivateAresponsesWebsocket);
    call.billing.model = Some("openai/gpt-4o");
    call.billing.custom_llm_provider = None;
    let source = lookup();
    let target = prefetch_target(&source.load(), &call.billing, &Counter::default())
        .await
        .unwrap();
    assert_eq!(target.model, "gpt-4o");
    assert_eq!(target.provider.as_deref(), Some("openai"));
    assert_eq!(target.selected_model.as_deref(), Some("openai/gpt-4o"));
}

#[test]
fn response_usage_present_reads_each_response_shape() {
    let usage = chat_usage(10, 5);
    let absent = typed_usage(ResponseKind::Chat, BillingUsage::Absent);
    let null = ResponseView::Dictionary(DictionaryResponse {
        model: None,
        usage: BillingUsage::Null,
        service_tier: None,
    });
    let dictionary = ResponseView::Dictionary(DictionaryResponse {
        model: None,
        usage: BillingUsage::Chat(&usage),
        service_tier: None,
    });
    let chat = chat_view(&usage, None, None);
    let realtime_record = RealtimeBilling {
        results: Vec::new(),
        usage: SumUsage::default(),
        service_tier: None,
    };
    let realtime = ResponseView::Realtime {
        record: &realtime_record,
        usage: &usage,
    };
    assert!(normalized_usage(&args(Some(&absent))).is_none());
    assert!(normalized_usage(&args(Some(&null))).is_none());
    assert!(normalized_usage(&args(Some(&ResponseView::Other))).is_none());
    assert!(normalized_usage(&args(None)).is_none());
    assert!(normalized_usage(&args(Some(&dictionary))).is_some());
    assert!(normalized_usage(&args(Some(&chat))).is_some());
    assert!(normalized_usage(&args(Some(&realtime))).is_some());
}
#[test]
fn ends_before_breakdown_stops_protocol_and_video_calls() {
    let usage = chat_usage(10, 5);
    let chat = chat_view(&usage, None, None);
    let normal = args(Some(&chat));
    assert!(!ends_before_breakdown(&normal, CallType::Completion));
    assert!(ends_before_breakdown(&normal, CallType::SendMessage));
    assert!(ends_before_breakdown(&normal, CallType::AsendMessage));
    assert!(ends_before_breakdown(&normal, CallType::CallMcpTool));
    assert!(ends_before_breakdown(&normal, CallType::CreateVideo));
    assert!(ends_before_breakdown(&normal, CallType::AcreateVideo));
    assert!(ends_before_breakdown(&normal, CallType::VideoEdit));
    assert!(ends_before_breakdown(&normal, CallType::AvideoEdit));
    assert!(ends_before_breakdown(&normal, CallType::VideoRemix));
    assert!(ends_before_breakdown(&normal, CallType::AvideoRemix));
    assert!(ends_before_breakdown(&normal, CallType::Search));
    assert!(ends_before_breakdown(&normal, CallType::Asearch));
    assert!(ends_before_breakdown(&normal, CallType::VectorStoreSearch));
    assert!(ends_before_breakdown(&normal, CallType::AvectorStoreSearch));
}
#[test]
fn ends_before_breakdown_handles_realtime() {
    let usage = chat_usage(10, 5);
    let chat = chat_view(&usage, None, None);
    let realtime_record = RealtimeBilling {
        results: Vec::new(),
        usage: SumUsage::default(),
        service_tier: None,
    };
    let realtime = ResponseView::Realtime {
        record: &realtime_record,
        usage: &usage,
    };
    assert!(ends_before_breakdown(
        &args(Some(&realtime)),
        CallType::PrivateArealtime
    ));
    assert!(!ends_before_breakdown(
        &args(Some(&realtime)),
        CallType::Completion
    ));
    assert!(!ends_before_breakdown(
        &args(Some(&chat)),
        CallType::PrivateArealtime
    ));
}
#[test]
fn ends_before_breakdown_handles_images() {
    let usage = chat_usage(10, 5);
    let chat = chat_view(&usage, None, None);
    let image_billing = ImageBilling {
        image_count: 1,
        provider_specific_fields: Vec::new(),
        size: None,
        quality: None,
        usage: None,
    };
    let mut image_args = args(Some(&chat));
    image_args.charge.response.image.response = ImageResponseView::Image(&image_billing);
    assert!(ends_before_breakdown(
        &image_args,
        CallType::ImageGeneration
    ));
    assert!(!ends_before_breakdown(&image_args, CallType::Completion));
    image_args.charge.passthrough_image = true;
    assert!(ends_before_breakdown(&image_args, CallType::Completion));
    image_args.charge.response.image.response = ImageResponseView::Other;
    assert!(!ends_before_breakdown(
        &image_args,
        CallType::ImageGeneration
    ));
}
fn typed_usage(kind: ResponseKind, usage: BillingUsage<'_>) -> ResponseView<'_> {
    ResponseView::Typed(TypedResponse {
        kind,
        model: None,
        usage,
        service_tier: None,
        hidden_params: None,
    })
}
#[test]
fn response_usage_present_normalizes_transcription_usage() {
    let duration = TranscriptionUsage::Duration { seconds: 12.5_f64 };
    let tokens = TranscriptionUsage::Tokens(Box::new(TranscriptionTokens {
        input_tokens: 10,
        output_tokens: 5,
        total_tokens: 15,
        input_token_details: TranscriptionTokenDetails {
            audio_tokens: 10,
            text_tokens: 0,
        },
    }));
    let duration_view = typed_usage(
        ResponseKind::Transcription,
        BillingUsage::Transcription(&duration),
    );
    let tokens_view = typed_usage(
        ResponseKind::Transcription,
        BillingUsage::Transcription(&tokens),
    );
    let dictionary = ResponseView::Dictionary(DictionaryResponse {
        model: None,
        usage: BillingUsage::Transcription(&duration),
        service_tier: None,
    });
    assert!(normalized_usage(&args(Some(&duration_view))).is_none());
    assert!(normalized_usage(&args(Some(&tokens_view))).is_some());
    assert!(normalized_usage(&args(Some(&dictionary))).is_none());
}
#[test]
fn response_usage_present_normalizes_decisions_usage() {
    let ir: DecisionsUsage = serde_json::from_str(
        r#"{"input_tokens":9,"output_tokens":4,"cached_tokens":2,"cache_write_tokens":1}"#,
    )
    .expect("parses");
    let openai: DecisionUsage =
        serde_json::from_str(r#"{"input_tokens":9,"output_tokens":4,"total_tokens":13}"#)
            .expect("parses");
    let ir_view = typed_usage(ResponseKind::DecisionsIr, BillingUsage::DecisionsIr(&ir));
    let openai_view = typed_usage(
        ResponseKind::DecisionsOpenAi,
        BillingUsage::DecisionsOpenAi(&openai),
    );
    let absent = typed_usage(ResponseKind::DecisionsIr, BillingUsage::Absent);
    let mismatched = typed_usage(ResponseKind::Chat, BillingUsage::DecisionsIr(&ir));
    assert!(normalized_usage(&args(Some(&ir_view))).is_some());
    assert!(normalized_usage(&args(Some(&openai_view))).is_some());
    assert!(normalized_usage(&args(Some(&absent))).is_none());
    assert!(normalized_usage(&args(Some(&mismatched))).is_none());
}
