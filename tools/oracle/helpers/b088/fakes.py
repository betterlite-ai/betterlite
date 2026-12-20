from collections.abc import Callable
from typing import Final, TypeVar

import litellm
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.openai_files_endpoints.common_utils import convert_b64_uid_to_unified_uid
from litellm.types.utils import LiteLLMFineTuningJob
from pydantic import JsonValue
from typing_extensions import override

from b1054.adapter import (
    PROXY,
    SCRIPT,
    Checker,
    FakeLogging,
    ProxyConfig,
    ScriptedError,
    hidden,
    job,
)
from b1054.adapter import (
    Router as BaseRouter,
)
from b1054.app import apply_config

from .wire import (
    JSON,
    TEXT,
    Call,
    ErrorSpec,
    RouterReply,
    SdkReply,
)

STATUS: Final = "queued"
VERSION: Final = "1.105.1"

T = TypeVar("T")


def queued(job_id: str, model_id: str) -> LiteLLMFineTuningJob:
    value = job(job_id, model_id)
    value.status = STATUS
    return value


class Page(dict[str, JsonValue]):
    _hidden_params: dict[str, str]

    def __init__(self) -> None:
        super().__init__({"object": "list", "data": [], "has_more": False})
        self._hidden_params = hidden("m1")


class Sdk:
    def __init__(self, reply: SdkReply, error: ErrorSpec, calls: list[JsonValue]) -> None:
        self.reply = reply
        self.error = error
        self.calls = calls

    def answered(self, record: dict[str, JsonValue], reply: Callable[[], T]) -> T:
        self.calls.append(JSON.validate_python(record))
        return reply()

    async def acreate_fine_tuning_job(
        self,
        model: str,
        training_file: str,
        **kwargs: JsonValue,
    ) -> LiteLLMFineTuningJob | None:
        record: dict[str, JsonValue] = {
            "model": model,
            "training_file": training_file,
            "hyperparameters": kwargs.get("hyperparameters"),
            "suffix": kwargs.get("suffix"),
            "validation_file": kwargs.get("validation_file"),
            "integrations": kwargs.get("integrations"),
            "seed": kwargs.get("seed"),
            "custom_llm_provider": kwargs.get("custom_llm_provider"),
            "api_base": kwargs.get("api_base"),
            "api_key": kwargs.get("api_key"),
        }
        return self.answered(record, self.reply_job)

    async def aretrieve_fine_tuning_job(
        self,
        fine_tuning_job_id: str,
        custom_llm_provider: str = "openai",
        **kwargs: JsonValue,
    ) -> LiteLLMFineTuningJob | None:
        record: dict[str, JsonValue] = {"job_id": fine_tuning_job_id}
        record["custom_llm_provider"] = custom_llm_provider
        record["api_base"] = kwargs.get("api_base")
        record["api_key"] = kwargs.get("api_key")
        return self.answered(record, self.reply_job)

    async def alist_fine_tuning_jobs(
        self,
        after: str | None = None,
        limit: int | None = None,
        custom_llm_provider: str = "openai",
        **kwargs: JsonValue,
    ) -> Page | None:
        record: dict[str, JsonValue] = {
            "after": after,
            "limit": limit,
            "custom_llm_provider": custom_llm_provider,
            "api_base": kwargs.get("api_base"),
            "api_key": kwargs.get("api_key"),
        }
        return self.answered(record, self.reply_page)

    def reply_job(self) -> LiteLLMFineTuningJob | None:
        if self.reply == "error":
            raise ScriptedError(self.error)
        if self.reply == "job":
            return queued("ft_a", "m1")
        if self.reply == "none":
            return None
        raise ValueError("a page reply answers no job call")

    def reply_page(self) -> Page | None:
        if self.reply == "error":
            raise ScriptedError(self.error)
        if self.reply == "job":
            raise ValueError("a job reply answers no list call")
        return Page() if self.reply == "page" else None


class Router(BaseRouter):
    def __init__(self, reply: RouterReply, calls: list[JsonValue]) -> None:
        super().__init__("absent", "", calls)
        self.route_reply = reply

    async def acreate_fine_tuning_job(self, **kwargs: JsonValue) -> LiteLLMFineTuningJob | None:
        return self.routed("create", "training_file", kwargs)

    async def aretrieve_fine_tuning_job(self, **kwargs: JsonValue) -> LiteLLMFineTuningJob | None:
        return self.routed("retrieve", "fine_tuning_job_id", kwargs)

    async def alist_fine_tuning_jobs(
        self,
        after: str | None = None,
        limit: int | None = None,
        **kwargs: JsonValue,
    ) -> Page | None:
        record: dict[str, JsonValue] = {
            "operation": "list",
            "data": kwargs,
            "after": after,
            "limit": limit,
        }
        self.calls.append(JSON.validate_python(record))
        if self.route_reply == "page":
            return Page()
        if self.route_reply == "none":
            return None
        raise ValueError("a job reply answers no list call")

    def routed(
        self,
        operation: str,
        target_key: str,
        kwargs: dict[str, JsonValue],
    ) -> LiteLLMFineTuningJob | None:
        target = TEXT.validate_python(kwargs.get(target_key))
        record: dict[str, JsonValue] = {
            "operation": operation,
            "data": kwargs,
            "unified_id": convert_b64_uid_to_unified_uid(target),
        }
        self.calls.append(JSON.validate_python(record))
        if self.route_reply == "job":
            return queued("ft_public", "m2")
        if self.route_reply == "none":
            return None
        raise ValueError(f"a page reply answers no {operation} call")


class Hooks(FakeLogging):
    def __init__(self) -> None:
        super().__init__()
        self.statuses: list[dict[str, JsonValue]] = []

    @override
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
            raise ScriptedError(self.hook_error)
        if self.hook == "job":
            return queued("ft_replaced", "m3")
        if self.hook == "other":
            return {"ignored": True}
        return None

    @override
    async def update_request_status(self, litellm_call_id: str, status: str) -> None:
        self.statuses.append({"call_id": litellm_call_id, "status": status})


def install(call: Call) -> tuple[Hooks, Router | None, Sdk]:
    hooks = Hooks()
    managed = call.get("managed")
    hooks.checker = None if managed is None else Checker(allow=managed)
    scripted_hook = call.get("hook")
    hooks.hook = "absent" if scripted_hook is None else scripted_hook
    hooks.hook_error = call.get("hook_error")
    scripted_router = call.get("router")
    router_reply: RouterReply = "absent" if scripted_router is None else scripted_router
    router: Router | None = None
    if router_reply != "absent":
        router = Router(router_reply, [])
    spec = call.get("sdk_error")
    error: ErrorSpec = {"message": "scripted failure", "status": 500} if spec is None else spec
    scripted_sdk = call.get("sdk")
    sdk_reply: SdkReply = "job" if scripted_sdk is None else scripted_sdk
    sdk = Sdk(sdk_reply, error, [])
    SCRIPT["call_id"] = call.get("call_id")
    apply_config(call.get("config"))
    PROXY.general_settings = {}
    PROXY.llm_router = router
    PROXY.premium_user = True
    PROXY.proxy_config = ProxyConfig({})
    PROXY.proxy_logging_obj = hooks
    PROXY.version = VERSION
    litellm.require_managed_files = call.get("require_managed_files") is True
    litellm.acreate_fine_tuning_job = sdk.acreate_fine_tuning_job
    litellm.aretrieve_fine_tuning_job = sdk.aretrieve_fine_tuning_job
    litellm.alist_fine_tuning_jobs = sdk.alist_fine_tuning_jobs  # type: ignore[assignment]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/fine_tuning/main.py#L484
    return hooks, router, sdk
