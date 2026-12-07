import asyncio
import json
from collections.abc import Coroutine, Mapping
from typing import Final, TypeAlias

from pydantic import JsonValue, TypeAdapter

import betterlite
from betterlite._completion.arguments import is_response_format_class, response_format_value
from betterlite._completion.errors import UnsupportedCallArgument, raise_native_error
from betterlite._endpoints.payload import REFUSED, CallValue, to_call_payload
from betterlite._endpoints.proxy import proxy_headers
from betterlite._endpoints.settings import read_settings
from betterlite._native import NativeResponsesError, NativeResponsesSession
from betterlite._responses.results import ResponsesAnswer, answer
from betterlite._settings.env import env_bool

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
HEADERS: Final[TypeAdapter[dict[str, str]]] = TypeAdapter(dict[str, str])
DROPPED: Final[tuple[str, ...]] = ("litellm_logging_obj",)
SETTINGS: Final[tuple[str, ...]] = (
    "api_key", "api_base", "openai_key", "drop_params", "modify_params",
)
ResultOrCoroutine: TypeAlias = ResponsesAnswer | Coroutine[None, None, ResponsesAnswer]


# the litellm_settings a Python process reads at call time, where the SDK decorator would read them
def session_settings() -> str:
    settings = read_settings(SETTINGS)
    auto_summary = betterlite.reasoning_auto_summary or env_bool("LITELLM_REASONING_AUTO_SUMMARY")
    wire: dict[str, JsonValue] = {
        "api_key": settings["api_key"],
        "api_base": settings["api_base"],
        "openai_key": settings["openai_key"],
        "drop_params": settings["drop_params"],
        "modify_params": settings["modify_params"],
        "reasoning_auto_summary": JSON.validate_python(auto_summary),
    }
    return json.dumps(wire)


# the three flags main.py pops before the request is built: one by truthiness, one as `is True`
def trusted_flags(kwargs: dict[str, CallValue]) -> dict[str, JsonValue]:
    trusted: dict[str, JsonValue] = {}
    skip_mcp = kwargs.pop("_skip_mcp_handler", None)
    if bool(skip_mcp):
        trusted["_skip_mcp_handler"] = JSON.validate_python(skip_mcp)
    if kwargs.pop("_require_encrypted_task_support", None) is True:
        trusted["_require_encrypted_task_support"] = True
    if bool(kwargs.pop("use_chat_completions_api", None)):
        trusted["use_chat_completions_api"] = True
    return trusted


# a text_format class becomes the response-format dict B905 converts; a dict stays as it is
def text_format_param(text_format: CallValue) -> CallValue:
    if text_format is None:
        return None
    if is_response_format_class(text_format):
        return response_format_value(text_format)
    return JSON.validate_python(text_format)


def header_map(value: CallValue) -> dict[str, str]:
    if value is None:
        return {}
    return HEADERS.validate_python(value)


# the caller's headers and the proxy's, with extra_headers winning over the `headers` kwarg
def merged_headers(extra_headers: CallValue, headers: CallValue) -> dict[str, str]:
    explicit = header_map(extra_headers)
    explicit_names = {name.lower() for name in explicit}
    merged = {
        name: value
        for name, value in header_map(headers).items()
        if name.lower() not in explicit_names
    }
    merged |= explicit
    merged |= proxy_headers()
    return merged


def payload_values(
    named: Mapping[str, CallValue],
    kwargs: Mapping[str, CallValue],
    trusted: Mapping[str, JsonValue],
) -> dict[str, CallValue]:
    body: dict[str, CallValue] = {
        name: value for name, value in named.items() if value is not None
    }
    headers = merged_headers(named.get("extra_headers"), kwargs.get("headers"))
    if headers:
        body["extra_headers"] = headers
    forwarded: dict[str, CallValue] = {
        name: value for name, value in kwargs.items() if name not in DROPPED
    }
    # the request envelope hides these from to_call_payload's own refusal, so they are checked here
    for name in REFUSED:
        if forwarded.get(name) is not None:
            raise UnsupportedCallArgument(name)
    return {"request": {**body, **forwarded}, "trusted": dict(trusted)}


# The (kind, value) answer as the object LiteLLM returns, or the exception it raises.
def execute(values: Mapping[str, CallValue]) -> ResponsesAnswer:
    payload, session = to_call_payload(values), NativeResponsesSession(session_settings())
    try:
        kind, value = session.responses(payload.text, payload.blobs)
    except NativeResponsesError as failure:
        raise_native_error(failure)
    return answer(kind, value)


async def execute_async(values: Mapping[str, CallValue]) -> ResponsesAnswer:
    payload = to_call_payload(values)
    session = await asyncio.to_thread(NativeResponsesSession, session_settings())
    try:
        kind, value = await session.aresponses(payload.text, payload.blobs)
    except NativeResponsesError as failure:
        raise_native_error(failure)
    return answer(kind, value)


async def execute_with_mcp(values: Mapping[str, CallValue]) -> ResponsesAnswer:
    payload = to_call_payload(values)
    session = await asyncio.to_thread(NativeResponsesSession, session_settings())
    try:
        kind, value = await session.aresponses_api_with_mcp(payload.text, payload.blobs)
    except NativeResponsesError as failure:
        raise_native_error(failure)
    return answer(kind, value)


def responses(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L1128-L1163
    input: CallValue,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L1129
    model: CallValue,
    include: CallValue = None,
    instructions: CallValue = None,
    max_output_tokens: CallValue = None,
    prompt: CallValue = None,
    metadata: CallValue = None,
    parallel_tool_calls: CallValue = None,
    previous_response_id: CallValue = None,
    reasoning: CallValue = None,
    store: CallValue = None,
    background: CallValue = None,
    stream: CallValue = None,
    temperature: CallValue = None,
    text: CallValue = None,
    text_format: CallValue = None,
    tool_choice: CallValue = None,
    tools: CallValue = None,
    top_p: CallValue = None,
    truncation: CallValue = None,
    user: CallValue = None,
    service_tier: CallValue = None,
    safety_identifier: CallValue = None,
    extra_headers: CallValue = None,
    extra_query: CallValue = None,
    extra_body: CallValue = None,
    timeout: CallValue = None,
    allowed_openai_params: CallValue = None,
    custom_llm_provider: CallValue = None,
    **kwargs: CallValue,
) -> ResultOrCoroutine:
    asynchronous = kwargs.pop("aresponses", None) is True
    named: dict[str, CallValue] = {
        "input": input, "model": model, "include": include, "instructions": instructions,
        "max_output_tokens": max_output_tokens, "prompt": prompt, "metadata": metadata,
        "parallel_tool_calls": parallel_tool_calls,
        "previous_response_id": previous_response_id, "reasoning": reasoning, "store": store,
        "background": background, "stream": stream, "temperature": temperature, "text": text,
        "text_format": text_format_param(text_format), "tool_choice": tool_choice,
        "tools": tools, "top_p": top_p, "truncation": truncation, "user": user,
        "service_tier": service_tier, "safety_identifier": safety_identifier,
        "extra_headers": extra_headers, "extra_query": extra_query, "extra_body": extra_body,
        "timeout": timeout, "allowed_openai_params": allowed_openai_params,
        "custom_llm_provider": custom_llm_provider,
    }
    values = payload_values(named, kwargs, trusted_flags(kwargs))
    if asynchronous:
        return execute_async(values)
    return execute(values)


# aresponses: the same call on the event loop, with no argument read before the await
async def aresponses(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L576-L612
    input: CallValue,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L577
    model: CallValue,
    include: CallValue = None,
    instructions: CallValue = None,
    max_output_tokens: CallValue = None,
    prompt: CallValue = None,
    metadata: CallValue = None,
    parallel_tool_calls: CallValue = None,
    previous_response_id: CallValue = None,
    reasoning: CallValue = None,
    store: CallValue = None,
    background: CallValue = None,
    stream: CallValue = None,
    temperature: CallValue = None,
    text: CallValue = None,
    text_format: CallValue = None,
    tool_choice: CallValue = None,
    tools: CallValue = None,
    top_p: CallValue = None,
    truncation: CallValue = None,
    user: CallValue = None,
    service_tier: CallValue = None,
    safety_identifier: CallValue = None,
    extra_headers: CallValue = None,
    extra_query: CallValue = None,
    extra_body: CallValue = None,
    timeout: CallValue = None,
    custom_llm_provider: CallValue = None,
    **kwargs: CallValue,
) -> ResponsesAnswer:
    pairs: list[tuple[str, CallValue]] = [
        ("input", input), ("model", model), ("include", include),
        ("instructions", instructions), ("max_output_tokens", max_output_tokens),
        ("prompt", prompt), ("metadata", metadata),
        ("parallel_tool_calls", parallel_tool_calls),
        ("previous_response_id", previous_response_id), ("reasoning", reasoning),
        ("store", store), ("background", background), ("stream", stream),
        ("temperature", temperature), ("text", text),
        ("text_format", text_format_param(text_format)), ("tool_choice", tool_choice),
        ("tools", tools), ("top_p", top_p), ("truncation", truncation), ("user", user),
        ("service_tier", service_tier), ("safety_identifier", safety_identifier),
        ("extra_headers", extra_headers), ("extra_query", extra_query),
        ("extra_body", extra_body), ("timeout", timeout),
        ("custom_llm_provider", custom_llm_provider),
    ]
    return await execute_async(payload_values(dict(pairs), kwargs, trusted_flags(kwargs)))


async def aresponses_api_with_mcp(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L157-L186
    input: CallValue,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/main.py#L158
    model: CallValue,
    include: CallValue = None,
    instructions: CallValue = None,
    max_output_tokens: CallValue = None,
    prompt: CallValue = None,
    metadata: CallValue = None,
    parallel_tool_calls: CallValue = None,
    previous_response_id: CallValue = None,
    reasoning: CallValue = None,
    store: CallValue = None,
    background: CallValue = None,
    stream: CallValue = None,
    temperature: CallValue = None,
    text: CallValue = None,
    tool_choice: CallValue = None,
    tools: CallValue = None,
    top_p: CallValue = None,
    truncation: CallValue = None,
    user: CallValue = None,
    extra_headers: CallValue = None,
    extra_query: CallValue = None,
    extra_body: CallValue = None,
    timeout: CallValue = None,
    custom_llm_provider: CallValue = None,
    **kwargs: CallValue,
) -> ResponsesAnswer:
    named: dict[str, CallValue] = {
        "input": input, "model": model, "include": include, "instructions": instructions,
        "max_output_tokens": max_output_tokens, "prompt": prompt,
        "metadata": metadata, "parallel_tool_calls": parallel_tool_calls,
        "previous_response_id": previous_response_id, "reasoning": reasoning,
        "store": store, "background": background, "stream": stream,
        "temperature": temperature, "text": text, "tool_choice": tool_choice,
        "tools": tools, "top_p": top_p, "truncation": truncation, "user": user,
        "extra_headers": extra_headers, "extra_query": extra_query,
        "extra_body": extra_body, "timeout": timeout,
        "custom_llm_provider": custom_llm_provider,
    }
    return await execute_with_mcp(payload_values(named, kwargs, trusted_flags(kwargs)))
