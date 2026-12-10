import asyncio
import inspect
import json
from collections.abc import Awaitable
from datetime import datetime
from typing import Literal, Protocol, TypedDict

import httpx
import litellm
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.llms.custom_httpx.http_handler import AsyncHTTPHandler, HTTPHandler
from litellm.llms.soniox.audio_transcription.handler import (
    SonioxAudioTranscriptionHandler as Handler,
)
from litellm.llms.soniox.audio_transcription.transformation import (
    SonioxAudioTranscriptionConfig,
)
from litellm.types.utils import TranscriptionResponse
from pydantic import JsonValue, TypeAdapter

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


class DispatchHandler(Protocol):
    def audio_transcriptions(
        self,
        model: str,
        audio_file: None,
        optional_params: dict[str, JsonValue],
        litellm_params: dict[str, JsonValue],
        model_response: TranscriptionResponse,
        timeout: float,
        max_retries: int,
        logging_obj: Logging,
        api_key: str,
        api_base: str,
        client: HTTPHandler | AsyncHTTPHandler | None,
        atranscription: bool,
        headers: dict[str, str] | None,
    ) -> TranscriptionResponse | Awaitable[TranscriptionResponse]: ...


def run(input_value: Input) -> Output:
    response = TranscriptionResponse(text="")
    logging = Logging(
        model="soniox/soniox", messages=None, stream=False,
        call_type="audio_transcriptions", start_time=datetime.now(),
        litellm_call_id="speech-provider-dispatch", function_id="speech-provider-dispatch",
    )  # noqa: E501  # type: ignore[no-untyped-call]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/litellm_core_utils/litellm_logging.py#L576-L608
    optional_params: dict[str, JsonValue] = {}
    litellm_params: dict[str, JsonValue] = {}

    def sync_pipeline(
        *,
        client: HTTPHandler | None,
        headers: dict[str, str],
        **_params: JsonValue | TranscriptionResponse | Logging | SonioxAudioTranscriptionConfig,
    ) -> TranscriptionResponse:
        client_kind: Literal["sync", "none"] = "sync" if client is not None else "none"
        payload = json.dumps({"client": client_kind, "headers": headers})
        return TranscriptionResponse(text=payload)

    async def async_pipeline(
        *,
        client: AsyncHTTPHandler | None,
        headers: dict[str, str],
        **_params: JsonValue | TranscriptionResponse | Logging | SonioxAudioTranscriptionConfig,
    ) -> TranscriptionResponse:
        client_kind: Literal["async", "none"] = "async" if client is not None else "none"
        payload = json.dumps({"client": client_kind, "headers": headers})
        return TranscriptionResponse(text=payload)

    client: HTTPHandler | AsyncHTTPHandler | None = None
    if input_value["client"] == "http_handler":
        client = HTTPHandler(
            client=httpx.Client(transport=httpx.MockTransport(lambda _request: httpx.Response(200)))
        )
    elif input_value["client"] == "async_http_handler":
        client = AsyncHTTPHandler(
            transport=httpx.MockTransport(lambda _request: httpx.Response(200))
        )

    handler = Handler()
    handler._sync_audio_transcriptions = sync_pipeline  # noqa: E501  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/soniox/audio_transcription/handler.py#L358-L384
    handler._async_audio_transcriptions = async_pipeline  # noqa: E501  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/soniox/audio_transcription/handler.py#L589-L615
    dispatch_handler: DispatchHandler = handler

    def invoke(asynchronous: bool) -> TranscriptionResponse | Awaitable[TranscriptionResponse]:
        return dispatch_handler.audio_transcriptions(
            model="soniox/soniox", audio_file=None, optional_params=optional_params,
            litellm_params=litellm_params, model_response=response, timeout=1.0,
            max_retries=input_value["max_retries"], logging_obj=logging,
            api_key="soniox-key", api_base="https://soniox.example", client=client,
            atranscription=asynchronous, headers=input_value["headers"],
        )

    if input_value["asynchronous"]:
        async def invoke_async() -> TranscriptionResponse:
            pending = invoke(True)
            if inspect.isawaitable(pending):
                return await pending
            return pending

        result = asyncio.run(invoke_async())
    else:
        result = invoke(False)
        if inspect.isawaitable(result):
            raise RuntimeError("synchronous Soniox dispatch returned an awaitable")

    if not result.text:
        raise RuntimeError("Soniox dispatch did not return captured pipeline values")
    captured = TypeAdapter(Output).validate_json(
        json.dumps({
            **json.loads(result.text),
            "asynchronous": input_value["asynchronous"],
            "config": "soniox",
            "max_retries": input_value["max_retries"],
            "pipeline_max_retries": None,
        })
    )
    return captured
