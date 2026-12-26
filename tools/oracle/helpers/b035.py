import json
import os
from collections.abc import Callable
from typing import (
    Final,
    Literal,
    Never,
    NotRequired,
    Protocol,
    TypeAlias,
    TypedDict,
    runtime_checkable,
)

import litellm
from litellm.llms.gemini.audio_transcription.transformation import GeminiAudioTranscriptionConfig
from litellm.llms.gemini.image_edit.transformation import GeminiImageEditConfig
from litellm.llms.gemini.image_generation.transformation import GoogleImageGenConfig
from pydantic import ConfigDict, JsonValue, TypeAdapter

litellm.suppress_debug_info = True

JsonObject = dict[str, JsonValue]
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
ARBITRARY_TYPES: Final = ConfigDict(arbitrary_types_allowed=True)
DROP_PARAMS: Final[bool] = False
STUDIO_VARIABLES: Final = ("GOOGLE_API_KEY", "GEMINI_API_KEY", "GEMINI_API_BASE")


@runtime_checkable
class GenerationConfig(Protocol):
    map_openai_params: Callable[
        [dict[str, JsonValue], dict[str, JsonValue], str, bool],
        dict[str, JsonValue],
    ]
    get_complete_url: Callable[
        [str | None, str | None, str, dict[str, JsonValue], dict[str, JsonValue], bool | None],
        str,
    ]
    validate_environment: Callable[
        [
            dict[str, str],
            str,
            list[Never],
            dict[str, JsonValue],
            dict[str, JsonValue],
            str | None,
            str | None,
        ],
        dict[str, JsonValue],
    ]
    # ast-grep-ignore: no-long-names
    transform_image_generation_request: Callable[
        [str, str, dict[str, JsonValue], dict[str, JsonValue], dict[str, JsonValue]],
        dict[str, JsonValue],
    ]


@runtime_checkable
class EditConfig(Protocol):
    map_openai_params: Callable[[dict[str, JsonValue], str, bool], dict[str, JsonValue]]
    get_complete_url: Callable[[str, str | None, dict[str, JsonValue]], str]
    validate_environment: Callable[
        [dict[str, str], str, str | None, dict[str, JsonValue], str | None],
        dict[str, JsonValue],
    ]
    transform_image_edit_request: Callable[
        [
            str,
            str | None,
            bytes,
            dict[str, JsonValue],
            dict[str, JsonValue],
            dict[str, JsonValue],
        ],
        tuple[dict[str, JsonValue], list[JsonValue]],
    ]


class RequestData(Protocol):
    data: dict[str, JsonValue] | bytes


@runtime_checkable
class TranscriptionConfig(Protocol):
    map_openai_params: Callable[
        [dict[str, JsonValue], dict[str, JsonValue], str, bool], dict[str, JsonValue]
    ]
    get_complete_url: Callable[
        [str | None, str | None, str, dict[str, JsonValue], dict[str, JsonValue], bool | None],
        str,
    ]
    validate_environment: Callable[
        [
            dict[str, str],
            str,
            list[Never],
            dict[str, JsonValue],
            dict[str, JsonValue],
            str | None,
            str | None,
        ],
        dict[str, JsonValue],
    ]
    # ast-grep-ignore: no-long-names
    transform_audio_transcription_request: Callable[
        [str, tuple[str, bytes], dict[str, JsonValue], dict[str, JsonValue]], RequestData
    ]


# litellm's configs are untyped, so each protocol gives the shape and __new__ skips the constructor
GENERATION: Final[GenerationConfig] = TypeAdapter[GenerationConfig](
    GenerationConfig, config=ARBITRARY_TYPES
).validate_python(GoogleImageGenConfig())
EDIT: Final[EditConfig] = TypeAdapter[EditConfig](
    EditConfig, config=ARBITRARY_TYPES
).validate_python(GeminiImageEditConfig.__new__(GeminiImageEditConfig))
TRANSCRIPTION: Final[TranscriptionConfig] = TypeAdapter[TranscriptionConfig](
    TranscriptionConfig, config=ARBITRARY_TYPES
).validate_python(GeminiAudioTranscriptionConfig.__new__(GeminiAudioTranscriptionConfig))


class Environment(TypedDict):
    google_api_key: NotRequired[str]
    gemini_api_key: NotRequired[str]
    gemini_api_base: NotRequired[str]


class GenerationInput(TypedDict):
    op: Literal["image_generation"]
    environment: Environment
    model: str
    prompt: str
    options: NotRequired[JsonObject]
    api_key: NotRequired[str]
    api_base: NotRequired[str]


class EditInput(TypedDict):
    op: Literal["image_edit"]
    environment: Environment
    model: str
    prompt: NotRequired[str]
    image: str
    options: NotRequired[JsonObject]
    api_key: NotRequired[str]
    api_base: NotRequired[str]


class TranscriptionInput(TypedDict):
    op: Literal["transcription"]
    environment: Environment
    model: str
    filename: str
    audio: str
    options: NotRequired[JsonObject]
    api_key: NotRequired[str]
    api_base: NotRequired[str]


Call: TypeAlias = GenerationInput | EditInput | TranscriptionInput


def apply_environment(environment: Environment) -> None:
    for name in STUDIO_VARIABLES:
        os.environ.pop(name, None)
    if "google_api_key" in environment:
        os.environ["GOOGLE_API_KEY"] = environment["google_api_key"]
    if "gemini_api_key" in environment:
        os.environ["GEMINI_API_KEY"] = environment["gemini_api_key"]
    if "gemini_api_base" in environment:
        os.environ["GEMINI_API_BASE"] = environment["gemini_api_base"]


def studio_call(
    input_value: GenerationInput | EditInput | TranscriptionInput,
) -> tuple[str | None, str | None, JsonObject]:
    apply_environment(input_value["environment"])
    given = input_value.get("options")
    params: JsonObject = {} if given is None else given
    return input_value.get("api_key"), input_value.get("api_base"), params


def generation_value(call: GenerationInput) -> JsonValue:
    api_key, api_base, params = studio_call(call)
    headers = GENERATION.validate_environment({}, call["model"], [], {}, {}, api_key, api_base)
    mapped = GENERATION.map_openai_params(params, {}, call["model"], DROP_PARAMS)
    body = GENERATION.transform_image_generation_request(
        call["model"], call["prompt"], mapped, {}, headers
    )
    url = GENERATION.get_complete_url(api_base, api_key, call["model"], {}, {}, None)
    answer: JsonObject = {"url": url, "headers": headers, "body": body}
    return JSON.validate_python(answer)


def edit_value(call: EditInput) -> JsonValue:
    api_key, api_base, params = studio_call(call)
    image = bytes.fromhex(call["image"])
    headers = EDIT.validate_environment({}, call["model"], api_key, {}, api_base)
    mapped = EDIT.map_openai_params(params, call["model"], DROP_PARAMS)
    body, _files = EDIT.transform_image_edit_request(
        call["model"], call.get("prompt"), image, mapped, {}, headers
    )
    url = EDIT.get_complete_url(call["model"], api_base, {})
    answer: JsonObject = {"url": url, "headers": headers, "body": body}
    return JSON.validate_python(answer)


def transcription_value(call: TranscriptionInput) -> JsonValue:
    api_key, api_base, params = studio_call(call)
    audio = (call["filename"], bytes.fromhex(call["audio"]))
    headers = TRANSCRIPTION.validate_environment(
        {}, call["model"], [], params, {}, api_key, api_base
    )
    url = TRANSCRIPTION.get_complete_url(api_base, api_key, call["model"], params, {}, None)
    data = TRANSCRIPTION.transform_audio_transcription_request(call["model"], audio, params, {})
    body = JSON.validate_json(json.dumps(data.data))
    answer: JsonObject = {"url": url, "headers": headers, "body": body}
    return JSON.validate_python(answer)


def run(input_value: Call) -> JsonValue:
    match input_value["op"]:
        case "image_generation":
            return generation_value(input_value)
        case "image_edit":
            return edit_value(input_value)
        case "transcription":
            return transcription_value(input_value)
