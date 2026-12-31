import asyncio
import json
from typing import Final, Literal, TypedDict

from fastapi import HTTPException
from litellm.router import Router
from pydantic import JsonValue, TypeAdapter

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


async def attempt(router: Router, turn: Turn, request_kwargs: dict[str, JsonValue]) -> Outcome:
    # the hook writes into a dict[str, object]; every value it adds is JSON
    kwargs: dict[str, object] = dict(request_kwargs)  # ast-grep-ignore: no-loose-types
    outcome = Outcome(model=None, messages_kept=None, status=None, request_kwargs=None)
    try:
        response = await router.async_pre_routing_hook(
            model=turn["model"],
            request_kwargs=kwargs,
            messages=turn["messages"],
            input=turn["input"],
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


async def in_order(router: Router, turns: list[Turn], shared: bool) -> list[Outcome]:
    outcomes: list[Outcome] = []
    for turn in turns:
        kwargs = turn["request_kwargs"]
        if shared and outcomes:
            kwargs = _KWARGS.validate_python(outcomes[-1]["request_kwargs"])
        outcomes.append(await attempt(router, turn, kwargs))
    return outcomes


async def cancel_first(router: Router, turns: list[Turn]) -> list[Outcome]:
    first = turns[0]
    unserved = attempt(router, first, first["request_kwargs"])
    unserved.close()
    untouched = Outcome(
        model=None, messages_kept=None, status=None, request_kwargs=first["request_kwargs"]
    )
    outcomes = [untouched]
    for turn in turns[1:]:
        outcomes.append(await attempt(router, turn, turn["request_kwargs"]))
    return outcomes


async def concurrent(router: Router, turns: list[Turn]) -> list[Outcome]:
    calls = [attempt(router, turn, turn["request_kwargs"]) for turn in turns]
    return list(await asyncio.gather(*calls))


def run(input_value: Input) -> list[Outcome]:
    router = Router(model_list=input_value["model_list"])
    turns = input_value["turns"]
    match input_value["mode"]:
        case "sequential":
            return asyncio.run(in_order(router, turns, shared=False))
        case "attempts":
            return asyncio.run(in_order(router, turns, shared=True))
        case "concurrent":
            return asyncio.run(concurrent(router, turns))
        case "cancel_first":
            return asyncio.run(cancel_first(router, turns))
