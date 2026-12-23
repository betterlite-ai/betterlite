from collections.abc import Awaitable
from dataclasses import dataclass
from typing import Literal, TypeAlias

from betterlite._completion.arguments import TimeoutValues
from betterlite._completion.errors import raise_native_error
from betterlite._endpoints import CallPayload, CallValue, acall_native, call_native
from betterlite._interactions.runner import (
    Created,
    Headers,
    awaited,
    created,
    open_session,
    prepare,
    session,
    start,
)
from betterlite._interactions.stream import InteractionsStream
from betterlite._native import NativeInteractionsError
from betterlite.types.utils.base import ResponseObject

Timeout: TypeAlias = float | TimeoutValues | None
Flag: TypeAlias = bool | None


def create(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/interactions/main.py#L196
    model: str | None = None, agent: str | None = None,
    input: CallValue = None,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/interactions/main.py#L201
    tools: CallValue = None, system_instruction: str | None = None,
    generation_config: CallValue = None, stream: Flag = None, store: Flag = None,
    background: Flag = None, environment: CallValue = None,
    response_modalities: CallValue = None, response_format: CallValue = None,
    response_mime_type: str | None = None, previous_interaction_id: str | None = None,
    extra_headers: Headers = None, extra_body: CallValue = None, timeout: Timeout = None,
    custom_llm_provider: str | None = None, **kwargs: CallValue,
) -> Created | Awaitable[Created]:
    asynchronous = kwargs.pop("acreate_interaction", None) is True
    settings, payload = prepare({
        "model": model, "agent": agent, "input": input, "tools": tools,
        "system_instruction": system_instruction, "generation_config": generation_config,
        "stream": stream, "store": store, "background": background, "environment": environment,
        "response_modalities": response_modalities, "response_format": response_format,
        "response_mime_type": response_mime_type,
        "previous_interaction_id": previous_interaction_id,
        "extra_body": extra_body, "timeout": timeout, "custom_llm_provider": custom_llm_provider,
    }, extra_headers, kwargs)
    if asynchronous:
        return start(settings, payload)
    try:
        answer = session(settings).create(payload.text, payload.blobs)
    except NativeInteractionsError as failure:
        raise_native_error(failure)
    return created(answer)


async def acreate(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/interactions/main.py#L71
    model: str | None = None, agent: str | None = None,
    input: CallValue = None,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/interactions/main.py#L76
    tools: CallValue = None, system_instruction: str | None = None,
    generation_config: CallValue = None, stream: Flag = None, store: Flag = None,
    background: Flag = None, environment: CallValue = None,
    response_modalities: CallValue = None, response_format: CallValue = None,
    response_mime_type: str | None = None, previous_interaction_id: str | None = None,
    extra_headers: Headers = None, extra_body: CallValue = None, timeout: Timeout = None,
    custom_llm_provider: str | None = None, **kwargs: CallValue,
) -> Created:
    kwargs["acreate_interaction"] = True
    result = create(
        model, agent, input, tools, system_instruction, generation_config, stream, store,
        background, environment, response_modalities, response_format, response_mime_type,
        previous_interaction_id, extra_headers, extra_body, timeout, custom_llm_provider, **kwargs,
    )
    match result:
        case ResponseObject() | InteractionsStream():
            return result
        case object():
            return await result


Action: TypeAlias = Literal["get", "delete", "cancel"]


@dataclass(frozen=True, slots=True)
class Item:
    interaction_id: str
    headers: Headers
    timeout: Timeout
    provider: str | None

    def send(
        self, action: Action, kwargs: dict[str, CallValue],
    ) -> ResponseObject | Awaitable[ResponseObject]:
        asynchronous = kwargs.pop(f"a{action}_interaction", None) is True
        settings, payload = prepare({
            "interaction_id": self.interaction_id, "timeout": self.timeout,
            "custom_llm_provider": self.provider,
        }, self.headers, kwargs)
        if asynchronous:
            return _async_item(action, settings, payload)
        native = session(settings)
        methods = {"get": native.get, "delete": native.delete, "cancel": native.cancel}
        answer = call_native(methods[action], payload, NativeInteractionsError)
        return ResponseObject.model_validate(answer)


async def _async_item(action: Action, settings: str, payload: CallPayload) -> ResponseObject:
    native = await open_session(settings)
    methods = {"get": native.aget, "delete": native.adelete, "cancel": native.acancel}
    answer = await acall_native(methods[action], payload, NativeInteractionsError)
    return ResponseObject.model_validate(answer)


def get(
    interaction_id: str, extra_headers: Headers = None, timeout: Timeout = None,
    custom_llm_provider: str | None = None, **kwargs: CallValue,
) -> ResponseObject | Awaitable[ResponseObject]:
    item = Item(interaction_id, extra_headers, timeout, custom_llm_provider)
    return item.send("get", kwargs)


async def aget(
    interaction_id: str, extra_headers: Headers = None, timeout: Timeout = None,
    custom_llm_provider: str | None = None, **kwargs: CallValue,
) -> ResponseObject:
    kwargs["aget_interaction"] = True
    result = get(interaction_id, extra_headers, timeout, custom_llm_provider, **kwargs)
    return await awaited(result)


def delete(
    interaction_id: str, extra_headers: Headers = None, timeout: Timeout = None,
    custom_llm_provider: str | None = None, **kwargs: CallValue,
) -> ResponseObject | Awaitable[ResponseObject]:
    item = Item(interaction_id, extra_headers, timeout, custom_llm_provider)
    return item.send("delete", kwargs)


async def adelete(
    interaction_id: str, extra_headers: Headers = None, timeout: Timeout = None,
    custom_llm_provider: str | None = None, **kwargs: CallValue,
) -> ResponseObject:
    kwargs["adelete_interaction"] = True
    result = delete(interaction_id, extra_headers, timeout, custom_llm_provider, **kwargs)
    return await awaited(result)


def cancel(
    interaction_id: str, extra_headers: Headers = None, timeout: Timeout = None,
    custom_llm_provider: str | None = None, **kwargs: CallValue,
) -> ResponseObject | Awaitable[ResponseObject]:
    item = Item(interaction_id, extra_headers, timeout, custom_llm_provider)
    return item.send("cancel", kwargs)


async def acancel(
    interaction_id: str, extra_headers: Headers = None, timeout: Timeout = None,
    custom_llm_provider: str | None = None, **kwargs: CallValue,
) -> ResponseObject:
    kwargs["acancel_interaction"] = True
    result = cancel(interaction_id, extra_headers, timeout, custom_llm_provider, **kwargs)
    return await awaited(result)
