import asyncio
import json
from collections.abc import Sized
from typing import Final, Literal, Protocol, TypedDict, overload

from litellm.litellm_core_utils.streaming_handler import CustomStreamWrapper
from litellm.router import Router
from litellm.router_utils import add_retry_fallback_headers as headers
from litellm.types.router import PreRoutingHookResponse
from litellm.types.utils import ModelResponse
from pydantic import JsonValue, TypeAdapter
from starlette.exceptions import HTTPException
from typing_extensions import override

_KWARGS: Final = TypeAdapter(dict[str, JsonValue])
_HEADERS: Final = TypeAdapter(dict[str, str])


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
    surface: Literal["chat", "messages", "responses"]


class Outcome(TypedDict):
    model: str | None
    messages_kept: bool | None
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


class Trace(TypedDict):
    outcomes: list[Outcome]
    provider_requests: list[Recorded]


class PreRoutingHook(Protocol):
    async def async_pre_routing_hook(
        self,
        model: str,
        request_kwargs: dict[str, object],  # ast-grep-ignore: no-loose-types
        messages: list[dict[str, JsonValue]] | None,
        input_value: str | list[JsonValue] | None,
        /,
    ) -> PreRoutingHookResponse | None: ...


class RecordingRouter(Router):
    sent: list[Recorded]
    cancel_first: bool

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
        await asyncio.sleep(0)
        if self.cancel_first and len(self.sent) == 1:
            raise asyncio.CancelledError
        choices = [{"message": {"content": '{"tier":"SIMPLE"}'}}]
        return ModelResponse(choices=choices)


async def attempt(
    hook: PreRoutingHook, turn: Turn, request_kwargs: dict[str, JsonValue]
) -> Outcome:
    kwargs: dict[str, object] = dict(request_kwargs)  # ast-grep-ignore: no-loose-types
    outcome = Outcome(
        model=None, messages_kept=None, status=200, code=None, headers={}, request_kwargs={}
    )
    try:
        response = await hook.async_pre_routing_hook(
            turn["model"], kwargs, turn["messages"], turn["input"]
        )
    except HTTPException as error:
        outcome["status"] = error.status_code
    except asyncio.CancelledError:
        outcome["status"] = None
    else:
        if response is not None:
            routed = TypeAdapter(Routed).validate_json(response.model_dump_json())
            outcome["model"] = routed["model"]
            outcome["messages_kept"] = routed["messages"] == turn["messages"]
    additional = headers.ensure_response_additional_headers({})
    headers.apply_quality_router_decision_headers(additional, kwargs)
    additional.update(headers.complexity_router_decision_headers(kwargs))
    outcome["headers"] = _HEADERS.validate_python(additional)
    outcome["request_kwargs"] = _KWARGS.validate_json(json.dumps(kwargs))
    return outcome


async def drive(hook: PreRoutingHook, case: Input) -> list[Outcome]:
    outcomes: list[Outcome] = []
    for index, turn in enumerate(case["turns"]):
        if case["mode"] == "concurrent" and index == 1:
            calls = [attempt(hook, row, row["request_kwargs"]) for row in case["turns"][1:]]
            outcomes.extend(await asyncio.gather(*calls))
            break
        kwargs = turn["request_kwargs"]
        if case["mode"] == "attempts" and outcomes:
            kwargs = outcomes[-1]["request_kwargs"]
        outcomes.append(await attempt(hook, turn, kwargs))
    return outcomes


def run(input_value: Input) -> Trace:
    router = RecordingRouter(model_list=input_value["model_list"])
    router.sent = []
    router.cancel_first = input_value["mode"] == "cancel_first"
    outcomes = asyncio.run(drive(router, input_value))
    return Trace(outcomes=outcomes, provider_requests=router.sent)
