import asyncio
import json
from collections.abc import Mapping
from datetime import UTC, datetime
from typing import Literal, TypedDict

import litellm
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.llms.custom_httpx.http_handler import AsyncHTTPHandler, HTTPHandler
from litellm.llms.soniox.audio_transcription.handler import (
    SonioxAudioTranscriptionHandler as LiteLLMHandler,
)
from litellm.llms.soniox.audio_transcription.transformation import (
    SonioxAudioTranscriptionConfig,
)
from litellm.types.utils import FileTypes, TranscriptionResponse
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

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
    config: Literal["soniox"] | None
    max_retries: int
    pipeline_max_retries: None


class Capture(TypedDict):
    client: Literal["sync", "async", "none"]
    headers: dict[str, str]


HandlerArgument = (
    JsonValue | FileTypes | TranscriptionResponse | Logging
    | Mapping[str, str] | SonioxAudioTranscriptionConfig | HTTPHandler | AsyncHTTPHandler
)


def captured_response(
    client_kind: Literal["sync", "async", "none"], headers: dict[str, str],
) -> TranscriptionResponse:
    payload: Capture = {"client": client_kind, "headers": headers}
    return TranscriptionResponse(text=json.dumps(payload))


def synchronous_response(kwargs: dict[str, HandlerArgument]) -> TranscriptionResponse:
    client_kind: Literal["sync", "none"] = (
        "sync" if kwargs["client"] is not None else "none"
    )
    headers = TypeAdapter(dict[str, str]).validate_python(kwargs["headers"])
    return captured_response(client_kind, headers)


class CapturingHandler(LiteLLMHandler):
    async def dispatch(
        self,
        mode: Literal["sync", "async"],
        arguments: dict[str, HandlerArgument],
    ) -> TranscriptionResponse:
        if mode == "async":
            result = await self._async_audio_transcriptions(**arguments)
        else:
            result = self._sync_audio_transcriptions(**arguments)
        return result

    @override
    def _sync_audio_transcriptions(
        self,
        *_args: HandlerArgument,
        **kwargs: HandlerArgument,
    ) -> TranscriptionResponse:
        return synchronous_response(kwargs)

    @override
    async def _async_audio_transcriptions(
        self,
        *_args: HandlerArgument,
        **kwargs: HandlerArgument,
    ) -> TranscriptionResponse:
        client_kind: Literal["async", "none"] = (
            "async" if kwargs["client"] is not None else "none"
        )
        headers = TypeAdapter(dict[str, str]).validate_python(kwargs["headers"])
        return captured_response(client_kind, headers)


def run(input_value: Input) -> Output:
    logging = Logging(
        model="soniox/soniox", messages=None, stream=False,
        call_type="audio_transcriptions", start_time=datetime.min.replace(tzinfo=UTC),
        litellm_call_id="speech-provider-dispatch", function_id="speech-provider-dispatch",
    )
    optional_params: dict[str, JsonValue] = {}
    litellm_params: dict[str, JsonValue] = {}

    client: HTTPHandler | AsyncHTTPHandler | None = None
    if input_value["client"] == "http_handler":
        client = HTTPHandler()
    elif input_value["client"] == "async_http_handler":
        client = AsyncHTTPHandler()

    headers = input_value["headers"]
    if headers is None:
        headers = {}
    handler = CapturingHandler()
    response = TranscriptionResponse(text="")
    arguments: dict[str, HandlerArgument] = {
        "model": "soniox/soniox",
        "audio_file": None,
        "optional_params": optional_params,
        "litellm_params": litellm_params,
        "model_response": response,
        "timeout": 1.0,
        "max_retries": input_value["max_retries"],
        "logging_obj": logging,
        "api_key": "soniox-key",
        "api_base": "https://soniox.example",
        "client": client,
        "headers": headers,
    }
    mode: Literal["sync", "async"] = (
        "async" if input_value["asynchronous"] else "sync"
    )
    result = asyncio.run(handler.dispatch(mode, arguments))

    if result.text is None:
        raise RuntimeError("Soniox dispatch did not return captured pipeline values")
    captured = TypeAdapter(Capture).validate_json(result.text)
    return {
        "asynchronous": input_value["asynchronous"],
        "client": captured["client"],
        "headers": captured["headers"],
        "config": "soniox" if input_value["asynchronous"] else None,
        "max_retries": input_value["max_retries"],
        "pipeline_max_retries": None,
    }
