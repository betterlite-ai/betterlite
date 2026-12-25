import asyncio
import json
from collections.abc import Awaitable, Callable, Mapping
from typing import Final, Literal, TypeAlias, TypeVar

from pydantic import BaseModel, JsonValue, TypeAdapter, ValidationError

from betterlite._endpoints.payload import CallValue, to_call_payload
from betterlite._endpoints.proxy import proxy_headers
from betterlite._endpoints.runner import (
    AsyncNativeCall,
    NativeCall,
    acall_native,
    call_native,
)
from betterlite._endpoints.settings import read_settings
from betterlite._native import NativeResponseLifecycleError, NativeResponseLifecycleSession
from betterlite._responses.results import ENVELOPE, RESPONSE, HiddenParams, stamp_provider
from betterlite.types.responses import DeleteResponseResult
from betterlite.types.responses.api_response import ResponsesAPIResponse

HEADERS: Final[TypeAdapter[dict[str, str]]] = TypeAdapter(dict[str, str])
DELETED: Final[TypeAdapter[DeleteResponseResult]] = TypeAdapter(DeleteResponseResult)
PAGE: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
RAW_BODY: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
SETTINGS: Final[tuple[str, ...]] = ("api_key", "api_base", "openai_key", "drop_params")
DROPPED: Final[tuple[str, ...]] = ("litellm_logging_obj",)
IDENTITY: Final[tuple[str, ...]] = (
    "api_base",
    "api_key",
    "ssl_verify",
    "litellm_call_id",
    "metadata",
    "litellm_metadata",
)
Operation: TypeAlias = Literal["get", "delete", "cancel", "list", "compact"]
# the reads never answer an awaitable, so the bound lets awaited narrow T out of the union
T = TypeVar("T", bound=BaseModel | dict[str, JsonValue])


# the litellm_settings one call reads at call time, where the SDK decorator would read them
def session_settings() -> str:
    settings = read_settings(SETTINGS)
    wire: dict[str, JsonValue] = {
        "api_key": settings["api_key"],
        "api_base": settings["api_base"],
        "openai_key": settings["openai_key"],
        "drop_params": settings["drop_params"],
    }
    return json.dumps(wire)


def native_session() -> NativeResponseLifecycleSession:
    settings = session_settings()
    return NativeResponseLifecycleSession(settings)


# building a session parses the catalog and the clients, so the event loop waits in a thread
async def async_session() -> NativeResponseLifecycleSession:
    settings = session_settings()
    return await asyncio.to_thread(NativeResponseLifecycleSession, settings)


# the caller's headers and the proxy's, as every family's request carries them
def request_headers(extra_headers: CallValue) -> dict[str, str] | None:
    headers: dict[str, str] = {}
    if extra_headers is not None:
        headers = HEADERS.validate_python(extra_headers)
    merged = {**headers, **proxy_headers()}
    if not merged:
        return None
    return merged


# the kwargs GenericLiteLLMParams reads for a get, list, delete or cancel's identity and transport
def read_values(
    named: Mapping[str, CallValue],
    kwargs: Mapping[str, CallValue],
) -> dict[str, CallValue]:
    values: dict[str, CallValue] = {
        name: value for name, value in named.items() if value is not None
    }
    for name in IDENTITY:
        if name in kwargs:
            values[name] = kwargs[name]
    return values


# delete and cancel hand litellm_params a nested map, never the top level's own copy
def write_values(
    named: Mapping[str, CallValue],
    kwargs: Mapping[str, CallValue],
) -> dict[str, CallValue]:
    values = read_values(named, kwargs)
    params: dict[str, CallValue] = {}
    for name in IDENTITY:
        if name in values:
            params[name] = values.pop(name)
    if params:
        values["params"] = params
    return values


# compact forwards every other keyword, since each one can be an optional request parameter
def compact_values(
    named: Mapping[str, CallValue],
    kwargs: Mapping[str, CallValue],
) -> dict[str, CallValue]:
    values = {name: value for name, value in named.items() if value is not None}
    forwarded = {name: value for name, value in kwargs.items() if name not in DROPPED}
    return {**values, **forwarded}


# ast-grep-ignore: no-one-line-functions - the record is parsed as its concrete type
def read_deleted(value: JsonValue) -> DeleteResponseResult:
    return DELETED.validate_python(value)


# ast-grep-ignore: no-one-line-functions - the page stays the JSON object LiteLLM returns
def read_page(value: JsonValue) -> dict[str, JsonValue]:
    return PAGE.validate_python(value)


def choose(session: NativeResponseLifecycleSession, operation: Operation) -> NativeCall:
    match operation:
        case "get":
            return session.get_response
        case "delete":
            return session.delete_response
        case "cancel":
            return session.cancel_response
        case "list":
            return session.list_input_items
        case "compact":
            return session.compact_response


def achoose(session: NativeResponseLifecycleSession, operation: Operation) -> AsyncNativeCall:
    methods: dict[Operation, AsyncNativeCall] = {
        "get": session.aget_response,
        "delete": session.adelete_response,
        "cancel": session.acancel_response,
        "list": session.alist_input_items,
        "compact": session.acompact_response,
    }
    return methods[operation]


def execute(
    operation: Operation,
    values: Mapping[str, CallValue],
    read: Callable[[JsonValue], T],
) -> T:
    payload = to_call_payload(values)
    answer = call_native(choose(native_session(), operation), payload, NativeResponseLifecycleError)
    return read(answer)


async def execute_async(
    operation: Operation,
    values: Mapping[str, CallValue],
    read: Callable[[JsonValue], T],
) -> T:
    payload = to_call_payload(values)
    session = await async_session()
    method = achoose(session, operation)
    answer = await acall_native(method, payload, NativeResponseLifecycleError)
    return read(answer)


# the sync twin answers a coroutine when its async keyword is set, and its result itself otherwise
def settled(
    operation: Operation,
    values: Mapping[str, CallValue],
    read: Callable[[JsonValue], T],
    *,
    asynchronous: bool,
) -> T | Awaitable[T]:
    match asynchronous:
        case True:
            return execute_async(operation, values, read)
        case False:
            return execute(operation, values, read)


async def awaited(pending: T | Awaitable[T]) -> T:
    match pending:
        case Awaitable():
            return await pending
        case object():
            return pending


# the provider stamp LiteLLM leaves beside the body, applied to a parsed answer
def stamped(response: ResponsesAPIResponse, hidden: HiddenParams | None) -> ResponsesAPIResponse:
    if hidden is not None:
        stamp_provider(response, hidden)
    return response


# the body and the provider stamp LiteLLM leaves on a get or cancel answer
def answered(value: JsonValue) -> ResponsesAPIResponse:
    envelope = ENVELOPE.validate_python(value)
    return stamped(RESPONSE.validate_python(envelope["response"]), envelope.get("hidden_params"))


# LiteLLM builds a compact body that failed validation with model_construct; None is _fields_set
def compact_answered(value: JsonValue) -> ResponsesAPIResponse:
    envelope = ENVELOPE.validate_python(value)
    raw = RAW_BODY.validate_python(envelope["response"])
    try:
        response = RESPONSE.validate_python(raw)
    except ValidationError:
        response = ResponsesAPIResponse.model_construct(None, **raw)  # type: ignore[arg-type]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/openai/responses/transformation.py#L979
    return stamped(response, envelope.get("hidden_params"))
