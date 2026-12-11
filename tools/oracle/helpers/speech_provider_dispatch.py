import asyncio
import json
from datetime import UTC, datetime
from typing import Literal, TypedDict, cast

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
    config: Literal["soniox", "deepgram"] | None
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
    config: Literal["soniox"]


class CallArguments(TypedDict):
    model: str
    audio_file: FileTypes | None
    optional_params: dict[str, JsonValue]
    litellm_params: dict[str, JsonValue]
    model_response: TranscriptionResponse
    timeout: float
    max_retries: int
    logging_obj: Logging
    api_key: str | None
    api_base: str | None
    client: HTTPHandler | AsyncHTTPHandler | None
    atranscription: bool
    headers: dict[str, str] | None
    provider_config: SonioxAudioTranscriptionConfig | None


def captured_response(
    client_kind: Literal["sync", "async", "none"],
    headers: dict[str, str],
) -> TranscriptionResponse:
    config_name: Literal["soniox"] = "soniox"
    payload: Capture = {
        "client": client_kind,
        "headers": headers,
        "config": config_name,
    }
    return TranscriptionResponse(text=json.dumps(payload))


class CapturingHandler(LiteLLMHandler):
    @override
    def _sync_audio_transcriptions(
        self,
        model: str,
        audio_file: FileTypes | None,
        optional_params: dict[str, JsonValue],
        litellm_params: dict[str, JsonValue],
        model_response: TranscriptionResponse,
        timeout: float,
        logging_obj: Logging,
        api_key: str | None,
        api_base: str | None,
        client: HTTPHandler | AsyncHTTPHandler | None,
        headers: dict[str, str],
        provider_config: SonioxAudioTranscriptionConfig,
    ) -> TranscriptionResponse:
        client_kind: Literal["sync", "async", "none"]
        match client:
            case HTTPHandler():
                client_kind = "sync"
            case AsyncHTTPHandler():
                client_kind = "async"
            case None:
                client_kind = "none"
        return captured_response(client_kind, headers)

    @override
    async def _async_audio_transcriptions(
        self,
        model: str,
        audio_file: FileTypes | None,
        optional_params: dict[str, JsonValue],
        litellm_params: dict[str, JsonValue],
        model_response: TranscriptionResponse,
        timeout: float,
        logging_obj: Logging,
        api_key: str | None,
        api_base: str | None,
        client: AsyncHTTPHandler | None,
        headers: dict[str, str],
        provider_config: SonioxAudioTranscriptionConfig,
    ) -> TranscriptionResponse:
        return self._sync_audio_transcriptions(
            model, audio_file, optional_params, litellm_params, model_response,
            timeout, logging_obj, api_key, api_base, client, headers, provider_config,
        )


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
    provider_config = (
        cast("SonioxAudioTranscriptionConfig | None", SonioxAudioTranscriptionConfig())  # type: ignore[no-untyped-call]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/soniox/audio_transcription/transformation.py#L61
        if input_value["config"] == "soniox"
        else None
    )
    handler = CapturingHandler()
    arguments: CallArguments = {
        "model": "soniox/soniox",
        "audio_file": None,
        "optional_params": optional_params,
        "litellm_params": litellm_params,
        "model_response": TranscriptionResponse(text=""),
        "timeout": 1.0,
        "max_retries": input_value["max_retries"],
        "logging_obj": logging,
        "api_key": "soniox-key",
        "api_base": "https://soniox.example",
        "client": client,
        "headers": headers,
        "atranscription": input_value["asynchronous"],
        "provider_config": provider_config,
    }
    pending = handler.audio_transcriptions(**arguments)  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/soniox/audio_transcription/handler.py#L111-L127
    result = asyncio.run(pending) if asyncio.iscoroutine(pending) else pending

    if result.text is None:
        raise RuntimeError("Soniox dispatch did not return captured pipeline values")
    captured = TypeAdapter(Capture).validate_json(result.text)
    return {
        "asynchronous": input_value["asynchronous"],
        "client": captured["client"],
        "headers": captured["headers"],
        "config": captured["config"],
        "max_retries": input_value["max_retries"],
        "pipeline_max_retries": None,
    }
