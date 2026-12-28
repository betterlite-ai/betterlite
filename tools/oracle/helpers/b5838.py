from collections.abc import Callable
from typing import Literal, TypedDict

import httpx
import litellm
from litellm.litellm_core_utils.core_helpers import RESPONSE_COST_HEADER
from litellm.llms.edenai.audio_transcription.transformation import EdenAIAudioTranscriptionConfig
from litellm.llms.edenai.image_generation.transformation import EdenAIImageGenerationConfig
from litellm.llms.edenai.text_to_speech.transformation import EdenAITextToSpeechConfig
from litellm.llms.edenai.videos.transformation import EdenAIVideoConfig
from litellm.types.router import GenericLiteLLMParams
from litellm.types.utils import CallTypes
from pydantic import BaseModel, Field, JsonValue, TypeAdapter

from b6100.configs import logging_object
from b6100.views import HiddenCarrier
from b6100.wire import Object

litellm.suppress_debug_info = True
VIDEO: Callable[[], EdenAIVideoConfig] = EdenAIVideoConfig
SPEECH: Callable[[], EdenAITextToSpeechConfig] = EdenAITextToSpeechConfig
AUDIO: Callable[[], EdenAIAudioTranscriptionConfig] = EdenAIAudioTranscriptionConfig


class Video(TypedDict):
    op: Literal["video"]
    params: Object


class Form(TypedDict):
    op: Literal["form"]
    params: Object


class Transcript(TypedDict):
    op: Literal["transcript"]
    content_type: str
    body: str


class Usage(TypedDict):
    op: Literal["usage"]
    body: str


class Error(TypedDict):
    op: Literal["error"]
    status: int


class Speech(TypedDict):
    op: Literal["speech"]
    voice: str | Object | None
    params: Object


class Cost(TypedDict):
    op: Literal["cost"]
    headers: dict[str, str]


class Image(TypedDict):
    op: Literal["image"]
    params: Object
    given: Object
    drop_params: bool


Step = Video | Form | Transcript | Usage | Error | Speech | Cost | Image


class Case(TypedDict):
    steps: list[Step]


class FormData(BaseModel):
    data: Object


class TextReply(TypedDict):
    text: str


class VideoReply(TypedDict):
    usage: Object


class BinaryReply(BaseModel):
    params: Object = Field(alias="_hidden_params")


class SpeechBody(TypedDict):
    dict_body: Object


def video_errors(status: int) -> list[JsonValue]:
    video = VIDEO()
    log = logging_object(CallTypes.video_generation)
    request = httpx.Request("GET", "https://mock/v3/videos")
    raw = httpx.Response(status, content=b"bad", request=request)
    codes: list[JsonValue] = []
    for decode in (
        video.transform_video_status_retrieve_response,
        video.transform_video_content_response,
        video.transform_video_list_response,
    ):
        try:
            decode(raw, log)
        except httpx.HTTPStatusError as exc:
            codes.append(exc.response.status_code)
    return codes


def speech_request(step: Speech) -> JsonValue:
    speech = SPEECH()
    voice = step["voice"]
    match voice:
        case str() | None:
            mapped, params = speech.map_openai_params("m", {**step["params"]}, voice)
        case options:
            mapped, params = speech.map_openai_params("m", {**step["params"]}, {**options})
    request = TypeAdapter(SpeechBody).validate_python(
        speech.transform_text_to_speech_request("m", "hello", mapped, params, {}, {})
    )
    return {
        "supported": [*speech.get_supported_openai_params("m")],
        "voice": mapped,
        "body": request["dict_body"],
    }


def transform(step: Step) -> JsonValue:
    if step["op"] == "form":
        form = AUDIO().transform_audio_transcription_request("m", b"wav", {**step["params"]}, {})
        return FormData.model_validate(form, from_attributes=True).data
    if step["op"] == "transcript":
        raw = httpx.Response(
            200, content=step["body"].encode(), headers={"content-type": step["content_type"]}
        )
        reply = AUDIO().transform_audio_transcription_response(raw)
        hidden = HiddenCarrier.model_validate(reply, from_attributes=True).params
        text = TypeAdapter(TextReply).validate_json(reply.model_dump_json())["text"]
        return {"text": text, "cost": hidden.additional_headers.get(RESPONSE_COST_HEADER)}
    if step["op"] == "image":
        return image_request(step)
    if step["op"] == "speech":
        return speech_request(step)
    if step["op"] == "cost":
        raw = httpx.Response(200, headers=step["headers"], content=b"mp3")
        binary = SPEECH().transform_text_to_speech_response(
            "m", raw, logging_object(CallTypes.speech)
        )
        return BinaryReply.model_validate(binary, from_attributes=True).params.get("response_cost")
    return video_reply(step)


def video_reply(step: Video | Usage | Error) -> JsonValue:
    if step["op"] == "video":
        video = VIDEO()
        fields, files, _url = video.transform_video_create_request(
            "m", "lake", "https://mock/v3/videos", {**step["params"]}, GenericLiteLLMParams(), {}
        )
        return TypeAdapter(JsonValue).validate_python(
            {"data": fields, "files": len(files), "multipart": video.use_multipart_form_data()}
        )
    if step["op"] == "usage":
        log = logging_object(CallTypes.video_generation)
        raw = httpx.Response(
            200,
            content=step["body"].encode(),
            request=httpx.Request("GET", "https://mock/v3/videos"),
        )
        video = VIDEO()
        created = video.transform_video_create_response("m", raw, log)
        status = video.transform_video_status_retrieve_response(raw, log)
        return [
            TypeAdapter(VideoReply).validate_json(item.model_dump_json())["usage"]
            for item in (created, status)
        ]
    return video_errors(step["status"])


def image_request(step: Image) -> JsonValue:
    image = EdenAIImageGenerationConfig()
    mapped = image.map_openai_params(
        {**step["given"]}, {**step["params"]}, "m", step["drop_params"]
    )
    body = image.transform_image_generation_request("m", "lake", mapped, {}, {})
    return TypeAdapter(JsonValue).validate_python(
        {"supported": image.get_supported_openai_params("m"), "body": body}
    )


def run(input_value: Case) -> JsonValue:
    return {"steps": [transform(step) for step in input_value["steps"]]}
