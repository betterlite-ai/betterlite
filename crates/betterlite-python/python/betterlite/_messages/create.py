from collections.abc import Coroutine, Sequence
from typing import TypeAlias

from pydantic import JsonValue
from typing_extensions import TypedDict, Unpack

from betterlite._endpoints.payload import CallValue
from betterlite._messages.calls import JSON, Result, anthropic_messages, anthropic_messages_handler
from betterlite.types.integrations.anthropic_cache_control_hook import CacheControlInjectionPoint

CreateResult: TypeAlias = Result | Coroutine[None, None, Result]


class _CommonKwargs(TypedDict, total=False):
    api_key: str | None
    api_base: str | None
    client: CallValue
    custom_llm_provider: str | None
    enable_prompt_caching: bool | None
    is_async: bool
    litellm_metadata: CallValue
    extra_headers: CallValue
    timeout: CallValue
    request_timeout: CallValue
    stream_timeout: CallValue
    provider_specific_header: CallValue
    max_retries: int


class MessageKwargs(_CommonKwargs, total=False):
    cache_control_injection_points: Sequence[CacheControlInjectionPoint | JsonValue] | None


class _HandlerKwargs(_CommonKwargs, total=False):
    cache_control_injection_points: JsonValue


def _handler_kwargs(kwargs: MessageKwargs) -> _HandlerKwargs:
    common: _CommonKwargs = kwargs
    normalized: _HandlerKwargs = {}
    if (points := kwargs.get("cache_control_injection_points")) is not None:
        items: list[CacheControlInjectionPoint | JsonValue] = list(points)
        normalized["cache_control_injection_points"] = JSON.validate_python(items)
    return {**common, **normalized}


async def acreate(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/anthropic_interface/messages/__init__.py#L27-L43
    max_tokens: int,
    messages: CallValue,
    model: str,
    metadata: CallValue = None,
    stop_sequences: CallValue = None,
    stream: bool | None = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/anthropic_interface/messages/__init__.py#L35
    system: CallValue = None,
    temperature: float | None = None,
    thinking: CallValue = None,
    tool_choice: CallValue = None,
    tools: CallValue = None,
    top_k: int | None = None,
    top_p: float | None = None,
    container: CallValue = None,
    **kwargs: Unpack[MessageKwargs],
) -> Result:
    return await anthropic_messages(
        max_tokens=max_tokens, messages=messages, model=model, metadata=metadata,
        stop_sequences=stop_sequences, stream=stream, system=system, temperature=temperature,
        thinking=thinking, tool_choice=tool_choice, tools=tools, top_k=top_k, top_p=top_p,
        container=container, **_handler_kwargs(kwargs),
    )


def create(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/anthropic_interface/messages/__init__.py#L86-L107
    max_tokens: int,
    messages: CallValue,
    model: str,
    metadata: CallValue = None,
    stop_sequences: CallValue = None,
    stream: bool | None = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/anthropic_interface/messages/__init__.py#L94
    system: CallValue = None,
    temperature: float | None = None,
    thinking: CallValue = None,
    tool_choice: CallValue = None,
    tools: CallValue = None,
    top_k: int | None = None,
    top_p: float | None = None,
    container: CallValue = None,
    **kwargs: Unpack[MessageKwargs],
) -> CreateResult:
    return anthropic_messages_handler(
        max_tokens=max_tokens, messages=messages, model=model, metadata=metadata,
        stop_sequences=stop_sequences, stream=stream, system=system, temperature=temperature,
        thinking=thinking, tool_choice=tool_choice, tools=tools, top_k=top_k, top_p=top_p,
        container=container, **_handler_kwargs(kwargs),
    )
