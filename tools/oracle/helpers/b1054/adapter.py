import sys
import types
from typing import Final

import litellm
import litellm.proxy.common_request_processing as processing
from litellm.proxy._types import UserAPIKeyAuth
from litellm.types.utils import LiteLLMFineTuningJob
from pydantic import JsonValue, TypeAdapter

from .wire import JSON, Call, ErrorSpec, HookReply, RouterReply, SdkReply

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
SECRET: Final = "sk-test"
KEYS: Final = (
    "fine_tuning_job_id",
    "custom_llm_provider",
    "api_base",
    "api_key",
    "api_version",
)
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
    setattr(value, "_hidden_params", hidden(model_id))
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
        del unified_file_id, user_api_key_dict
        return self.allow

    async def can_user_call_unified_object_id(
        self, unified_object_id: str, user_api_key_dict: UserAPIKeyAuth
    ) -> bool:
        del unified_object_id, user_api_key_dict
        return self.allow


# litellm.acancel_fine_tuning_job, recording the kwargs the handler built
class Sdk:
    def __init__(self, reply: SdkReply, error: ErrorSpec, calls: list[JsonValue]) -> None:
        self.reply = reply
        self.error = error
        self.calls = calls

    async def __call__(self, **kwargs: object) -> LiteLLMFineTuningJob | None:
        record: dict[str, object] = {key: kwargs.get(key) for key in KEYS}
        self.calls.append(JSON.validate_python(record))
        if self.reply == "error":
            raise SdkError(self.error)
        if self.reply == "none":
            return None
        return job("ft_a", "m1")


# llm_router.acancel_fine_tuning_job through B004's resolved-model seam
class Router:
    def __init__(self, reply: RouterReply, calls: list[JsonValue]) -> None:
        self.reply = reply
        self.calls = calls

    async def acancel_fine_tuning_job(self, **kwargs: object) -> LiteLLMFineTuningJob | None:
        self.calls.append(JSON.validate_python(kwargs))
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

    def get_proxy_hook(self, name: str) -> object | None:
        del name
        return self.checker

    async def post_call_success_hook(
        self,
        *,
        data: dict[str, object],
        user_api_key_dict: UserAPIKeyAuth,
        response: LiteLLMFineTuningJob,
    ) -> object | None:
        del user_api_key_dict
        self.successes.append(
            {"data": JSON.validate_python(data), "job_id": response.id}
        )
        if self.hook_error is not None:
            raise HookError(self.hook_error)
        if self.hook == "job":
            return job("ft_replaced", "m3")
        return None

    async def post_call_failure_hook(
        self,
        *,
        user_api_key_dict: UserAPIKeyAuth,
        original_exception: object,
        request_data: dict[str, object],
    ) -> None:
        del user_api_key_dict, original_exception
        self.failures.append({"data": JSON.validate_python(request_data)})

    async def update_request_status(self, litellm_call_id: str, status: str) -> None:
        del litellm_call_id, status


SCRIPT: Final[dict[str, str | None]] = {"call_id": None}


# B004's pre-call step, replaced so the route's own logic runs without the proxy's logging machinery
class FakeProcessor:
    def __init__(self, data: dict[str, object]) -> None:
        self.data = data

    async def common_processing_pre_call_logic(
        self, **kwargs: object
    ) -> tuple[dict[str, object], None]:
        del kwargs
        call_id = SCRIPT["call_id"]
        if call_id is not None:
            self.data["litellm_call_id"] = call_id
        return self.data, None


class ProxyServer(types.ModuleType):
    general_settings: dict[str, object]
    llm_router: Router | None
    proxy_config: None
    proxy_logging_obj: FakeLogging
    premium_user: bool
    version: str
    prisma_client: None
    user_api_key_cache: None
    select_data_generator: None
    user_model: str | None
    user_temperature: float | None
    user_request_timeout: float | None
    user_max_tokens: int | None
    user_api_base: str | None

    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.general_settings = {}
        self.llm_router = None
        self.proxy_config = None
        self.proxy_logging_obj = FakeLogging()
        self.premium_user = True
        self.version = "1.105.1"
        self.prisma_client = None
        self.user_api_key_cache = None
        self.select_data_generator = None
        self.user_model = None
        self.user_temperature = None
        self.user_request_timeout = None
        self.user_max_tokens = None
        self.user_api_base = None


PROXY: Final = ProxyServer(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY
setattr(processing, "ProxyBaseLLMRequestProcessing", FakeProcessor)


def caller_of(call: Call) -> UserAPIKeyAuth:
    caller = call.get("caller")
    region = None if caller is None else caller.get("allowed_model_region")
    return UserAPIKeyAuth(
        user_id="oracle", api_key=SECRET, allowed_model_region=region
    )


def install(call: Call) -> tuple[FakeLogging, Router | None, Sdk]:
    from litellm.proxy.fine_tuning_endpoints import endpoints

    logging = FakeLogging()
    managed = call.get("managed")
    logging.checker = None if managed is None else Checker(managed)
    logging.hook = call.get("hook", "absent")
    logging.hook_error = call.get("hook_error")
    router_reply = call.get("router", "absent")
    router: Router | None = None
    if router_reply != "absent":
        router = Router(router_reply, [])
    spec = call.get("sdk_error")
    error: ErrorSpec = (
        {"message": "scripted failure", "status": 500} if spec is None else spec
    )
    sdk = Sdk(call.get("sdk", "job"), error, [])
    SCRIPT["call_id"] = call.get("call_id")
    PROXY.general_settings = {}
    PROXY.llm_router = router
    PROXY.proxy_config = None
    PROXY.proxy_logging_obj = logging
    PROXY.premium_user = True
    PROXY.version = "1.105.1"
    setattr(litellm, "require_managed_files", call.get("require_managed_files") is True)
    setattr(litellm, "acancel_fine_tuning_job", sdk)
    setattr(endpoints, "fine_tuning_config", call.get("config"))
    return logging, router, sdk
