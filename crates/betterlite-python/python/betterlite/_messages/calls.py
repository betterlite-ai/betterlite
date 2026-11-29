import json
from collections.abc import Coroutine, Mapping
from typing import Final, TypeAlias

import betterlite
from pydantic import JsonValue, TypeAdapter

from betterlite._completion.errors import raise_native_error
from betterlite._endpoints.payload import CallValue, to_call_payload
from betterlite._endpoints.proxy import proxy_headers
from betterlite._endpoints.settings import read_settings
from betterlite._messages.stream import MessagesStream
from betterlite._native import NativeMessagesError, NativeMessagesSession, NativeMessagesStream

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
ANSWER: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
REQUIRED: Final[tuple[str, ...]] = ("model", "messages", "max_tokens", "stream")
OPTIONAL: Final[tuple[str, ...]] = (
    "metadata", "stop_sequences", "system", "temperature", "thinking", "tool_choice", "tools",
    "top_k", "top_p", "container", "api_base", "custom_llm_provider",
)
DROPPED: Final[tuple[str, ...]] = (
    "litellm_logging_obj", "_litellm_messages_presanitized", "is_async",
)
Result: TypeAlias = dict[str, JsonValue] | MessagesStream
ResultOrCoroutine: TypeAlias = Result | Coroutine[None, None, Result]


# the request half of the payload: every named argument the caller set, plus the defaulted ones
def request_body(named: Mapping[str, CallValue]) -> dict[str, JsonValue]:
    body: dict[str, JsonValue] = {}
    for name in REQUIRED:
        body[name] = JSON.validate_python(named[name])
    for name in OPTIONAL:
        value = named.get(name)
        if value is not None:
            body[name] = JSON.validate_python(value)
    return body


# the litellm_settings B1134 reads at call time, from the module attributes betterlite keeps
def call_settings() -> dict[str, JsonValue]:
    settings = read_settings(("max_tokens", "drop_params"))
    behavior: dict[str, JsonValue] = {
        "reasoning_auto_summary": JSON.validate_python(betterlite.reasoning_auto_summary),
        "drop_params": JSON.validate_python(settings["drop_params"]),
    }
    configured: dict[str, JsonValue] = {
        "use_chat_completions_url_for_anthropic_messages": JSON.validate_python(
            betterlite.use_chat_completions_url_for_anthropic_messages  # ast-grep-ignore: no-long-names
        ),
        "behavior": behavior,
    }
    default_max_tokens = settings["max_tokens"]
    if isinstance(default_max_tokens, int) and not isinstance(default_max_tokens, bool):
        configured["default_max_tokens"] = default_max_tokens
    return configured


# the session settings text: the key the caller or the module names, else the environment
def session_settings(api_key: str | None) -> str:
    key: JsonValue = api_key if api_key is not None else read_settings(("api_key",))["api_key"]
    return json.dumps({"api_key": key})


# litellm.api_base stands in only when the call names no base of its own
def call_api_base(api_base: str | None) -> str | None:
    if api_base is not None:
        return api_base
    configured = read_settings(("api_base",))["api_base"]
    return configured if isinstance(configured, str) else None


# proxy auth headers ride every family's request, after the caller's own headers
def merged_headers(value: CallValue) -> dict[str, CallValue]:
    headers: dict[str, CallValue] = {}
    match value:
        case dict() as given:
            headers.update(given)
        case Mapping() as given:
            headers.update({name: text for name, text in given.items()})
        case object():
            pass
    headers.update(proxy_headers())
    return headers


def payload_values(
    named: Mapping[str, CallValue], kwargs: Mapping[str, CallValue]
) -> dict[str, CallValue]:
    forwarded: dict[str, CallValue] = {}
    for name, value in kwargs.items():
        if name not in DROPPED:
            forwarded[name] = value
    forwarded["extra_headers"] = merged_headers(forwarded.get("extra_headers"))
    return {
        "request": request_body(named),
        "settings": call_settings(),
        "forwarded": forwarded,
        "client": named.get("client"),
    }


# The (kind, value) answer: a stream object, or the response body as the dict LiteLLM returns.
def answer(kind: str, value: str | NativeMessagesStream) -> Result:
    if kind == "stream" and isinstance(value, NativeMessagesStream):
        return MessagesStream(value)
    if kind == "response" and isinstance(value, str):
        return ANSWER.validate_json(value)
    raise RuntimeError(f"messages answered an unknown result {kind!r}")


def execute(values: Mapping[str, CallValue], api_key: str | None) -> Result:
    payload = to_call_payload(values)
    session = NativeMessagesSession(session_settings(api_key))
    try:
        kind, value = session.messages(payload.text, payload.blobs)
    except NativeMessagesError as failure:
        raise_native_error(failure)
    return answer(kind, value)


async def execute_async(values: Mapping[str, CallValue], api_key: str | None) -> Result:
    payload = to_call_payload(values)
    session = NativeMessagesSession(session_settings(api_key))
    try:
        kind, value = await session.amessages(payload.text, payload.blobs)
    except NativeMessagesError as failure:
        raise_native_error(failure)
    return answer(kind, value)


async def anthropic_messages(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/handler.py#L228-L260
    max_tokens: int,
    messages: CallValue,
    model: str,
    metadata: CallValue = None,
    stop_sequences: CallValue = None,
    stream: bool | None = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/handler.py#L235
    system: CallValue = None,
    temperature: float | None = None,
    thinking: CallValue = None,
    tool_choice: CallValue = None,
    tools: CallValue = None,
    top_k: int | None = None,
    top_p: float | None = None,
    api_key: str | None = None,
    api_base: str | None = None,
    client: CallValue = None,
    custom_llm_provider: str | None = None,
    **kwargs: CallValue,
) -> Result:
    named: dict[str, CallValue] = {
        "max_tokens": max_tokens, "messages": messages, "model": model, "metadata": metadata,
        "stop_sequences": stop_sequences, "stream": stream, "system": system,
        "temperature": temperature, "thinking": thinking, "tool_choice": tool_choice,
        "tools": tools, "top_k": top_k, "top_p": top_p, "client": client,
        "api_base": call_api_base(api_base), "custom_llm_provider": custom_llm_provider,
        # the async wrapper has no container parameter, and LiteLLM forwards the one in kwargs
        "container": kwargs.pop("container", None),
    }
    return await execute_async(payload_values(named, kwargs), api_key)


def anthropic_messages_handler(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/handler.py#L423-L445
    max_tokens: int,
    messages: CallValue,
    model: str,
    metadata: CallValue = None,
    stop_sequences: CallValue = None,
    stream: bool | None = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/messages/handler.py#L429
    system: CallValue = None,
    temperature: float | None = None,
    thinking: CallValue = None,
    tool_choice: CallValue = None,
    tools: CallValue = None,
    top_k: int | None = None,
    top_p: float | None = None,
    container: CallValue = None,
    api_key: str | None = None,
    api_base: str | None = None,
    client: CallValue = None,
    custom_llm_provider: str | None = None,
    **kwargs: CallValue,
) -> ResultOrCoroutine:
    asynchronous = kwargs.pop("is_async", False) is True
    if asynchronous:
        return anthropic_messages(
            max_tokens=max_tokens, messages=messages, model=model, metadata=metadata,
            stop_sequences=stop_sequences, stream=stream, system=system,
            temperature=temperature, thinking=thinking, tool_choice=tool_choice, tools=tools,
            top_k=top_k, top_p=top_p, api_key=api_key, api_base=api_base, client=client,
            custom_llm_provider=custom_llm_provider, container=container, **kwargs,
        )
    named: dict[str, CallValue] = {
        "max_tokens": max_tokens, "messages": messages, "model": model, "metadata": metadata,
        "stop_sequences": stop_sequences, "stream": stream, "system": system,
        "temperature": temperature, "thinking": thinking, "tool_choice": tool_choice,
        "tools": tools, "top_k": top_k, "top_p": top_p, "client": client,
        "api_base": call_api_base(api_base), "custom_llm_provider": custom_llm_provider,
        "container": container,
    }
    return execute(payload_values(named, kwargs), api_key)
