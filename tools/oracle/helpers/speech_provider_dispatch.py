import asyncio
import inspect
import json
from collections.abc import Coroutine, Mapping
from datetime import datetime, timezone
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
    @override
    def audio_transcriptions(
        self, model: str, audio_file: FileTypes | None,
        optional_params: dict[str, JsonValue], litellm_params: dict[str, JsonValue],
        model_response: TranscriptionResponse, timeout: float, max_retries: int,
        logging_obj: Logging, api_key: str | None, api_base: str | None,
        client: HTTPHandler | AsyncHTTPHandler | None = None, atranscription: bool = False,
        headers: dict[str, str] | None = None,
        provider_config: SonioxAudioTranscriptionConfig | None = None,
    ) -> TranscriptionResponse | Coroutine[JsonValue, JsonValue, TranscriptionResponse]:
        arguments: dict[str, HandlerArgument] = {
            "model": model, "audio_file": audio_file,
            "optional_params": optional_params,
            "litellm_params": litellm_params,
            "model_response": model_response,
            "timeout": timeout, "max_retries": max_retries,
            "logging_obj": logging_obj,
            "api_key": api_key,
            "api_base": api_base,
            "client": client,
            "headers": headers or {},
            "provider_config": provider_config,
        }
        if atranscription is True:
            return self._async_audio_transcriptions(**arguments)
        return self._sync_audio_transcriptions(**arguments)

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


async def await_response(
    pending: Coroutine[JsonValue, JsonValue, TranscriptionResponse],
) -> TranscriptionResponse:
    response = await pending
    return TypeAdapter(TranscriptionResponse).validate_python(response)


def run(input_value: Input) -> Output:
    logging = Logging(
        model="soniox/soniox", messages=None, stream=False,
        call_type="audio_transcriptions", start_time=datetime.min.replace(tzinfo=timezone.utc),
        litellm_call_id="speech-provider-dispatch", function_id="speech-provider-dispatch",
    )  # type: ignore[no-untyped-call]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/litellm_core_utils/litellm_logging.py#L576-L608
    optional_params: dict[str, JsonValue] = {}
    litellm_params: dict[str, JsonValue] = {}

    client: HTTPHandler | AsyncHTTPHandler | None = None
    if input_value["client"] == "http_handler":
        client = HTTPHandler()
    elif input_value["client"] == "async_http_handler":
        client = AsyncHTTPHandler()

    handler = CapturingHandler()
    response = TranscriptionResponse(text="")
    pending = handler.audio_transcriptions(
        "soniox/soniox", None, optional_params, litellm_params, response, 1.0,
        input_value["max_retries"], logging, "soniox-key", "https://soniox.example",
        client, input_value["asynchronous"], input_value["headers"],
    )
    if input_value["asynchronous"] and inspect.isawaitable(pending):
        result = asyncio.run(await_response(pending))
    else:
        if inspect.isawaitable(pending):
            raise RuntimeError("synchronous Soniox dispatch returned an awaitable")
        result = pending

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
