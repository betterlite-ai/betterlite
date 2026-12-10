import asyncio
import inspect
from collections.abc import Awaitable, Callable
from typing import Literal, Protocol, TypedDict
from unittest.mock import patch

import httpx
import litellm
from pydantic import JsonValue
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.llms.custom_httpx.http_handler import AsyncHTTPHandler, HTTPHandler
from litellm.llms.soniox.audio_transcription.handler import (
    SonioxAudioTranscriptionHandler as Handler,
)
from litellm.llms.soniox.audio_transcription.transformation import (
    SonioxAudioTranscriptionConfig,
)
from litellm.types.utils import TranscriptionResponse

litellm.suppress_debug_info = True


class Input(TypedDict):
    asynchronous: bool
    client: Literal["http_handler", "async_http_handler", "open_ai"] | None
    headers: dict[str, str] | None
    max_retries: int


class Output(TypedDict):
    asynchronous: bool
    client: Literal["sync", "async", "none"]
    headers: dict[str, str]
    config: Literal["soniox"]
    max_retries: int
    pipeline_max_retries: None


class HandlerEntry(Protocol):
    @property
    def audio_transcriptions(
        self,
    ) -> Callable[..., TranscriptionResponse | Awaitable[TranscriptionResponse]]: ...


class NoLogging(Logging):
    def pre_call(self, *_args: JsonValue, **_kwargs: JsonValue) -> None:
        return None

    def post_call(self, *_args: JsonValue, **_kwargs: JsonValue) -> None:
        return None


def run(input_value: Input) -> Output:
    selected_client: Literal["sync", "async", "none"] = "none"
    selected_headers: dict[str, str] = {}
    response = TranscriptionResponse(text="")
    logging = NoLogging()
    optional_params: dict[str, JsonValue] = {}
    litellm_params: dict[str, JsonValue] = {}

    def response_for(_request: httpx.Request) -> httpx.Response:
        return httpx.Response(200)

    def record(client: HTTPHandler | AsyncHTTPHandler | None, headers: dict[str, str]) -> None:
        nonlocal selected_client, selected_headers
        name = client.__class__.__name__ if client is not None else ""
        if name == "HTTPHandler":
            selected_client = "sync"
        elif name == "AsyncHTTPHandler":
            selected_client = "async"
        selected_headers = headers

    def sync_pipeline(
        _handler: Handler,
        *,
        client: HTTPHandler | None,
        headers: dict[str, str],
        **_params: JsonValue | TranscriptionResponse | Logging | SonioxAudioTranscriptionConfig,
    ) -> TranscriptionResponse:
        record(client, headers)
        return response

    async def async_pipeline(
        _handler: Handler,
        *,
        client: AsyncHTTPHandler | None,
        headers: dict[str, str],
        **_params: JsonValue | TranscriptionResponse | Logging | SonioxAudioTranscriptionConfig,
    ) -> TranscriptionResponse:
        record(client, headers)
        return response

    client: HTTPHandler | AsyncHTTPHandler | None = None
    if input_value["client"] == "http_handler":
        client = HTTPHandler(client=httpx.Client(transport=httpx.MockTransport(response_for)))
    elif input_value["client"] == "async_http_handler":
        client = AsyncHTTPHandler(transport=httpx.MockTransport(response_for))

    handler: HandlerEntry = Handler()
    with (
        patch.object(Handler, "_sync_audio_transcriptions", sync_pipeline),
        patch.object(Handler, "_async_audio_transcriptions", async_pipeline),
    ):
        def invoke(asynchronous: bool) -> TranscriptionResponse | Awaitable[TranscriptionResponse]:
            return handler.audio_transcriptions(
                model="soniox/soniox", audio_file=None, optional_params=optional_params,
                litellm_params=litellm_params, model_response=response, timeout=1.0,
                max_retries=input_value["max_retries"], logging_obj=logging,
                api_key="soniox-key", api_base="https://soniox.example", client=client,
                atranscription=asynchronous, headers=input_value["headers"],
            )

        if input_value["asynchronous"]:
            async def invoke_async() -> None:
                pending = invoke(True)
                if inspect.isawaitable(pending):
                    await pending

            asyncio.run(invoke_async())
        else:
            invoke(False)

    return {
        "asynchronous": input_value["asynchronous"],
        "client": selected_client,
        "headers": selected_headers,
        "config": "soniox",
        "max_retries": input_value["max_retries"],
        "pipeline_max_retries": None,
    }
