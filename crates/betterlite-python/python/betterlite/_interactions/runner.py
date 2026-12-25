import asyncio
import json
from collections.abc import Awaitable, Mapping
from threading import Lock
from typing import Final, Protocol, TypeAlias, runtime_checkable

from pydantic import JsonValue

import betterlite
from betterlite._completion.errors import raise_native_error
from betterlite._endpoints import CallPayload, CallValue, proxy_headers, read_settings
from betterlite._endpoints.payload import LOGGER_FN, REFUSED, to_call_payload
from betterlite._interactions.stream import InteractionsStream
from betterlite._native import (
    NativeInteractionsError,
    NativeInteractionsSession,
    NativeInteractionsStream,
)
from betterlite.types.utils.base import ResponseObject

Created: TypeAlias = ResponseObject | InteractionsStream
Headers: TypeAlias = Mapping[str, str] | None


# The package declares the Vertex target even when the caller hasn't set credentials.
class _VertexTarget(Protocol):
    vertex_project: str | None
    vertex_location: str | None


# Keep a single poll registry even when concurrent callers first use the same settings.
_SESSIONS: Final[dict[str, NativeInteractionsSession]] = {}
_SESSION_LOCK: Final = Lock()


def session(settings: str) -> NativeInteractionsSession:
    with _SESSION_LOCK:
        existing = _SESSIONS.get(settings)
        if existing is not None:
            return existing
        try:
            native = NativeInteractionsSession(settings)
        except NativeInteractionsError as failure:
            raise_native_error(failure)
        _SESSIONS.clear()
        _SESSIONS[settings] = native
        return native


@runtime_checkable
class VertexSettings(_VertexTarget, Protocol):
    vertex_credentials: JsonValue


def current_settings(source: _VertexTarget = betterlite) -> dict[str, JsonValue]:
    names = ("api_key", "api_base", "vertex_project", "vertex_location")
    match source:
        case VertexSettings() as module:
            try:
                return read_settings((*names, "vertex_credentials"))
            except AttributeError:
                # The shared table currently omits this optional module attribute.
                settings = read_settings(names)
                settings["vertex_credentials"] = module.vertex_credentials
                return settings
        case object():
            return read_settings(names)


def prepare(
    values: dict[str, CallValue], headers: Headers, kwargs: dict[str, CallValue],
) -> tuple[str, CallPayload]:
    settings = current_settings()
    for name in ("api_key", "api_base"):
        value = settings[name]
        if value is not None and kwargs.get(name) is None:
            kwargs[name] = value
    kwargs.pop("litellm_logging_obj", None)
    merged: dict[str, str] = {} if headers is None else dict(headers)
    merged.update(proxy_headers())
    values["extra_headers"] = merged
    for name in (*REFUSED, LOGGER_FN):
        if name in kwargs:
            values[name] = kwargs.pop(name)
    if "interaction_id" not in values:
        for name in ("api_base", "api_key"):
            if name in kwargs:
                values[name] = kwargs.pop(name)
    values["kwargs"] = kwargs
    return json.dumps(settings), to_call_payload(values)


async def open_session(settings: str) -> NativeInteractionsSession:
    loop = asyncio.get_running_loop()
    return await loop.run_in_executor(None, session, settings)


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
        case object():
            raise TypeError("invalid native interaction response")


async def awaited(result: ResponseObject | Awaitable[ResponseObject]) -> ResponseObject:
    match result:
        case ResponseObject():
            return result
        case object():
            return await result
