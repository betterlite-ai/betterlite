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

    fn pre_call<'call>(
        &'call self,
        key: &'call UserAPIKeyAuth,
        data: &'call mut Object,
        _call_type: &'call str,
    ) -> HookFuture<'call, PreCallOutcome> {
        Box::pin(async move {
            let scanned = self.0.pre_call(data, &context(key), RECORD).await?;
            Ok(PreCallOutcome::Data(scanned.clone()))
        })
    }

    fn moderation<'call>(
        &'call self,
        key: Option<&'call UserAPIKeyAuth>,
        data: &'call mut Object,
        _call_type: &'call str,
    ) -> HookFuture<'call, ()> {
        Box::pin(async move {
            let caller = key.map(context).unwrap_or_default();
            self.0.moderation(data, &caller, RECORD).await?;
            Ok(())
        })
    }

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
