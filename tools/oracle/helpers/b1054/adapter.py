import sys
import types
from collections.abc import Callable
from typing import Final, Protocol, Required, TypedDict, Unpack

import litellm
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.common_request_processing import ProxyBaseLLMRequestProcessing
from litellm.proxy.openai_files_endpoints.common_utils import (
    convert_b64_uid_to_unified_uid,
)
from litellm.types.utils import LiteLLMFineTuningJob
from pydantic import JsonValue, TypeAdapter

from .wire import JSON, Call, ErrorSpec, HookReply, RouterReply, SdkReply

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
COMMON_MODULE: Final = "litellm.proxy.common_request_processing"
JOB_FIELDS: Final[dict[str, JsonValue]] = {
    "id": "ft_a",
    "created_at": 1700000000,
    "error": None,
    "fine_tuned_model": None,
    "finished_at": None,
    "hyperparameters": {
        "batch_size": None,
        "learning_rate_multiplier": None,
        "n_epochs": 3,
    },
    "model": "gpt-4o-mini-2024-07-18",
    "object": "fine_tuning.job",
    "organization_id": "org-1",
    "result_files": [],
    "seed": None,
    "status": "cancelled",
    "trained_tokens": None,
    "training_file": "file-abc",
    "validation_file": None,
    "estimated_finish": None,
    "integrations": None,
    "metadata": None,
    "method": None,
}
JOBS: Final = TypeAdapter(LiteLLMFineTuningJob)


class HeaderArguments(TypedDict, total=False):
    user_api_key_dict: Required[UserAPIKeyAuth]
    model_id: str | None
    cache_key: str | None
    api_base: str | None
    version: str | None
    model_region: str | None


# get_custom_headers builds the proxy's own response headers; this shape calls it unchanged
class HeaderProcessor(Protocol):
    @staticmethod
    def get_custom_headers(**kwargs: Unpack[HeaderArguments]) -> dict[str, JsonValue]: ...


PROCESSOR: HeaderProcessor = ProxyBaseLLMRequestProcessing


def hidden(model_id: str) -> dict[str, str]:
    return {
        "model_id": model_id,
        "cache_key": "cache-1",
        "api_base": "https://provider.test/v1",
    }


def job(job_id: str, model_id: str) -> LiteLLMFineTuningJob:
    fields = dict(JOB_FIELDS)
    fields["id"] = job_id
    value = JOBS.validate_python(fields)
    value._hidden_params = hidden(model_id)  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/utils.py#L4307-L4317
    return value


class SdkError(Exception):
    def __init__(self, spec: ErrorSpec) -> None:
        super().__init__(spec["message"])
        self.status_code = spec["status"]


class HookError(Exception):
    def __init__(self, spec: ErrorSpec) -> None:
        super().__init__(spec["message"])
        self.status_code = spec["status"]


# the ownership checker LiteLLM's runtime_checkable protocol accepts
class Checker:
    def __init__(self, allow: bool) -> None:
        self.allow = allow

    async def can_user_call_unified_file_id(
        self, unified_file_id: str, user_api_key_dict: UserAPIKeyAuth
    ) -> bool:
        return self.decide(unified_file_id, user_api_key_dict)

    async def can_user_call_unified_object_id(  # ast-grep-ignore: no-long-names
        self, unified_object_id: str, user_api_key_dict: UserAPIKeyAuth
    ) -> bool:
        return self.decide(unified_object_id, user_api_key_dict)

    def decide(self, resource_id: str, user_api_key_dict: UserAPIKeyAuth) -> bool:
        del resource_id, user_api_key_dict
        return self.allow


# litellm.acancel_fine_tuning_job, recording the kwargs the handler built
class Sdk:
    def __init__(self, reply: SdkReply, error: ErrorSpec, calls: list[JsonValue]) -> None:
        self.reply = reply
        self.error = error
        self.calls = calls

    async def __call__(
        self,
        fine_tuning_job_id: str,
        custom_llm_provider: str = "openai",
        **kwargs: JsonValue,
    ) -> LiteLLMFineTuningJob | None:
        record: dict[str, JsonValue] = {
            "job_id": fine_tuning_job_id,
            "custom_llm_provider": custom_llm_provider,
            "api_base": kwargs.get("api_base"),
            "api_key": kwargs.get("api_key"),
            "api_version": kwargs.get("api_version"),
        }
        self.calls.append(JSON.validate_python(record))
        if self.reply == "error":
            raise SdkError(self.error)
        if self.reply == "none":
            return None
        return job("ft_a", "m1")


# llm_router.acancel_fine_tuning_job through B004's resolved-model seam
class Router:
    def __init__(self, reply: RouterReply, path_id: str, calls: list[JsonValue]) -> None:
        self.reply = reply
        self.path_id = path_id
        self.calls = calls

    async def acancel_fine_tuning_job(self, **kwargs: JsonValue) -> LiteLLMFineTuningJob | None:
        record: dict[str, JsonValue] = {
            "job_id": kwargs.get("fine_tuning_job_id"),
            "unified_id": convert_b64_uid_to_unified_uid(self.path_id),
        }
        self.calls.append(JSON.validate_python(record))
        if self.reply == "none":
            return None
        return job("ft_public", "m2")


# B8394/B8395's hooks, recording what the handler handed them
class FakeLogging:
    def __init__(self) -> None:
        self.checker: Checker | None = None
        self.hook: HookReply = "absent"
        self.hook_error: ErrorSpec | None = None
        self.successes: list[dict[str, JsonValue]] = []
        self.failures: list[dict[str, JsonValue]] = []

    def get_proxy_hook(self, name: str) -> Checker | None:
        del name
        return self.checker

    async def post_call_success_hook(
        self,
        *,
        data: dict[str, JsonValue],
        user_api_key_dict: UserAPIKeyAuth,
        response: LiteLLMFineTuningJob,
    ) -> LiteLLMFineTuningJob | dict[str, JsonValue] | None:
        del user_api_key_dict
        self.successes.append({"data": JSON.validate_python(data), "job_id": response.id})
        if self.hook_error is not None:
            raise HookError(self.hook_error)
        if self.hook == "job":
            return job("ft_replaced", "m3")
        if self.hook == "other":
            return {"ignored": True}
        return None

    async def post_call_failure_hook(
        self,
        *,
        user_api_key_dict: UserAPIKeyAuth,
        original_exception: Exception,
        request_data: dict[str, JsonValue],
    ) -> None:
        del user_api_key_dict, original_exception
        self.failures.append({"data": JSON.validate_python(request_data)})

    async def update_request_status(self, litellm_call_id: str, status: str) -> None:
        del litellm_call_id, status


SCRIPT: Final[dict[str, str | None]] = {"call_id": None}


# B004's pre-call step, replaced so the route's own logic runs without the proxy's logging machinery
class FakeProcessor:
    data: dict[str, JsonValue]

    def __init__(self, data: dict[str, JsonValue]) -> None:
        self.data = data

    @staticmethod
    def get_custom_headers(**kwargs: Unpack[HeaderArguments]) -> dict[str, JsonValue]:
        return PROCESSOR.get_custom_headers(**kwargs)

    async def common_processing_pre_call_logic(  # ast-grep-ignore: no-long-names
        self, **kwargs: JsonValue
    ) -> tuple[dict[str, JsonValue], None]:
        del kwargs
        call_id = SCRIPT["call_id"]
        if call_id is not None:
            self.data["litellm_call_id"] = call_id
        return self.data, None


# the processor class the endpoint binds at import, standing in for common_request_processing
class CommonModule(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.ProxyBaseLLMRequestProcessing = FakeProcessor


COMMON: Final = CommonModule(COMMON_MODULE)
sys.modules[COMMON_MODULE] = COMMON


# the proxy module the endpoint imports its globals from
class ProxyModule(types.ModuleType):
    general_settings: dict[str, JsonValue]
    llm_router: Router | None
    premium_user: bool
    proxy_config: None
    proxy_logging_obj: FakeLogging
    version: str

    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.general_settings = {}
        self.llm_router = None
        self.premium_user = True
        self.proxy_config = None
        self.proxy_logging_obj = FakeLogging()
        self.version = "1.105.1"


PROXY: Final = ProxyModule(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY


def caller_of(call: Call) -> UserAPIKeyAuth:
    caller = call.get("caller")
    region = None if caller is None else caller.get("allowed_model_region")
    return UserAPIKeyAuth(user_id="oracle", allowed_model_region=region)


def install(
    call: Call,
    configure: Callable[[list[JsonValue] | None], None],
) -> tuple[FakeLogging, Router | None, Sdk]:
    hooks = FakeLogging()
    managed = call.get("managed")
    hooks.checker = None if managed is None else Checker(managed)
    scripted_hook = call.get("hook")
    hooks.hook = "absent" if scripted_hook is None else scripted_hook
    hooks.hook_error = call.get("hook_error")
    reply: RouterReply = "absent"
    scripted_router = call.get("router")
    if scripted_router is not None:
        reply = scripted_router
    router: Router | None = None
    if reply != "absent":
        router = Router(reply, call["job_id"], [])
    spec = call.get("sdk_error")
    error: ErrorSpec = {"message": "scripted failure", "status": 500} if spec is None else spec
    called = call.get("sdk")
    sdk_reply: SdkReply = "job" if called is None else called
    sdk = Sdk(sdk_reply, error, [])
    SCRIPT["call_id"] = call.get("call_id")
    configure(call.get("config"))
    PROXY.general_settings = {}
    PROXY.llm_router = router
    PROXY.premium_user = True
    PROXY.proxy_config = None
    PROXY.proxy_logging_obj = hooks
    PROXY.version = "1.105.1"
    litellm.require_managed_files = call.get("require_managed_files") is True
    litellm.acancel_fine_tuning_job = sdk
    return hooks, router, sdk
