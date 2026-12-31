import asyncio
import json
from typing import Final, Literal, Protocol, TypedDict

from litellm.router import Router
from litellm.types.router import PreRoutingHookResponse
from pydantic import JsonValue, TypeAdapter
from starlette.exceptions import HTTPException

_JSON: Final = TypeAdapter(JsonValue)
_KWARGS: Final = TypeAdapter(dict[str, JsonValue])


class Routed(TypedDict):
    model: str
    messages: list[dict[str, JsonValue]] | None


class Turn(TypedDict):
    model: str
    request_kwargs: dict[str, JsonValue]
    messages: list[dict[str, JsonValue]] | None
    input: str | list[JsonValue] | None


class Input(TypedDict):
    model_list: list[dict[str, JsonValue]]
    turns: list[Turn]
    mode: Literal["sequential", "attempts", "concurrent", "cancel_first"]


_ROUTED: Final = TypeAdapter(Routed)


class Outcome(TypedDict):
    model: str | None
    messages_kept: bool | None
    status: int | None
    request_kwargs: JsonValue


class PreRoutingHook(Protocol):
    async def async_pre_routing_hook(
        self,
        model: str,
        request_kwargs: dict[str, object],  # ast-grep-ignore: no-loose-types
        messages: list[dict[str, JsonValue]] | None,
        input_value: str | list[JsonValue] | None,
        /,
    ) -> PreRoutingHookResponse | None: ...


async def attempt(
    hook: PreRoutingHook, turn: Turn, request_kwargs: dict[str, JsonValue]
) -> Outcome:
    # the hook writes into a dict[str, object]; every value it adds is JSON
    kwargs: dict[str, object] = dict(request_kwargs)  # ast-grep-ignore: no-loose-types
    outcome = Outcome(model=None, messages_kept=None, status=None, request_kwargs=None)
    try:
        response = await hook.async_pre_routing_hook(
            turn["model"], kwargs, turn["messages"], turn["input"]
        )
    except HTTPException as error:
        outcome["status"] = error.status_code
        response = None
    if response is not None:
        routed = _ROUTED.validate_json(response.model_dump_json())
        outcome["model"] = routed["model"]
        outcome["messages_kept"] = routed["messages"] == turn["messages"]
    outcome["request_kwargs"] = _JSON.validate_json(json.dumps(kwargs))
    return outcome


async def in_order(hook: PreRoutingHook, turns: list[Turn], *, shared: bool) -> list[Outcome]:
    outcomes: list[Outcome] = []
    for turn in turns:
        kwargs = turn["request_kwargs"]
        if shared and outcomes:
            kwargs = _KWARGS.validate_python(outcomes[-1]["request_kwargs"])
        outcomes.append(await attempt(hook, turn, kwargs))
    return outcomes


async def cancel_first(hook: PreRoutingHook, turns: list[Turn]) -> list[Outcome]:
    first = turns[0]
    unserved = attempt(hook, first, first["request_kwargs"])
    unserved.close()
    untouched = Outcome(
        model=None, messages_kept=None, status=None, request_kwargs=first["request_kwargs"]
    )
    outcomes = [untouched]
    outcomes.extend([await attempt(hook, turn, turn["request_kwargs"]) for turn in turns[1:]])
    return outcomes


async def drive(hook: PreRoutingHook, input_value: Input) -> list[Outcome]:
    turns = input_value["turns"]
    match input_value["mode"]:
        case "sequential" | "attempts":
            return await in_order(hook, turns, shared=input_value["mode"] == "attempts")
        case "concurrent":
            calls = [attempt(hook, turn, turn["request_kwargs"]) for turn in turns]
            return list(await asyncio.gather(*calls))
        case "cancel_first":
            return await cancel_first(hook, turns)


def run(input_value: Input) -> list[Outcome]:
    router = Router(model_list=input_value["model_list"])
    return asyncio.run(drive(router, input_value))
