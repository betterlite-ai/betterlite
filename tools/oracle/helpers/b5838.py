from collections.abc import Callable
from typing import TypedDict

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


class Transcript(TypedDict):
    content_type: str
    body: str


class Speech(TypedDict):
    voice: str | Object | None
    params: Object


class Image(TypedDict):
    params: Object
    given: Object
    drop_params: bool


class Step(TypedDict, total=False):
    form: Object
    transcript: Transcript
    video: Object
    usage: str
    error: int
    speech: Speech
    cost: dict[str, str]
    image: Image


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
    mapping = None
    match step["voice"]:
        case dict() as fields:
            mapping = speech.map_openai_params("m", {**step["params"]}, {**fields})
        case (str() | None) as voice:
            mapping = speech.map_openai_params("m", {**step["params"]}, voice)
    mapped, params = TypeAdapter(tuple[str | None, Object]).validate_python(mapping)
    request = TypeAdapter(SpeechBody).validate_python(
        speech.transform_text_to_speech_request("m", "hello", mapped, {**params}, {}, {})  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/base_llm/text_to_speech/transformation.py#L24-L32
    )
    return {
        "supported": [*speech.get_supported_openai_params("m")],
        "voice": mapped,
        "body": request["dict_body"],
    }


def media_reply(step: Step) -> JsonValue:
    if "form" in step:
        form = AUDIO().transform_audio_transcription_request("m", b"wav", {**step["form"]}, {})
        return FormData.model_validate(form, from_attributes=True).data
    if "transcript" in step:
        data = step["transcript"]
        raw = httpx.Response(
            200, content=data["body"].encode(), headers={"content-type": data["content_type"]}
        )
        reply = AUDIO().transform_audio_transcription_response(raw)
        hidden = HiddenCarrier.model_validate(reply, from_attributes=True).params
        text = TypeAdapter(TextReply).validate_json(reply.model_dump_json())["text"]
        return {"text": text, "cost": hidden.additional_headers.get(RESPONSE_COST_HEADER)}
    if "cost" in step:
        raw = httpx.Response(200, headers=step["cost"], content=b"mp3")
        binary = SPEECH().transform_text_to_speech_response(
            "m", raw, logging_object(CallTypes.speech)
        )
        return BinaryReply.model_validate(binary, from_attributes=True).params.get("response_cost")
    return video_reply(step)


def video_reply(step: Step) -> JsonValue:
    if "video" in step:
        video = VIDEO()
        fields, files, _url = video.transform_video_create_request(
            "m", "lake", "https://mock/v3/videos", {**step["video"]}, GenericLiteLLMParams(), {}
        )
        return {
            "data": TypeAdapter(Object).validate_python(fields),
            "files": len(files),
            "multipart": video.use_multipart_form_data(),
        }
    if "usage" in step:
        log = logging_object(CallTypes.video_generation)
        raw = httpx.Response(
            200,
            content=step["usage"].encode(),
            request=httpx.Request("GET", "https://mock/v3/videos"),
        )
        video = VIDEO()
        created = video.transform_video_create_response("m", raw, log)
        status = video.transform_video_status_retrieve_response(raw, log)
        return [
            TypeAdapter(VideoReply).validate_json(item.model_dump_json())["usage"]
            for item in (created, status)
        ]
    if "error" in step:
        return video_errors(step["error"])
    raise ValueError("missing Eden media operation")


def image_request(step: Image) -> JsonValue:
    image = EdenAIImageGenerationConfig()
    mapped = image.map_openai_params(
        {**step["given"]}, {**step["params"]}, "m", step["drop_params"]
    )
    body = image.transform_image_generation_request("m", "lake", mapped, {}, {})
    return {
        "supported": [*image.get_supported_openai_params("m")],
        "body": TypeAdapter(Object).validate_python(body),
    }


def run(input_value: Case) -> JsonValue:
    results: list[JsonValue] = []
    for step in input_value["steps"]:
        if "image" in step:
            results.append(image_request(step["image"]))
        elif "speech" in step:
            results.append(speech_request(step["speech"]))
        else:
            results.append(media_reply(step))
    return {"steps": results}
