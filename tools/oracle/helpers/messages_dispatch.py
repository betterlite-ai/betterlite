from collections.abc import Callable, Mapping
from typing import Final, NotRequired, TypedDict, cast

import litellm
from litellm.messages import dispatch as messages_dispatch
from litellm.rust_bridge.catalog import RouteContext
from litellm.rust_bridge.messages.entrypoints import LiteLLMMessagesRequest
from litellm.rust_bridge.runtime import NoPythonImplementationError
from pydantic import JsonValue, TypeAdapter

litellm.suppress_debug_info = True

MESSAGES: Final = TypeAdapter(list[JsonValue])
REQUEST_FNS: Final = (cast(Callable[[tuple[JsonValue, ...], Mapping[str, JsonValue]], LiteLLMMessagesRequest], messages_dispatch._DISPATCH._native_request), cast(Callable[[LiteLLMMessagesRequest], RouteContext], messages_dispatch._context))  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rust_bridge/dispatch.py#L47-L58 https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/messages/dispatch.py#L83-L96
NATIVE_REQUEST, CONTEXT = REQUEST_FNS


class Request(TypedDict):
    model: str
    messages: list[JsonValue]
    max_tokens: int | None
    stream: bool
    api_base: NotRequired[str | None]
    custom_llm_provider: NotRequired[str | None]


class Call(TypedDict):
    request: Request | None
    settings: NotRequired[dict[str, JsonValue]]
    forwarded: NotRequired[dict[str, JsonValue]]


class Input(TypedDict):
    call: Call


def handler_params(call: Call) -> dict[str, JsonValue]:
    request = call["request"]
    if request is None:
        return {}
    params: dict[str, JsonValue] = {
        "model": request["model"],
        "messages": MESSAGES.validate_python(request["messages"]),
        "max_tokens": request["max_tokens"],
        "stream": request["stream"],
        "api_base": request.get("api_base"),
        "custom_llm_provider": request.get("custom_llm_provider"),
    }
    forwarded = call.get("forwarded")
    if forwarded is not None:
        params.update(forwarded)
    return params


def request_view(request: LiteLLMMessagesRequest) -> dict[str, JsonValue]:
    return {
        "model": request.model,
        "messages": MESSAGES.validate_python(request.messages),
        "max_tokens": request.max_tokens,
        "stream": request.stream,
        "api_base": request.api_base,
        "custom_llm_provider": request.custom_llm_provider,
        "kwargs": dict(cast(Mapping[str, JsonValue], request.kwargs)),  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rust_bridge/messages/entrypoints.py#L20
    }


def context_view(context: RouteContext) -> dict[str, JsonValue]:
    return {
        "route": context.route.value,
        "provider": context.provider,
        "model": context.model,
    }


def run(input_value: Input) -> JsonValue:
    try:
        request = NATIVE_REQUEST((), handler_params(input_value["call"]))
    except NoPythonImplementationError as error:
        return {"refusal": str(error)}
    return {"request": request_view(request), "context": context_view(CONTEXT(request))}
