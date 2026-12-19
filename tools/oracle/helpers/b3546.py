import asyncio
from collections.abc import Generator
from contextlib import contextmanager
from typing import Literal, Protocol, TypeAlias, TypedDict

import litellm
from litellm.proxy.guardrails import auto_router_compression as compression
from litellm.proxy.guardrails.guardrail_hooks.headroom.headroom import HeadroomGuardrail
from litellm.router import Router
from litellm.types.router import Deployment
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override


class Normalize(TypedDict):
    function: Literal["normalize"]
    params: list[dict[str, str | None]]


class Resolve(TypedDict):
    function: Literal["resolve"]
    model: str
    model_list: list[dict[str, JsonValue]]
    tags: list[str]


class Arm(TypedDict):
    function: Literal["arm"]
    model: str
    model_list: list[dict[str, JsonValue]]
    active: list[str]
    requested: list[str]


class Route(TypedDict):
    function: Literal["route"]
    params: dict[str, str]
    active: str
    content: str


class Decision(TypedDict):
    routing: str | None
    model: str | None
    is_same: bool


class Armed(TypedDict):
    requested: list[str]
    suppressed: list[str]
    armed: bool


class Message(TypedDict):
    role: str
    content: str


Input: TypeAlias = Normalize | Resolve | Arm | Route
Output: TypeAlias = list[Decision | None] | Decision | Armed | list[Message] | None


class MarkerRouter(Router):
    # Resolving markers needs the deployment index but no embedding strategy.
    @override
    def init_auto_router_deployment(self, deployment: Deployment) -> None:
        pass


class Callbacks(Protocol):
    def add_litellm_callback(self, callback: HeadroomGuardrail) -> None: ...

    def remove_callback_from_all_lists(self, obj: HeadroomGuardrail) -> None: ...


@contextmanager
def registered(manager: Callbacks, names: list[str]) -> Generator[None]:
    guards = [
        HeadroomGuardrail(api_base="https://example.invalid", guardrail_name=name)
        for name in names
    ]
    try:
        for guard in guards:
            manager.add_litellm_callback(guard)
        yield
    finally:
        for guard in guards:
            manager.remove_callback_from_all_lists(guard)


def decision(policy: compression.AutoRouterCompressionPolicy | None) -> Decision | None:
    if policy is None:
        return None
    return {"routing": policy.routing, "model": policy.model, "is_same": policy.is_same}


async def arm(call: Arm) -> Armed:
    router = MarkerRouter(model_list=call["model_list"])
    metadata = {"guardrails": call["requested"].copy()}
    with registered(litellm.logging_callback_manager, call["active"]):
        await compression.arm_pre_call({"model": call["model"], "metadata": metadata}, router)
        return {
            "requested": metadata["guardrails"],
            "suppressed": sorted(compression.suppressed_compression_guardrails()),
            "armed": compression.model_hop_compression_armed(),
        }


async def route(call: Route) -> list[Message] | None:
    policy = compression.policy_from_litellm_params(call["params"])
    with registered(litellm.logging_callback_manager, [call["active"]]):
        messages = await compression.messages_for_routing(
            policy, [{"role": "user", "content": call["content"]}], {}
        )
    if messages is None:
        return None
    text = TypeAdapter(str)
    return [
        {"role": text.validate_python(row["role"]), "content": text.validate_python(row["content"])}
        for row in messages
    ]


def run(input_value: Input) -> Output:
    match input_value["function"]:
        case "normalize":
            return [
                decision(compression.policy_from_litellm_params(params))
                for params in input_value["params"]
            ]
        case "resolve":
            router = MarkerRouter(model_list=input_value["model_list"])
            return decision(
                compression.policy_for_model(router, input_value["model"], {}, input_value["tags"])
            )
        case "arm":
            return asyncio.run(arm(input_value))
        case "route":
            return asyncio.run(route(input_value))
