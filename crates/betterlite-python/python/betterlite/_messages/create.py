from collections.abc import Coroutine
from typing import TypeAlias

from pydantic import JsonValue
from typing_extensions import TypedDict, Unpack

from betterlite._endpoints.payload import CallValue
from betterlite._messages.calls import Result, anthropic_messages, anthropic_messages_handler

CreateResult: TypeAlias = Result | Coroutine[None, None, Result]


class MessageKwargs(TypedDict, total=False):
    api_key: str | None
    api_base: str | None
    cache_control_injection_points: list[JsonValue] | None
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
        container=container, **kwargs,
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
        container=container, **kwargs,
    )
