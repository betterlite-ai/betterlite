from types import SimpleNamespace
from typing import Final, NotRequired, Protocol, TypedDict, cast

import litellm
import litellm.main
from litellm.llms.anthropic.pass_through.adapters.handler import (
    LiteLLMMessagesToCompletionTransformationHandler,
)
from litellm.llms.anthropic.pass_through.messages import handler as messages_module
from litellm.llms.anthropic.pass_through.responses_adapters.handler import (
    LiteLLMMessagesToResponsesAPIHandler,
)
from litellm.utils import ProviderConfigManager
from pydantic import JsonValue

litellm.suppress_debug_info = True


class Request(TypedDict):
    model: str
    messages: list[dict[str, JsonValue]]
    max_tokens: int
    stream: bool
    metadata: NotRequired[JsonValue]
    stop_sequences: NotRequired[list[str] | None]
    system: NotRequired[str | list[JsonValue] | None]
    temperature: NotRequired[float | None]
    thinking: NotRequired[dict[str, JsonValue] | None]
    tool_choice: NotRequired[dict[str, JsonValue] | None]
    tools: NotRequired[list[dict[str, JsonValue]] | None]
    top_k: NotRequired[int | None]
    top_p: NotRequired[float | None]
    container: NotRequired[dict[str, JsonValue] | None]
    api_base: NotRequired[str | None]
    custom_llm_provider: NotRequired[str | None]
    presanitized: NotRequired[bool]


class Call(TypedDict):
    request: Request
    settings: NotRequired[dict[str, JsonValue]]
    forwarded: NotRequired[dict[str, JsonValue]]


class Resolution(TypedDict):
    model: str
    provider: str
    api_base: NotRequired[str | None]


class Selection(TypedDict):
    uses_provider_api_base: NotRequired[bool]


class Input(TypedDict):
    call: Call
    resolution: Resolution
    selector: NotRequired[Selection | None]
    bridges: NotRequired[dict[str, str | None]]


class HandlerFn(Protocol):
    def __call__(self, **kwargs: JsonValue) -> JsonValue: ...


HANDLER: Final[HandlerFn] = cast(HandlerFn, messages_module.anthropic_messages_handler)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/handler.py#L423-L675


class Flag:
    def __init__(self, *, value: bool) -> None:
        self._value = value

    def __call__(self, **_unused: JsonValue) -> bool:
        return self._value


class Resolve:
    def __init__(self, resolution: Resolution) -> None:
        self._resolution = resolution

    def __call__(
        self,
        model: str,
        custom_llm_provider: str | None,
        api_base: str | None,
        api_key: str | None,
    ) -> tuple[str, str, str | None, str | None]:
        del model, custom_llm_provider, api_base, api_key
        resolution = self._resolution
        return (resolution["model"], resolution["provider"], None, resolution.get("api_base"))


class ScriptedSelector:
    def __init__(self, selection: Selection | None) -> None:
        self._selection = selection

    def __call__(self, model: str, provider: JsonValue) -> SimpleNamespace | None:
        del model, provider
        selection = self._selection
        if selection is None:
            return None
        uses = selection.get("uses_provider_api_base") is True
        return SimpleNamespace(uses_get_llm_provider_api_base=Flag(value=uses))


class BridgeCheck:
    def __init__(self, bridges: dict[str, str | None] | None) -> None:
        self._bridges = bridges

    def __call__(
        self, model: str, custom_llm_provider: str | None
    ) -> tuple[dict[str, JsonValue], None]:
        del custom_llm_provider
        bridges = self._bridges
        mode = None if bridges is None else bridges.get(model)
        return ({"mode": mode}, None)


NAMED_PARAMETERS: Final[frozenset[str]] = frozenset(
    {
        "_is_async", "api_base", "api_key", "client", "custom_llm_provider", "max_tokens",
        "messages", "metadata", "model", "stop_sequences", "stream", "system", "temperature",
        "thinking", "tool_choice", "tools", "top_k", "top_p",
    }
)


def forward_view(params: dict[str, JsonValue]) -> dict[str, JsonValue]:
    extras = {key: value for key, value in params.items() if key not in NAMED_PARAMETERS}
    return {
        "model": params["model"],
        "max_tokens": params["max_tokens"],
        "messages": params["messages"],
        "metadata": params.get("metadata"),
        "stop_sequences": params.get("stop_sequences"),
        "stream": params["stream"],
        "system": params.get("system"),
        "temperature": params.get("temperature"),
        "thinking": params.get("thinking"),
        "tool_choice": params.get("tool_choice"),
        "tools": params.get("tools"),
        "top_k": params.get("top_k"),
        "top_p": params.get("top_p"),
        "api_base": params.get("api_base"),
        "custom_llm_provider": params["custom_llm_provider"],
        "is_async": params["_is_async"],
        "kwargs": extras,
    }


class Bridge:
    def __init__(self, route: str) -> None:
        self._route = route

    def __call__(self, **params: JsonValue) -> JsonValue:
        call = forward_view(params)
        route = self._route
        return {"route": route, "call": call}


def native_view(params: dict[str, JsonValue]) -> dict[str, JsonValue]:
    return {
        "model": params["model"],
        "params": params["anthropic_messages_optional_request_params"],
        "is_async": params["_is_async"],
        "api_base": params["api_base"],
        "stream": params["stream"],
        "custom_llm_provider": params["custom_llm_provider"],
        "messages": params["messages"],
        "kwargs": params["kwargs"],
    }


def native_call(**params: JsonValue) -> JsonValue:
    native = native_view(params)
    return {"route": "native", "native": native}


def handler_call(call: Call) -> dict[str, JsonValue]:
    request = call["request"]
    stop_sequences = request.get("stop_sequences")
    tools = request.get("tools")
    params: dict[str, JsonValue] = {
        "max_tokens": request["max_tokens"], "messages": list[JsonValue](request["messages"]),
        "model": request["model"], "stream": request["stream"],
        "metadata": request.get("metadata"),
        "stop_sequences": None if stop_sequences is None else list[JsonValue](stop_sequences),
        "system": request.get("system"), "temperature": request.get("temperature"),
        "thinking": request.get("thinking"), "tool_choice": request.get("tool_choice"),
        "tools": None if tools is None else list[JsonValue](tools), "top_k": request.get("top_k"),
        "top_p": request.get("top_p"), "container": request.get("container"),
        "api_base": request.get("api_base"),
        "custom_llm_provider": request.get("custom_llm_provider"),
    }
    forwarded = call.get("forwarded")
    if forwarded is not None:
        params.update(forwarded)
    if request.get("presanitized") is True:
        params["_litellm_messages_presanitized"] = True
    return params


def selection_setting(call: Call) -> bool:
    settings = call.get("settings")
    if settings is None:
        return False
    return settings.get("use_chat_completions_url_for_anthropic_messages") is True


def run(input_value: Input) -> JsonValue:
    call = input_value["call"]
    resolution = input_value["resolution"]
    selector = ScriptedSelector(input_value.get("selector"))
    checker = BridgeCheck(input_value.get("bridges"))
    configs = ProviderConfigManager
    responses_class = LiteLLMMessagesToResponsesAPIHandler
    chat_class = LiteLLMMessagesToCompletionTransformationHandler
    http = messages_module.base_llm_http_handler
    responses = Bridge("responses")
    chat = Bridge("chat")
    litellm.get_llm_provider = Resolve(resolution)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/handler.py#L498-L503
    litellm.main.responses_api_bridge_check = checker  # type: ignore[assignment]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/handler.py#L51-L54
    configs.get_provider_anthropic_messages_config = selector  # type: ignore[method-assign,assignment]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/handler.py#L564-L580
    responses_class.anthropic_messages_handler = responses  # type: ignore[method-assign,assignment]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/handler.py#L586-L606
    chat_class.anthropic_messages_handler = chat  # type: ignore[method-assign,assignment]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/handler.py#L612-L632
    http.anthropic_messages_handler = native_call  # type: ignore[method-assign,assignment]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/handler.py#L661-L675
    litellm.use_chat_completions_url_for_anthropic_messages = selection_setting(call)
    return HANDLER(**handler_call(call))
