pub(super) mod guardrails_ai;
pub(super) mod ibm;
pub(super) mod lasso;
pub(super) mod noma;
pub(super) mod pangea;
pub(super) mod repello;
mod tests;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_models::utf8_text::decode_replacing_invalid;
use tokio::sync::mpsc::Sender;

use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};
pub(super) const PRE: u8 = 2_u8;
pub(super) const MOD: u8 = 4_u8;
pub(super) const POST: u8 = 8_u8;
pub(super) const STREAM: u8 = 16_u8;
pub(super) const STREAM_CAPACITY: usize = 16_usize;
pub(super) const fn overrides(flags: u8) -> HookOverrides {
    HookOverrides {
        apply_guardrail: false,
        filter_listed_models: false,
        request: RequestHooks {
            pre_call: flags & PRE != 0,
            moderation: flags & MOD != 0,
        },
        post_call: PostCallHooks {
            success: flags & POST != 0,
            failure: false,
        },
        headers: HeaderHooks {
            response_headers: false,
            accepts_call_info: false,
        },
        streaming: StreamingHooks {
            chunk: false,
            iterator: flags & STREAM != 0,
        },
    }
}
macro_rules! hook_identity {
    ($class:expr, $flags:expr) => {
        fn class_name(&self) -> &'static str {
            $class
        }
        fn overrides(&self) -> super::HookOverrides {
            super::overrides($flags)
        }
    };
}
macro_rules! hook_pre_call {
    ($this:ident, $key:ident, $data:ident, $call_type:ident, $body:block) => {
        fn pre_call<'call>(
            &'call self,
            $key: &'call UserAPIKeyAuth,
            $data: &'call mut Object,
            $call_type: &'call str,
        ) -> HookFuture<'call, PreCallOutcome> {
            let $this = self;
            Box::pin(async move { ($body).map(|()| PreCallOutcome::Data($data.clone())) })
        }
    };
}
macro_rules! hook_moderation {
    ($this:ident, $key:ident, $data:ident, $call_type:ident, $body:block) => {
        fn moderation<'call>(
            &'call self,
            $key: Option<&'call UserAPIKeyAuth>,
            $data: &'call mut Object,
            $call_type: &'call str,
        ) -> HookFuture<'call, ()> {
            let $this = self;
            Box::pin(async move $body)
        }
    };
}
macro_rules! hook_post_success {
    ($this:ident, $key:ident, $data:ident, $response:ident, $body:block) => {
        fn post_call_success<'call>(
            &'call self,
            $key: Option<&'call UserAPIKeyAuth>,
            $data: &'call mut Object,
            $response: &'call mut GuardrailValue,
        ) -> HookFuture<'call, Option<GuardrailValue>> {
            let $this = self;
            Box::pin(async move $body)
        }
    };
}
macro_rules! hook_streaming_iterator {
    ($this:ident, $stream:ident, $body:block) => {
        fn streaming_iterator<'call>(
            &'call self,
            $stream: VendorStream<'call>,
        ) -> HookFuture<'call, Option<VendorStream<'call>>> {
            let $this = self;
            Box::pin(async move $body)
        }
    };
}
macro_rules! hook_logging {
    ($this:ident, $kwargs:ident, $result:ident, $call_type:ident, $body:block) => {
        fn logging_hook<'call>(
            &'call self,
            $kwargs: &'call mut Object,
            $result: &'call mut GuardrailValue,
            $call_type: &'call str,
        ) -> HookFuture<'call, ()> {
            let $this = self;
            Box::pin(async move $body)
        }
    };
}

pub(super) use {
    hook_identity, hook_logging, hook_moderation, hook_post_success, hook_pre_call,
    hook_streaming_iterator,
};
pub(super) fn response_object(response: &GuardrailValue) -> Option<&str> {
    if let GuardrailValue::Object(fields) = response
        && let Some(GuardrailValue::Text(kind)) = fields.get("object")
    {
        return Some(kind);
    }
    None
}
pub(super) fn stream_value(item: StreamItem) -> GuardrailValue {
    match item {
        StreamItem::Json(value) => value,
        StreamItem::Bytes(bytes) => GuardrailValue::Text(decode_replacing_invalid(&bytes)),
    }
}
pub(super) async fn forward_json(output: &Sender<StreamItem>, values: Vec<GuardrailValue>) {
    for value in values {
        let delivered = output.send(StreamItem::Json(value)).await;
        if delivered.is_err() {
            break;
        }
    }
}
