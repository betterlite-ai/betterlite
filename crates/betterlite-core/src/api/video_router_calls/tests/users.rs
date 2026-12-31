#![cfg(test)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;

use crate::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};
use crate::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use crate::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use crate::dispatch::error::DispatchError;

pub(crate) const DOCUMENT: &str =
    r#"{"model_list":[{"model_name":"user-video","litellm_params":{"model":"openai/sora-2"}}]}"#;

// one call the user's router took
#[derive(Debug, Clone)]
pub(crate) struct UserCall {
    pub(crate) method: &'static str,
    pub(crate) model: String,
    pub(crate) args: VideoCallArgs,
}

type Calls = Arc<Mutex<Vec<UserCall>>>;

// records each config it builds from and hands back one recording router, or refuses
#[derive(Default)]
pub(crate) struct UserPorts {
    pub(crate) configs: Mutex<Vec<Json>>,
    pub(crate) calls: Calls,
    pub(crate) refusal: Mutex<Option<UserConfigRefusal>>,
}

impl UserPorts {
    // the config reached for_config and the method got the rest of the args on the user's router
    pub(crate) fn assert_ran(&self, method: &str, model: &str) {
        let expected: Json = serde_json::from_str(DOCUMENT).unwrap();
        let configs = self.configs.lock().unwrap().clone();
        assert_eq!(configs, [expected]);
        let calls = self.calls.lock().unwrap().clone();
        let [call] = calls.as_slice() else {
            panic!("expected one user router call, got {calls:?}");
        };
        assert_eq!((call.method, call.model.as_str()), (method, model));
        assert!(!call.args.fields.contains_key("user_config"));
        assert!(!call.args.specific_deployment);
        assert_eq!(call.args.fields.get("prompt").unwrap(), "change");
    }
}

// "build" is Router(...) raising, a 500; any other kind is the builder's 400 with a param
pub(crate) fn refusing(kind: &str) -> Arc<UserPorts> {
    let refusal = if kind == "build" {
        UserConfigRefusal::Build("the user router does not build".to_owned())
    } else {
        UserConfigRefusal::Invalid {
            message: "user_config may not set redis_host".to_owned(),
            param: Some("redis_host".to_owned()),
        }
    };
    let users = Arc::new(UserPorts::default());
    *users.refusal.lock().unwrap() = Some(refusal);
    users
}

// the route answers the refusal's status, param and message, and no user router call ran
pub(crate) fn assert_refused(failure: DispatchError, kind: &str, users: &UserPorts) {
    let DispatchError::Rejected {
        status,
        param,
        message,
        ..
    } = failure
    else {
        panic!("a refusal is a rejected call");
    };
    let refusal = users.refusal.lock().unwrap().clone().unwrap();
    let expected_param = (kind != "build").then(|| "redis_host".to_owned());
    assert_eq!(status, if kind == "build" { 500 } else { 400 });
    assert_eq!((param, message), (expected_param, refusal.to_string()));
    assert_eq!(users.configs.lock().unwrap().len(), 1);
    assert!(users.calls.lock().unwrap().is_empty());
}

#[async_trait]
impl UserRouterPorts<dyn VideoRouterCalls> for UserPorts {
    async fn for_config(
        &self,
        user_config: Json,
    ) -> Result<Arc<dyn VideoRouterCalls>, UserConfigRefusal> {
        self.configs.lock().unwrap().push(user_config);
        let refusal = self.refusal.lock().unwrap().clone();
        if let Some(refused) = refusal {
            return Err(refused);
        }
        Ok(Arc::new(Recording(Arc::clone(&self.calls))))
    }
}

struct Recording(Calls);

impl Recording {
    fn answer(
        &self,
        method: &'static str,
        model: &str,
        args: VideoCallArgs,
    ) -> Result<VideoReply, VideoRouterError> {
        self.0.lock().unwrap().push(UserCall {
            method,
            model: model.to_owned(),
            args,
        });
        if method == "avideo_content" {
            Ok(VideoReply::Bytes(b"user".to_vec()))
        } else {
            Ok(VideoReply::Json(JsonValue::from("user")))
        }
    }
}

macro_rules! recorded_calls {
    ($($method:ident),+ $(,)?) => {
        #[async_trait]
        impl VideoRouterCalls for Recording {
            $(async fn $method(
                &self,
                model: &str,
                args: VideoCallArgs,
            ) -> Result<VideoReply, VideoRouterError> {
                self.answer(stringify!($method), model, args)
            })+
        }
    };
}

recorded_calls!(
    avideo_generation,
    avideo_list,
    avideo_status,
    avideo_content,
    avideo_remix,
    avideo_create_character,
    avideo_get_character,
    avideo_edit,
    avideo_extension,
);
