import json
from collections.abc import Mapping, Sequence
from typing import Final, NoReturn, Protocol, runtime_checkable

from pydantic import TypeAdapter
from typing_extensions import NotRequired, TypedDict

from betterlite._completion.errors import UnsupportedCallArgument, raise_native_error
from betterlite._endpoints.payload import CallPayload, CallValue, to_call_payload
from betterlite._endpoints.runner import AsyncNativeCall
from betterlite._endpoints.settings import read_settings
from betterlite._native import NativeRealtimeError, NativeRealtimeSession
from betterlite._settings.cost import cost_discount_config, cost_margin_config, model_cost
from betterlite.types.realtime import (
    RealtimeClientSecretResponse,
)
from betterlite.types.realtime import (
    RealtimeTranscriptionSessionResponse as TranscriptionResponse,
)

# pyright exports a name listed here, so _arealtime may be imported outside this module
__all__ = [
    "BaseLLMException",
    "MaskedHTTPStatusError",
    "_arealtime",
    "acreate_realtime_client_secret",
    "acreate_realtime_transcription_session",
    "arealtime_calls",
]

# the betterlite module globals the Rust session resolves its settings from
SETTINGS: Final[tuple[str, ...]] = (
    "api_base",
    "api_key",
    "api_version",
    "azure_key",
    "openai_key",
    "organization",
    "vertex_location",
    "vertex_project",
)
HOISTED: Final[tuple[str, ...]] = ("client", "logger_fn", "shared_session")


class Failure(TypedDict):
    type: str
    message: str


class HttpFailure(Failure):
    status_code: int
    headers: NotRequired[dict[str, str]]


FAILURE: Final[TypeAdapter[Failure]] = TypeAdapter(Failure)
HTTP_FAILURE: Final[TypeAdapter[HttpFailure]] = TypeAdapter(HttpFailure)


# LiteLLM's BaseLLMException and MaskedHTTPStatusError, the class of every realtime HTTP failure
class RealtimeEndpointError(Exception):
    status_code: int
    message: str
    headers: dict[str, str] | None

    def __init__(
        self, status_code: int, message: str, headers: dict[str, str] | None = None
    ) -> None:
        self.status_code = status_code
        self.message = message
        self.headers = headers
        super().__init__(message)


class BaseLLMException(RealtimeEndpointError):  # noqa: N818  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/base_llm/chat/transformation.py#L41
    ...


class MaskedHTTPStatusError(RealtimeEndpointError):
    ...


# Both classes are missing from the shared table; every other type stays with raise_native_error.
def raise_realtime_error(error: NativeRealtimeError) -> NoReturn:
    failure = FAILURE.validate_json(str(error))
    match failure["type"]:
        case "BaseLLMException":
            http = HTTP_FAILURE.validate_json(str(error))
            raise BaseLLMException(
                http["status_code"], http["message"], http.get("headers")
            ) from error
        case "MaskedHTTPStatusError":
            http = HTTP_FAILURE.validate_json(str(error))
            raise MaskedHTTPStatusError(
                http["status_code"], http["message"], http.get("headers")
            ) from error
        case "ValueError":
            raise ValueError(failure["message"]) from error
        case object():
            raise_native_error(error)


# the call's cost settings; Rust reads the six callback lists, _async_success_callback too
def realtime_session(dynamic_callbacks: CallValue = None) -> NativeRealtimeSession:
    settings = {
        "litellm_settings": read_settings(SETTINGS),
        "cost": {
            "model_cost": model_cost,
            "cost_discount_config": cost_discount_config,
            "cost_margin_config": cost_margin_config,
        },
    }
    return NativeRealtimeSession(json.dumps(settings), dynamic_callbacks)


# Python objects cannot cross into Rust, so they are refused; the rest travel under "arguments"
def realtime_payload(values: Mapping[str, CallValue]) -> CallPayload:
    arguments: dict[str, CallValue] = dict(values)
    hoisted: dict[str, CallValue] = {
        name: arguments.pop(name, None) for name in HOISTED
    }
    return to_call_payload({"arguments": arguments, **hoisted})


# fastapi's WebSocket and Starlette's receive_text, send_text and close: the shape Rust receives
@runtime_checkable
class RealtimeWebSocket(Protocol):
    async def receive_text(self) -> str: ...
    async def send_text(self, data: str) -> None: ...
    async def close(self, code: int, reason: str | None = None) -> None: ...


class RealtimeScope(TypedDict, total=False):
    headers: Sequence[tuple[bytes, bytes]]


SCOPE: Final[TypeAdapter[RealtimeScope]] = TypeAdapter(RealtimeScope)


# fastapi's WebSocket carries the ASGI scope, and one attribute is all _arealtime reads from it
@runtime_checkable
class ScopedWebSocket(RealtimeWebSocket, Protocol):
    scope: RealtimeScope


# B2457 reads OpenAI-Beta from the client's raw scope; a websocket without one sends none
def scope_headers(websocket: RealtimeWebSocket) -> list[tuple[str, str]]:
    match websocket:
        case ScopedWebSocket():
            headers = SCOPE.validate_python(websocket.scope).get("headers")
            if headers is None:
                return []
            return [
                (name.decode("latin-1"), value.decode("latin-1"))
                for name, value in headers
            ]
        case object():
            return []


async def realtime_answer(method: AsyncNativeCall, payload: CallPayload) -> str:
    try:
        return await method(payload.text, payload.blobs)
    except NativeRealtimeError as failure:
        raise_realtime_error(failure)


async def acreate_realtime_client_secret(
    model: str | None = None,
    session: Mapping[str, CallValue] | None = None,
    expires_after: Mapping[str, CallValue] | None = None,
    timeout: float | None = None,  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/realtime_api/main.py#L128-L183
    **kwargs: CallValue,
) -> RealtimeClientSecretResponse:
    values: dict[str, CallValue] = {"model": model, "timeout": timeout, **kwargs}
    if session is not None:
        values["session"] = dict(session)
    if expires_after is not None:
        values["expires_after"] = dict(expires_after)
    answer = await realtime_answer(
        realtime_session().aclient_secret, realtime_payload(values)
    )
    return RealtimeClientSecretResponse.model_validate_json(answer)


# ast-grep-ignore: no-long-names
async def acreate_realtime_transcription_session(
    model: str | None = None,
    transcription_session: Mapping[str, CallValue] | None = None,
    timeout: float | None = None,  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/realtime_api/main.py#L189-L264
    **kwargs: CallValue,
) -> TranscriptionResponse:
    values: dict[str, CallValue] = {
        "model": model,
        "transcription_session": (
            dict(transcription_session) if transcription_session is not None else None
        ),
        "timeout": timeout,
        **kwargs,
    }
    return TranscriptionResponse.model_validate_json(
        await realtime_answer(
            realtime_session().atranscription_session, realtime_payload(values)
        )
    )


async def arealtime_calls(
    openai_ephemeral_key: str,
    sdp_body: bytes,
    model: str | None = None,
    session: Mapping[str, CallValue] | None = None,
    timeout: float | None = None,  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/realtime_api/main.py#L270-L328
    **kwargs: CallValue,
) -> str:
    payload = realtime_payload(
        {
            "openai_ephemeral_key": openai_ephemeral_key,
            "model": model,
            "session": None if session is None else dict(session),
            "timeout": timeout,
            **kwargs,
        }
    )
    offer = CallPayload(text=payload.text, blobs=[*payload.blobs, sdp_body])
    return await realtime_answer(realtime_session().acalls, offer)


async def _arealtime(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/realtime_api/main.py#L349
    model: str,
    websocket: object,  # ast-grep-ignore: no-loose-types - an untyped caller can pass anything
    api_base: str | None = None,
    api_key: str | None = None,
    api_version: str | None = None,
    azure_ad_token: str | None = None,
    client: CallValue = None,
    timeout: float | None = None,  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/realtime_api/main.py#L349
    query_params: Mapping[str, str] | None = None,
    **kwargs: CallValue,
) -> None:
    match websocket:
        case RealtimeWebSocket():
            if client is not None:
                raise UnsupportedCallArgument("client")
            dynamic_callbacks = kwargs.pop("callbacks", None)
            values: dict[str, CallValue] = {
                "model": model,
                "api_base": api_base,
                "api_key": api_key,
                "api_version": api_version,
                "azure_ad_token": azure_ad_token,
                "query_params": None if query_params is None else dict(query_params),
                "timeout": timeout,
                **kwargs,
            }
            try:
                await realtime_session(dynamic_callbacks).arealtime(
                    realtime_payload(values).text,
                    websocket.receive_text,
                    websocket.send_text,
                    websocket.close,
                    scope_headers(websocket),
                )
            except NativeRealtimeError as failure:
                raise_realtime_error(failure)
        case object():
            raise UnsupportedCallArgument("websocket")
