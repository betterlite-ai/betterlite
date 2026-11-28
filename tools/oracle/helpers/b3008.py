import asyncio
import contextlib
import io
import logging
import sys
from types import ModuleType
from typing import Final, Literal, NotRequired, TypedDict

import litellm
from litellm.proxy.auth import fallback_budget
from pydantic import JsonValue
from typing_extensions import override

from auth_pricing import RouterFixture, ScriptedRouter

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
PROXY_LOGGER: Final = "LiteLLM Proxy"
FREE_MODEL: Final = "free-model"
SPEND_FAILURE: Final = "spend counter unavailable"

COSTS: Final[dict[str, dict[str, JsonValue]]] = {
    "free-model-id": {"input_cost_per_token": 0.0, "output_cost_per_token": 0.0},
}

ROUTER: Final[RouterFixture] = {
    "groups": {"free-model": {"input": 0.0, "output": 0.0}},
    "deployments": {"free-model": [{"model_info": {"id": "free-model-id"}}]},
    "costs": COSTS,
}


class Call(TypedDict):
    model: str
    settings: NotRequired[dict[str, JsonValue]]
    metadata: NotRequired[dict[str, JsonValue] | None]
    litellm_metadata: NotRequired[dict[str, JsonValue] | None]
    spend_mode: NotRequired[Literal["cold", "stale", "failing"]]


class Input(TypedDict):
    calls: list[Call]


class ScriptedSpend:
    def __init__(self, mode: Literal["cold", "stale", "failing"]) -> None:
        self.mode: Final = mode
        self.reads: Final[list[JsonValue]] = []

    async def __call__(
        self,
        counter_key: str,
        fallback_spend: float,
        max_budget: float | None = None,
        *,
        fallback_authoritative: bool = False,
    ) -> float:
        self.reads.append(
            {
                "counter_key": counter_key,
                "fallback_spend": fallback_spend,
                "max_budget": max_budget,
                "fallback_authoritative": fallback_authoritative,
            }
        )
        if self.mode == "failing":
            raise RuntimeError(SPEND_FAILURE)
        if self.mode == "stale" and max_budget is None:
            return 0.0
        return fallback_spend


class Warnings(logging.Handler):
    def __init__(self) -> None:
        super().__init__(logging.WARNING)
        self.messages: Final[list[str]] = []

    @override
    def emit(self, record: logging.LogRecord) -> None:
        self.messages.append(record.getMessage())


class ProxyServer(ModuleType):
    general_settings: dict[str, JsonValue]
    get_current_spend: ScriptedSpend


def settings_of(call: Call) -> dict[str, JsonValue]:
    settings = call.get("settings")
    if settings is None:
        return {}
    return settings


def mode_of(call: Call) -> Literal["cold", "stale", "failing"]:
    mode = call.get("spend_mode")
    if mode is None:
        return "cold"
    return mode


def request_of(call: Call) -> dict[str, JsonValue]:
    request: dict[str, JsonValue] = {}
    metadata = call.get("metadata")
    if metadata is not None:
        request["metadata"] = {"user_api_key_auth": metadata}
    litellm_metadata = call.get("litellm_metadata")
    if litellm_metadata is not None:
        request["litellm_metadata"] = {"user_api_key_auth": litellm_metadata}
    return request


async def answer_call(call: Call, handler: Warnings) -> JsonValue:
    handler.messages.clear()
    proxy = ProxyServer(PROXY_MODULE)
    proxy.general_settings = settings_of(call)
    proxy.get_current_spend = ScriptedSpend(mode_of(call))
    sys.modules[PROXY_MODULE] = proxy
    litellm.model_cost = COSTS
    router = ScriptedRouter(ROUTER)
    request = request_of(call)
    allowed = await fallback_budget.router_fallback_budget_check(
        model=call["model"], request_kwargs=request, llm_router=router
    )
    return {
        "allowed": allowed,
        "reads": list(proxy.get_current_spend.reads),
        "warnings": list(handler.messages),
    }


async def answer_calls(calls: list[Call]) -> JsonValue:
    handler = Warnings()
    logger = logging.getLogger(PROXY_LOGGER)
    logger.setLevel(logging.WARNING)
    logger.handlers = [handler]
    logger.propagate = False
    answers: list[JsonValue] = []
    for call in calls:
        answers.append(await answer_call(call, handler))
    return answers


def run(input_value: Input) -> JsonValue:
    # LiteLLM resolves sys.stdout at emit time, so records below WARNING would precede the answer
    with contextlib.redirect_stdout(io.StringIO()):
        return asyncio.run(answer_calls(input_value["calls"]))
