import json
import os
from collections.abc import Callable
from io import BytesIO
from typing import Final, Literal, Never, NotRequired, Protocol, TypeAlias, TypedDict, runtime_checkable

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
            dict[str, str],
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


# litellm's config classes carry untyped parameters, so each protocol is the declared shape
GENERATION: Final[GenerationConfig] = TypeAdapter[GenerationConfig](
    GenerationConfig, config=ARBITRARY_TYPES
).validate_python(GoogleImageGenConfig())
EDIT: Final[EditConfig] = TypeAdapter[EditConfig](
    EditConfig, config=ARBITRARY_TYPES
).validate_python(GeminiImageEditConfig())
TRANSCRIPTION: Final[TranscriptionConfig] = TypeAdapter[TranscriptionConfig](
    TranscriptionConfig, config=ARBITRARY_TYPES
).validate_python(GeminiAudioTranscriptionConfig())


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


def given_options(call: GenerationInput | EditInput | TranscriptionInput) -> JsonObject:
    options = call.get("options")
    return {} if options is None else options


def generation_value(call: GenerationInput) -> JsonValue:
    apply_environment(call["environment"])
    api_key = call.get("api_key")
    api_base = call.get("api_base")
    params = given_options(call)
    headers = GENERATION.validate_environment({}, call["model"], [], {}, {}, api_key, api_base)
    mapped = GENERATION.map_openai_params(params, {}, call["model"], DROP_PARAMS)
    body = GENERATION.transform_image_generation_request(
        call["model"], call["prompt"], mapped, {}, headers
    )
    url = GENERATION.get_complete_url(api_base, api_key, call["model"], {}, {}, None)
    return JSON.validate_python({"url": url, "headers": headers, "body": body})


def edit_value(call: EditInput) -> JsonValue:
    apply_environment(call["environment"])
    api_key = call.get("api_key")
    api_base = call.get("api_base")
    params = given_options(call)
    image = BytesIO(bytes.fromhex(call["image"]))
    headers = EDIT.validate_environment({}, call["model"], api_key, {}, api_base)
    mapped = EDIT.map_openai_params(params, call["model"], DROP_PARAMS)
    body, _files = EDIT.transform_image_edit_request(
        call["model"], call.get("prompt"), image, mapped, {}, headers
    )
    url = EDIT.get_complete_url(call["model"], api_base, {})
    return JSON.validate_python({"url": url, "headers": headers, "body": body})


def transcription_value(call: TranscriptionInput) -> JsonValue:
    apply_environment(call["environment"])
    api_key = call.get("api_key")
    api_base = call.get("api_base")
    params = given_options(call)
    audio = (call["filename"], bytes.fromhex(call["audio"]))
    headers = TRANSCRIPTION.validate_environment({}, call["model"], [], params, {}, api_key, api_base)
    url = TRANSCRIPTION.get_complete_url(api_base, api_key, call["model"], params, {}, None)
    data = TRANSCRIPTION.transform_audio_transcription_request(call["model"], audio, params, {})
    body = JSON.validate_json(json.dumps(data.data))
    return JSON.validate_python({"url": url, "headers": headers, "body": body})


def run(input_value: Call) -> JsonValue:
    match input_value["op"]:
        case "image_generation":
            return generation_value(input_value)
        case "image_edit":
            return edit_value(input_value)
        case "transcription":
            return transcription_value(input_value)
