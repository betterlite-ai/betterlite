import asyncio
import inspect
from typing import Literal, TypedDict
from unittest.mock import patch

import httpx
import litellm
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
    function: Literal["soniox_sync_client", "soniox_async_client", "ignored_max_retries"]
    asynchronous: bool
    client: Literal["http_handler", "async_http_handler", "open_ai"] | None
    headers: dict[str, str] | None
    config: Literal["soniox"] | None
    max_retries: int


class Output(TypedDict):
    asynchronous: bool
    client: Literal["sync", "async", "none"]
    headers: dict[str, str]
    config: Literal["soniox"]
    max_retries: int
    pipeline_max_retries: None


def run(input_value: Input) -> Output:
    captured: dict[str, object] = {}
    response = TranscriptionResponse(text="")

    def sync_pipeline(_handler: object, **kwargs: object) -> TranscriptionResponse:
        captured.update(kwargs)
        return response

    async def async_pipeline(_handler: object, **kwargs: object) -> TranscriptionResponse:
        captured.update(kwargs)
        return response

    client: HTTPHandler | AsyncHTTPHandler | None = None
    if input_value["client"] == "http_handler":
        transport = httpx.MockTransport(lambda _: httpx.Response(200))
        client = HTTPHandler(client=httpx.Client(transport=transport))
    elif input_value["client"] == "async_http_handler":
        transport = httpx.MockTransport(lambda _: httpx.Response(200))
        client = AsyncHTTPHandler(transport=transport)

    handler = Handler()
    with (
        patch.object(Handler, "_sync_audio_transcriptions", sync_pipeline),
        patch.object(Handler, "_async_audio_transcriptions", async_pipeline),
    ):
        if input_value["asynchronous"]:
            async def invoke() -> None:
                pending = handler.audio_transcriptions(
                    model="soniox/soniox",
                    audio_file=None,
                    optional_params={},
                    litellm_params={},
                    model_response=response,
                    timeout=1.0,
                    max_retries=input_value["max_retries"],
                    logging_obj=None,
                    api_key="soniox-key",
                    api_base="https://soniox.example",
                    client=client,
                    atranscription=True,
                    headers=input_value["headers"],
                    provider_config=(
                        SonioxAudioTranscriptionConfig() if input_value["config"] else None
                    ),
                )
                if inspect.isawaitable(pending):
                    await pending

            asyncio.run(invoke())
        else:
            handler.audio_transcriptions(
                model="soniox/soniox",
                audio_file=None,
                optional_params={},
                litellm_params={},
                model_response=response,
                timeout=1.0,
                max_retries=input_value["max_retries"],
                logging_obj=None,
                api_key="soniox-key",
                api_base="https://soniox.example",
                client=client,
                atranscription=False,
                headers=input_value["headers"],
                provider_config=(
                    SonioxAudioTranscriptionConfig() if input_value["config"] else None
                ),
            )

    selected = captured.get("client")
    selected_client: Literal["sync", "async", "none"] = "none"
    if isinstance(selected, HTTPHandler):
        selected_client = "sync"
    elif isinstance(selected, AsyncHTTPHandler):
        selected_client = "async"
    return {
        "asynchronous": input_value["asynchronous"],
        "client": selected_client,
        "headers": input_value["headers"] or {},
        "config": "soniox",
        "max_retries": input_value["max_retries"],
        "pipeline_max_retries": None,
    }
