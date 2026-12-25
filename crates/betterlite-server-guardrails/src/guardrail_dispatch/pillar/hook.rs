use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::key_context::view::token_view;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_token_codec::record::SessionRecord;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::pillar::headers::KeyContext;
use betterlite_guardrails::pillar_runtime::{PillarGuard, RecordApplied};

use crate::guardrail_dispatch::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::traits::HookOverrides;
use crate::guardrails::unified_guardrail::recorder::{
    AppliedGuardrailRecorder as _, MetadataGuardrailRecorder,
};

const RECORD: RecordApplied = |data, name| MetadataGuardrailRecorder.record(data, name);

pub(super) struct PillarHook(pub(super) PillarGuard);

fn context(key: &UserAPIKeyAuth) -> KeyContext {
    let session = SessionRecord::from_auth(key);
    KeyContext {
        key_name: session.key_name,
        key_alias: session.key_alias,
        user_id: session.user_id,
        user_email: token_view(key).user_email,
        team_id: session.team_id,
        team_alias: session.team_alias,
        org_id: account_limits(key).org_id.map(str::to_owned),
    }
}

// The proxy requires a key and a returned request only for pre_call.
macro_rules! forward_request {
    ($name:ident<$call:lifetime>, $key:ident: $input:ty => $caller:expr, $output:ty => $finish:expr) => {
        fn $name<$call>(
            &$call self,
            $key: $input,
            data: &$call mut Object,
            _call_type: &$call str,
        ) -> HookFuture<$call, $output> {
            Box::pin(async move {
                let caller = $caller;
                self.0.$name(data, &caller, RECORD).await.map($finish)
            })
        }
    };
}

impl VendorHook for PillarHook {
    fn class_name(&self) -> &'static str {
        "PillarGuardrail"
    }

    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.pre_call = true;
        hooks.request.moderation = true;
        hooks.post_call.success = true;
        hooks
    }

    forward_request!(
        pre_call<'call>,
        key: &'call UserAPIKeyAuth => context(key),
        PreCallOutcome => |scanned| PreCallOutcome::Data(scanned.clone())
    );
    forward_request!(
        moderation<'call>,
        key: Option<&'call UserAPIKeyAuth> => key.map(context).unwrap_or_default(),
        () => |_| ()
    );

    fn post_call_success<'call>(
        &'call self,
        key: Option<&'call UserAPIKeyAuth>,
        data: &'call mut Object,
        response: &'call mut GuardrailValue,
    ) -> HookFuture<'call, Option<GuardrailValue>> {
        Box::pin(async move {
            let caller = key.map(context).unwrap_or_default();
            let original = self
                .0
                .post_call_success(data, &caller, response, RECORD)
                .await?;
            Ok(Some(original.clone()))
        })
    }
}
