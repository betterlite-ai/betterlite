import asyncio
import json
from collections.abc import Sized
from typing import Final, Literal, NotRequired, Protocol, TypedDict, overload

from litellm.litellm_core_utils.streaming_handler import CustomStreamWrapper
from litellm.router import Router
from litellm.router_utils import add_retry_fallback_headers as headers
from litellm.types.router import PreRoutingStrategy
from litellm.types.utils import ModelResponse
from pydantic import BaseModel, JsonValue, TypeAdapter
from starlette.exceptions import HTTPException
from typing_extensions import override

_KWARGS: Final = TypeAdapter(dict[str, JsonValue])
_HEADERS: Final = TypeAdapter(dict[str, str])
_CONCURRENT_TURNS: Final = 2


class Rejection(BaseModel):
    code: str | None = None


class ObservedMetadata(dict[str, JsonValue]):
    writes: int = 0

    @override
    def __setitem__(self, key: str, value: JsonValue, /) -> None:
        if key == "routing_decision":
            self.writes += 1
        super().__setitem__(key, value)


class Conversation(TypedDict):
    model: str
    messages: list[dict[str, JsonValue]] | None


class Routed(Conversation):
    routing_decision: dict[str, JsonValue] | None


class Turn(Conversation):
    request_kwargs: dict[str, JsonValue]
    input: str | list[JsonValue] | None


class Input(TypedDict):
    model_list: list[dict[str, JsonValue]]
    caller_hash: NotRequired[str]
    pin_key: NotRequired[str]
    turns: list[Turn]
    mode: Literal["sequential", "attempts", "concurrent", "cancel_first"]
    surface: Literal["chat", "messages", "responses"]


class Outcome(TypedDict):
    model: str | None
    messages_kept: bool | None
    decision: dict[str, JsonValue] | None
    attributions: int
    status: int | None
    code: str | None
    headers: dict[str, str]
    request_kwargs: dict[str, JsonValue]


class Recorded(TypedDict):
    model: str
    messages: list[dict[str, JsonValue]]
    response_format: JsonValue
    timeout: JsonValue
    metadata: JsonValue
    proxy_server_request: JsonValue
    turn_off_message_logging: JsonValue
    session: dict[str, JsonValue]


class Pin(TypedDict):
    model: str
    tier: str | None


class Cache(Protocol):
    async def async_get_cache(self, key: str) -> Pin | None: ...


class Trace(TypedDict):
    pin: Pin | None
    outcomes: list[Outcome]
    provider_requests: list[Recorded]


class RecordingRouter(Router):
    sent: list[Recorded]
    cancel_first: bool
    barrier: asyncio.Barrier | None

    @overload
    async def acompletion(
        self, model: str, messages: Sized, stream: Literal[True],
        **kwargs: JsonValue,
    ) -> CustomStreamWrapper: ...

    @overload
    async def acompletion(
        self, model: str, messages: Sized, stream: Literal[False] = ...,
        **kwargs: JsonValue,
    ) -> ModelResponse: ...

    @overload
    async def acompletion(
        self, model: str, messages: Sized, stream: Literal[True, False] = ...,
        **kwargs: JsonValue,
    ) -> CustomStreamWrapper | ModelResponse: ...

    @override
    async def acompletion(
        self, model: str, messages: Sized, stream: bool = False,
        **kwargs: JsonValue,
    ) -> CustomStreamWrapper | ModelResponse:
        if stream or not messages:
            raise ValueError("the judge requires a non-streaming classification prompt")
        session_keys = ("litellm_session_id", "litellm_trace_id")
        self.sent.append(
            Recorded(
                model=model,
                messages=TypeAdapter(list[dict[str, JsonValue]]).validate_python(messages),
                response_format=kwargs["response_format"],
                timeout=kwargs["timeout"],
                metadata=kwargs["metadata"],
                proxy_server_request=kwargs["proxy_server_request"],
                turn_off_message_logging=kwargs["turn_off_message_logging"],
                session={key: kwargs[key] for key in session_keys if key in kwargs},
            )
        )
        if self.barrier is not None and len(self.sent) <= _CONCURRENT_TURNS:
            async with asyncio.timeout(5):
                _ = await self.barrier.wait()
        await asyncio.sleep(0)
        if self.cancel_first and len(self.sent) == 1:
            raise asyncio.CancelledError
        choices = [{"message": {"content": '{"tier":"SIMPLE"}'}}]
        return ModelResponse(choices=choices)


async def attempt(
    hook: PreRoutingStrategy, turn: Turn, request_kwargs: dict[str, JsonValue]
) -> Outcome:
    kwargs = request_kwargs.copy()
    name = "litellm_metadata" if "litellm_metadata" in kwargs else "metadata"
    metadata = ObservedMetadata(_KWARGS.validate_python(kwargs[name]))
    kwargs[name] = metadata
    outcome = Outcome(
        model=None, messages_kept=None, status=200, code=None, headers={}, request_kwargs={},
        decision=None, attributions=0,
    )
    try:
        response = await hook.async_pre_routing_hook(
            turn["model"], kwargs, turn["messages"], turn["input"]
        )
    except HTTPException as error:
        outcome["status"] = error.status_code
        outcome["code"] = Rejection.model_validate(error, from_attributes=True).code
    except asyncio.CancelledError:
        outcome["status"] = None
    else:
        if response is not None:
            routed = TypeAdapter(Routed).validate_json(response.model_dump_json())
            outcome["model"] = routed["model"]
            outcome["decision"] = routed["routing_decision"]
            outcome["messages_kept"] = routed["messages"] == turn["messages"]
    outcome["attributions"] = metadata.writes
    additional = headers.ensure_response_additional_headers({})
    headers.apply_quality_router_decision_headers(additional, kwargs)
    additional.update(headers.complexity_router_decision_headers(kwargs))
    outcome["headers"] = _HEADERS.validate_python(additional)
    outcome["request_kwargs"] = _KWARGS.validate_json(json.dumps(kwargs))
    return outcome


async def drive(router: RecordingRouter, cache: Cache, case: Input) -> Trace:
    outcomes: list[Outcome] = []
    turns = case["turns"]
    pin: Pin | None = None
    if case["mode"] == "concurrent":
        calls = [attempt(router, row, row["request_kwargs"]) for row in turns[:_CONCURRENT_TURNS]]
        outcomes.extend(await asyncio.gather(*calls))
        key = case.get("pin_key")
        if key is None:
            raise ValueError("concurrent turns need a pin key")
        pin = await cache.async_get_cache(key=key)
        if pin is None or len(router.sent) != _CONCURRENT_TURNS:
            raise ValueError("the overlapping calls must establish a shared pin")
        turns = turns[_CONCURRENT_TURNS:]
    for turn in turns:
        kwargs = turn["request_kwargs"]
        if case["mode"] == "attempts" and outcomes:
            kwargs = outcomes[-1]["request_kwargs"]
        outcomes.append(await attempt(router, turn, kwargs))
    return Trace(outcomes=outcomes, provider_requests=router.sent, pin=pin)


def run(input_value: Input) -> Trace:
    router = RecordingRouter(model_list=input_value["model_list"])
    router.sent = []
    router.cancel_first = input_value["mode"] == "cancel_first"
    router.barrier = (
        asyncio.Barrier(_CONCURRENT_TURNS) if input_value["mode"] == "concurrent" else None
    )
    return asyncio.run(drive(router, router.cache, input_value))
