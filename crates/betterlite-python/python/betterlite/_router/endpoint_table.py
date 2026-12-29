import json
from base64 import b64encode
from collections.abc import Coroutine, Mapping, MutableMapping
from copy import deepcopy
from dataclasses import dataclass
from typing import Final, Generic, Literal, Protocol, TypeAlias, TypeVar, overload

from pydantic import BaseModel, InstanceOf, JsonValue, TypeAdapter
from typing_extensions import override

import betterlite
from betterlite import _native
from betterlite._completion import arguments as params
from betterlite._completion.arguments import JSON, JSON_OBJECT, CallValue, TimeoutValues
from betterlite._completion.completion import MODEL
from betterlite._endpoints.payload import FILE_KEY, plain_value
from betterlite._responses import stream as responses
from betterlite._router import calls
from betterlite._text.stream import TextCompletionStreamWrapper
from betterlite._text.text import sync_answer, text_from_chat, text_stream
from betterlite.batches._create_retrieve import LiteLLMBatch
from betterlite.exceptions._http import Request
from betterlite.exceptions._openai_base import APIConnectionError, APITimeoutError, OpenAIError
from betterlite.types import utils as u
from betterlite.types.containers import main as ct
from betterlite.types.llms.openai import OpenAIFileObject, OpenAIModerationResponse
from betterlite.types.rerank import RerankResponse
from betterlite.types.responses.api_response import ResponsesAPIResponse
from betterlite.types.utils.text_completion import HiddenParams
from betterlite.types.videos.main import CharacterObject, VideoObject

Answer: TypeAlias = (
    BaseModel | JsonValue | bytes | calls.RouterStream | calls.MessagesStream
    | responses.BaseResponsesAPIStreamingIterator | TextCompletionStreamWrapper)
BIAS: Final[TypeAdapter[dict[int | str, JsonValue]]] = TypeAdapter(dict[int | str, JsonValue])
Metadata: TypeAlias = MutableMapping[str, object]
METADATA: Final[TypeAdapter[Metadata]] = TypeAdapter(InstanceOf[Metadata])
TextValue: TypeAlias = CallValue | dict[int, int]
Reply_co = TypeVar("Reply_co", covariant=True)
Mode = TypeVar("Mode", Literal[True], Literal[False])
MODELS: Final[dict[str, type[BaseModel]]] = {
    "embedding": u.EmbeddingResponse, "aembedding": u.EmbeddingResponse,
    "image_generation": u.ImageResponse, "aimage_generation": u.ImageResponse,
    "aimage_edit": u.ImageResponse, "moderation": OpenAIModerationResponse,
    "acreate_batch": LiteLLMBatch, "aretrieve_batch": LiteLLMBatch, "acancel_batch": LiteLLMBatch,
    "acreate_file": OpenAIFileObject, "atranscription": u.TranscriptionResponse,
    "arerank": RerankResponse, "text_completion": u.TextCompletionResponse,
    "atext_completion": u.TextCompletionResponse, "responses": ResponsesAPIResponse,
    "aresponses": ResponsesAPIResponse, "aget_responses": ResponsesAPIResponse,
    "acancel_responses": ResponsesAPIResponse, "create_container": ct.ContainerObject,
    "acreate_container": ct.ContainerObject, "retrieve_container": ct.ContainerObject,
    "aretrieve_container": ct.ContainerObject, "list_containers": ct.ContainerListResponse,
    "alist_containers": ct.ContainerListResponse, "delete_container": ct.DeleteContainerResult,
    "adelete_container": ct.DeleteContainerResult,
    "alist_container_files": ct.ContainerFileListResponse,
    "aretrieve_container_file": ct.ContainerFileObject,
    "adelete_container_file": ct.DeleteContainerFileResponse,
    "aupload_container_file": ct.ContainerFileObject, "avideo_generation": VideoObject,
    "video_generation": VideoObject, "avideo_status": VideoObject, "video_status": VideoObject,
    "avideo_remix": VideoObject, "video_remix": VideoObject, "avideo_edit": VideoObject,
    "video_edit": VideoObject, "avideo_extension": VideoObject, "video_extension": VideoObject,
    "avideo_create_character": CharacterObject, "video_create_character": CharacterObject,
    "avideo_get_character": CharacterObject, "video_get_character": CharacterObject,
}

class ResponseEvents(responses.BaseResponsesAPIStreamingIterator):
    def __init__(self, source: _native.NativeRouterChatStream) -> None:
        self.source = source

    @override
    def chunk(self) -> str | None:
        with calls.native_errors():
            return self.source.next_chunk()

    @override
    async def achunk(self) -> str | None:
        with calls.native_errors():
            return await self.source.anext_chunk()

    @override
    def close(self) -> None:
        self.source.close()

    @override
    async def aclose(self) -> None:
        await self.source.aclose()

def encode_upload(value: JsonValue, blobs: list[bytes], key: str) -> JsonValue:
    match value:
        case list():
            return [encode_upload(item, blobs, key) for item in value]
        case dict():
            marker = JSON_OBJECT.validate_python(value[FILE_KEY])
            match marker["blob"]:
                case int() as index:
                    content = b64encode(blobs[index]).decode("ascii")
                    name, kind = marker["name"], marker["content_type"]
                    if name == "file" and kind is None and key in {"image", "mask"}:
                        return content
                    return {"filename": name, "content_type": kind, "data_base64": content}
                case object():
                    raise TypeError("expected an integer blob index")
        case bool() | float() | str() | int() | None:
            raise TypeError("expected a file or a list of files")

def logit_bias_value(value: CallValue) -> dict[str, JsonValue]:
    fields = BIAS.validate_python(value, strict=True)
    return {str(key): bias for key, bias in fields.items()}

def metadata_value(value: CallValue) -> dict[str, JsonValue]:
    fields = dict(METADATA.validate_python(value))
    encoded = METADATA.dump_json(fields, serialize_as_any=True, fallback=dict[str, object])
    return JSON_OBJECT.validate_json(encoded)

def call_defaults(supplied: Mapping[str, CallValue] | None, timeout: float | None,
                  caching_groups: list[tuple[str, ...]] | None) -> dict[str, CallValue]:
    options: dict[str, CallValue] = {} if supplied is None else dict(supplied)
    raw = options.pop("metadata", None)
    memo: dict[int, CallValue] = {}  # SDK exceptions cannot be reconstructed by deepcopy.
    match options:
        case {"mock_response": u.ModelResponseStream() | Exception() as mock}:
            memo[id(mock)] = mock
        case object():
            pass
    fields: Metadata = {} if raw is None else deepcopy(METADATA.validate_python(raw))
    fields["caching_groups"] = deepcopy(caching_groups)
    return {"timeout": timeout, "max_retries": 0, **deepcopy(options, memo), "metadata": fields}

def chat_arguments(model: str | None, stream: CallValue, kwargs: dict[str, CallValue],
                   defaults: dict[str, CallValue]) -> str:
    if model is None:
        model = MODEL.validate_python(defaults.get("model"))
    if model is None:
        raise ValueError("A model is required for router chat")
    if stream is not None and stream is not True and stream is not False:
        raise ValueError("stream must be a boolean")
    if "mock_response" in defaults:
        kwargs.setdefault("mock_response", defaults["mock_response"])
    if (bias := kwargs.get("logit_bias")) is not None:
        kwargs["logit_bias"] = logit_bias_value(bias)
    for key in ("metadata", "litellm_metadata"):
        if (value := kwargs.get(key)) is not None:
            kwargs[key] = metadata_value(value)
    return model

def text_arguments(kwargs: dict[str, TextValue]) -> dict[str, CallValue]:
    arguments: dict[str, CallValue] = dict(kwargs)
    if (bias := kwargs.get("logit_bias")) is not None:
        arguments["logit_bias"] = logit_bias_value(bias)
    arguments["_litellm_drop_params"] = betterlite.drop_params
    return arguments

def endpoint_request(kwargs: dict[str, CallValue]) -> str:
    request_timeout = kwargs.get("request_timeout")
    if not params.is_response_format_class(request_timeout):
        match request_timeout:
            case TimeoutValues():
                kwargs["request_timeout"] = params.timeout_value(request_timeout)
            case object():
                pass
    for key in ("file", "image", "mask", "input_reference", "video"):
        if (file := kwargs.get(key)) is None:
            continue
        blobs: list[bytes] = []
        marker = plain_value(key, file, blobs)
        if not blobs:
            continue
        kwargs[key] = encode_upload(marker, blobs, key)
        kwargs["_file_encoding"] = "base64"
    model = MODEL.validate_python(kwargs.pop("model", None))
    messages = JSON.validate_python(kwargs.pop("messages", None))
    text = calls.request_text("" if model is None else model, messages, kwargs)
    fields = JSON_OBJECT.validate_json(text)
    if model is None:
        del fields["model"]
    if messages is None:
        del fields["messages"]
    return json.dumps(fields)

def answer_from(kind: str, value: str | bytes | _native.NativeRouterChatStream
                | _native.NativeRouterMessagesStream,
                arguments: dict[str, CallValue] | None = None) -> Answer:
    match value:
        case bytes():
            return value
        case _native.NativeRouterMessagesStream():
            return calls.MessagesStream(value)
        case _native.NativeRouterChatStream():
            if kind in {"responses", "aresponses"}:
                return ResponseEvents(value)
            stream = calls.RouterStream(value)
            if kind in {"text_completion", "atext_completion"} and arguments is not None:
                return text_stream(stream, arguments)
            return stream
        case str():
            return json_answer(kind, value, arguments)

def json_answer(
    kind: str, value: str, arguments: dict[str, CallValue] | None,
) -> BaseModel | JsonValue | TextCompletionStreamWrapper:
    model = MODELS.get(kind)
    if model is None:
        match JSON.validate_json(value):
            case dict() as plain:
                if kind not in {"avideo_list", "video_list"}:
                    plain.pop("_hidden_params", None)
                return plain
            case list() | bool() | float() | str() | int() | None as passthrough:
                return passthrough
    fields = JSON_OBJECT.validate_json(value)
    if model is u.TextCompletionResponse:
        if fields.get("kind") == "chunks" and arguments is not None:
            return sync_answer(fields, arguments)
        if fields.get("object") == "chat.completion":
            return text_from_chat(calls.model_response(calls.REPLY.validate_json(value)))
    hidden = fields.pop("_hidden_params", None)
    result = model.model_validate(fields)
    private: dict[str, CallValue] | None = result.__pydantic_private__
    if private is not None and hidden is not None:
        private["_hidden_params"] = (
            HiddenParams.model_validate(hidden)
            if model is u.TextCompletionResponse else JSON_OBJECT.validate_python(hidden)
        )
    return result

@dataclass(frozen=True)
class BoundCall:
    native: _native.NativeRouterEndpoints
    call_type: str
    name: str

    def request(self, kwargs: dict[str, CallValue]) -> str:
        if self.call_type == "assistants":
            kwargs["_assistant_method"] = self.name
        return endpoint_request(kwargs.copy())

    def sync(
        self, custom_llm_provider: CallValue = None, client: CallValue = None, **kwargs: CallValue,
    ) -> Answer:
        kwargs.update(custom_llm_provider=custom_llm_provider, client=client)
        with calls.native_errors():
            raw = self.native.call(self.call_type, self.request(kwargs))
            return answer_from(self.call_type, raw, kwargs)

    async def acall(
        self, custom_llm_provider: CallValue = None, client: CallValue = None, **kwargs: CallValue,
    ) -> Answer:
        kwargs.update(custom_llm_provider=custom_llm_provider, client=client)
        try:
            raw = await self.native.acall(self.call_type, self.request(kwargs))
        except _native.NativeError as exc:
            direct = self.call_type == "moderation" and kwargs.get("model") is None
            if direct and "response_headers" not in (data := calls.FAILURE.validate_json(str(exc))):
                if (kind := data["type"]) == "AuthenticationError":
                    raise OpenAIError("Missing credentials for moderation") from exc
                match data.get("body"):
                    case {"type": "TypeError"} if "message" in data:
                        raise TypeError(data["message"]) from exc
                    case list() | dict() | bool() | float() | str() | int() | None:
                        if kind in {"Timeout", "APIConnectionError"} and "message" in data:
                            exception = APITimeoutError if kind == "Timeout" else APIConnectionError
                            raise exception(request=Request("POST", data["message"])) from exc
            raise calls.router_error(exc) from exc
        return answer_from(self.call_type, raw, kwargs)

class Caller(Protocol[Reply_co]):
    def __call__(
        self, custom_llm_provider: CallValue = None, client: CallValue = None, **kwargs: CallValue,
    ) -> Reply_co: ...

class Endpoint(Generic[Mode]):
    def __init__(self, call_type: str | None = None, *, asynchronous: Mode) -> None:
        self.call_type = call_type
        self.asynchronous: bool = asynchronous

    def __set_name__(self, owner: "type[EndpointTable]", name: str) -> None:
        self.name = name

    @overload
    def __get__(self, instance: None, owner: "type[EndpointTable]") -> "Endpoint[Mode]": ...
    @overload
    def __get__(
        self: "Endpoint[Literal[True]]", instance: "EndpointTable", owner: "type[EndpointTable]",
    ) -> Caller[Coroutine[None, None, Answer]]: ...
    @overload
    def __get__(
        self: "Endpoint[Literal[False]]", instance: "EndpointTable", owner: "type[EndpointTable]",
    ) -> Caller[Answer]: ...

    def __get__(
        self, instance: "EndpointTable | None", owner: "type[EndpointTable]",
    ) -> "Endpoint[Mode] | Caller[Answer | Coroutine[None, None, Answer]]":
        if instance is None:
            return self
        bound = BoundCall(instance.native_endpoints, self.call_type or self.name, self.name)
        return bound.acall if self.asynchronous else bound.sync

class EndpointTable:
    def __init__(self, native_endpoints: _native.NativeRouterEndpoints) -> None:
        self.native_endpoints = native_endpoints
