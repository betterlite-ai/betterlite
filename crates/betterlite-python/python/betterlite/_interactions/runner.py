import asyncio
import json
from collections.abc import Awaitable, Mapping
from functools import lru_cache
from typing import Final, TypeAlias

from betterlite._completion.errors import raise_native_error
from betterlite._endpoints import (
    CallPayload,
    CallValue,
    proxy_headers,
    read_settings,
    to_call_payload,
)
from betterlite._interactions.stream import InteractionsStream
from betterlite._native import (
    NativeInteractionsError,
    NativeInteractionsSession,
    NativeInteractionsStream,
)
from betterlite.types.utils.base import ResponseObject

Created: TypeAlias = ResponseObject | InteractionsStream
Headers: TypeAlias = Mapping[str, str] | None

# Keep the poll registry alive between create and delete for the current settings.
session: Final = lru_cache(maxsize=1)(NativeInteractionsSession)


def prepare(
    values: dict[str, CallValue], headers: Headers, kwargs: dict[str, CallValue],
) -> tuple[str, CallPayload]:
    settings = read_settings(("api_key", "api_base", "vertex_project", "vertex_location"))
    for name, value in settings.items():
        if value is not None and kwargs.get(name) is None:
            kwargs[name] = value
    kwargs.pop("litellm_logging_obj", None)
    merged = {} if headers is None else dict(headers)
    merged.update(proxy_headers())
    values["extra_headers"] = merged
    for name in ("client", "shared_session", "logger_fn"):
        if name in kwargs:
            values[name] = kwargs.pop(name)
    if "interaction_id" not in values:
        for name in ("api_base", "api_key"):
            if name in kwargs:
                values[name] = kwargs.pop(name)
    values["kwargs"] = kwargs
    return json.dumps(settings), to_call_payload(values)


async def open_session(settings: str) -> NativeInteractionsSession:
    try:
        return await asyncio.to_thread(session, settings)
    except NativeInteractionsError as failure:
        raise_native_error(failure)


async def start(settings: str, payload: CallPayload) -> Created:
    native = await open_session(settings)
    try:
        answer = await native.acreate(payload.text, payload.blobs)
    except NativeInteractionsError as failure:
        raise_native_error(failure)
    return created(answer)


def created(answer: tuple[str, str | NativeInteractionsStream]) -> Created:
    match answer:
        case "response", str() as text:
            return ResponseObject.model_validate_json(text)
        case "stream", NativeInteractionsStream() as stream:
            return InteractionsStream(stream)
    raise TypeError("invalid native interaction response")


async def awaited(result: ResponseObject | Awaitable[ResponseObject]) -> ResponseObject:
    match result:
        case ResponseObject():
            return result
        case object():
            return await result
