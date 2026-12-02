import os
import sys
from types import ModuleType
from typing import Final, Literal, NotRequired, TypedDict

import litellm
from litellm.proxy._types import ProxyException
from litellm.proxy.batches_endpoints.endpoints import (
    _litellm_executed_batch_runner,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/endpoints.py#L89-L105
    _raise_not_found_when_openai_fallback_unservable,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/batches_endpoints/endpoints.py#L158-L172
)
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.utils import PrismaClient, ProxyLogging
from litellm.router import Router
from pydantic import JsonValue

PROXY_MODULE: Final = "litellm.proxy.proxy_server"


class FallbackCall(TypedDict):
    requested_provider: str | None
    api_key: str | None
    not_found_message: str


class FallbackData(TypedDict):
    api_key: str | None


class Plan(TypedDict):
    op: Literal["executed_batch_runner", "openai_fallback"]
    call: NotRequired[FallbackCall]


class Settings(TypedDict, total=False):
    api_key: str | None
    openai_key: str | None


class Input(TypedDict):
    plan: Plan
    litellm_settings: Settings
    environment: dict[str, str]


class ProxyServer(ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: PrismaClient | None = None
        self.general_settings: dict[str, JsonValue] = {}


def apply_environment(environment: dict[str, str]) -> None:
    os.environ.pop("OPENAI_API_KEY", None)
    for name, value in environment.items():
        os.environ[name] = value


def executed_batch_runner() -> None:
    server = ProxyServer(PROXY_MODULE)
    sys.modules[PROXY_MODULE] = server
    proxy_logging_obj = ProxyLogging(user_api_key_cache=UserApiKeyCache())
    _litellm_executed_batch_runner(Router(model_list=[]), proxy_logging_obj)


def openai_fallback(call: FallbackCall) -> None:
    data: FallbackData = {"api_key": call.get("api_key")}
    _raise_not_found_when_openai_fallback_unservable(
        call.get("requested_provider"), data, call["not_found_message"]
    )


def raised_fields(error: ProxyException) -> dict[str, JsonValue]:
    fields: dict[str, JsonValue] = {
        "status": int(error.code),
        "type": error.type,
        "param": error.param,
        "code": error.code,
    }
    return fields


def fallback_call_of(plan: Plan) -> FallbackCall:
    call = plan.get("call")
    if call is None:
        raise ValueError("the openai_fallback plan needs a call")
    return call


def run(input_value: Input) -> JsonValue:
    apply_environment(input_value["environment"])
    litellm.api_key = input_value["litellm_settings"].get("api_key")
    litellm.openai_key = input_value["litellm_settings"].get("openai_key")
    plan = input_value["plan"]
    answer: dict[str, JsonValue] = {"raised": None}
    try:
        if plan["op"] == "executed_batch_runner":
            executed_batch_runner()
        else:
            openai_fallback(fallback_call_of(plan))
    except ProxyException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325-L4360
        answer["raised"] = raised_fields(error)
    return answer
