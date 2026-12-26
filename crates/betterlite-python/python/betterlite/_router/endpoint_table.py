import json
from base64 import b64encode
from collections.abc import Coroutine
from dataclasses import dataclass
from typing import Final, Generic, Literal, Protocol, TypeAlias, TypeVar, overload

from pydantic import BaseModel, JsonValue

from betterlite import _native
from betterlite._completion.arguments import JSON, JSON_OBJECT, CallValue
from betterlite._completion.completion import MODEL
from betterlite._endpoints.payload import file_value
from betterlite._router.calls import MessagesStream, RouterStream, native_errors, request_text
from betterlite.batches._create_retrieve import LiteLLMBatch
from betterlite.types import utils as u
from betterlite.types.containers import main as ct
from betterlite.types.llms.openai import OpenAIFileObject, OpenAIModerationResponse
from betterlite.types.rerank import RerankResponse
from betterlite.types.responses.api_response import ResponsesAPIResponse
from betterlite.types.utils.text_completion import HiddenParams

Answer: TypeAlias = BaseModel | JsonValue | bytes | RouterStream | MessagesStream
Reply_co = TypeVar("Reply_co", covariant=True)
Mode = TypeVar("Mode", Literal[True], Literal[False])
MODELS: Final[dict[str, type[BaseModel]]] = {
    "embedding": u.EmbeddingResponse, "aembedding": u.EmbeddingResponse,
    "image_generation": u.ImageResponse, "aimage_generation": u.ImageResponse,
    "aimage_edit": u.ImageResponse, "moderation": OpenAIModerationResponse,
    "acreate_batch": LiteLLMBatch, "aretrieve_batch": LiteLLMBatch,
    "acancel_batch": LiteLLMBatch, "acreate_file": OpenAIFileObject,
    "atranscription": u.TranscriptionResponse, "arerank": RerankResponse,
    "text_completion": u.TextCompletionResponse, "atext_completion": u.TextCompletionResponse,
    "responses": ResponsesAPIResponse, "aresponses": ResponsesAPIResponse,
    "aget_responses": ResponsesAPIResponse, "acancel_responses": ResponsesAPIResponse,
    "create_container": ct.ContainerObject, "acreate_container": ct.ContainerObject,
    "retrieve_container": ct.ContainerObject, "aretrieve_container": ct.ContainerObject,
    "list_containers": ct.ContainerListResponse, "alist_containers": ct.ContainerListResponse,
    "delete_container": ct.DeleteContainerResult, "adelete_container": ct.DeleteContainerResult,
    "alist_container_files": ct.ContainerFileListResponse,
    "aupload_container_file": ct.ContainerFileObject,
}


def endpoint_request(kwargs: dict[str, CallValue]) -> str:
    for key in ("file", "image", "mask"):
        file = kwargs.get(key)
        if file is None:
            continue
        blobs: list[bytes] = []
        file_value(key, file, blobs)
        (content,) = blobs
        kwargs[key] = b64encode(content).decode("ascii")
        kwargs["_file_encoding"] = "base64"
    model = MODEL.validate_python(kwargs.pop("model", None))
    messages = JSON.validate_python(kwargs.pop("messages", None))
    text = request_text("" if model is None else model, messages, kwargs)
    fields = JSON_OBJECT.validate_json(text)
    if model is None:
        del fields["model"]
    if messages is None:
        del fields["messages"]
    return json.dumps(fields)


def answer_from(
    kind: str,
    value: str | bytes | _native.NativeRouterChatStream | _native.NativeRouterMessagesStream,
) -> Answer:
    match value:
        case bytes():
            return value
        case _native.NativeRouterMessagesStream():
            return MessagesStream(value)
        case _native.NativeRouterChatStream():
            return RouterStream(value)
        case str():
            model = MODELS.get(kind)
            if model is None:
                return JSON.validate_json(value)
            fields = JSON_OBJECT.validate_json(value)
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
        return endpoint_request(kwargs)

    def sync(
        self, custom_llm_provider: CallValue = None, client: CallValue = None, **kwargs: CallValue,
    ) -> Answer:
        kwargs.update(custom_llm_provider=custom_llm_provider, client=client)
        with native_errors():
            raw = self.native.call(self.call_type, self.request(kwargs))
            return answer_from(self.call_type, raw)

    async def acall(
        self, custom_llm_provider: CallValue = None, client: CallValue = None, **kwargs: CallValue,
    ) -> Answer:
        kwargs.update(custom_llm_provider=custom_llm_provider, client=client)
        with native_errors():
            raw = await self.native.acall(self.call_type, self.request(kwargs))
            return answer_from(self.call_type, raw)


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

    acreate_assistants = Endpoint(asynchronous=True)
    adelete_assistant = Endpoint("assistants", asynchronous=True)
    aget_assistants = Endpoint(asynchronous=True)
    acreate_thread = Endpoint("assistants", asynchronous=True)
    aget_thread = Endpoint("assistants", asynchronous=True)
    a_add_message = Endpoint("assistants", asynchronous=True)
    aget_messages = Endpoint("assistants", asynchronous=True)
    arun_thread = Endpoint("assistants", asynchronous=True)
    amoderation = Endpoint(asynchronous=True)
    agenerate_content = Endpoint(asynchronous=True)
    aadapter_generate_content = Endpoint(asynchronous=True)
    aresponses = Endpoint(asynchronous=True)
    afile_delete = Endpoint(asynchronous=True)
    afile_content = Endpoint(asynchronous=True)
    responses = Endpoint(asynchronous=False)
    aget_responses = Endpoint(asynchronous=True)
    acancel_responses = Endpoint(asynchronous=True)
    acompact_responses = Endpoint(asynchronous=True)
    adelete_responses = Endpoint(asynchronous=True)
    alist_input_items = Endpoint(asynchronous=True)
    _arealtime = Endpoint(asynchronous=True)
    acreate_realtime_client_secret = Endpoint(asynchronous=True)
    arealtime_calls = Endpoint(asynchronous=True)
    # ast-grep-ignore: no-long-names
    acreate_realtime_transcription_session = Endpoint(asynchronous=True)
    _aresponses_websocket = Endpoint(asynchronous=True)
    acreate_fine_tuning_job = Endpoint(asynchronous=True)
    acancel_fine_tuning_job = Endpoint(asynchronous=True)
    alist_fine_tuning_jobs = Endpoint(asynchronous=True)
    aretrieve_fine_tuning_job = Endpoint(asynchronous=True)
    afile_list = Endpoint("alist_files", asynchronous=True)
    aimage_edit = Endpoint(asynchronous=True)
    allm_passthrough_route = Endpoint(asynchronous=True)
    avector_store_search = Endpoint(asynchronous=True)
    vector_store_search = Endpoint(asynchronous=False)
    vector_store_create = Endpoint(asynchronous=False)
    avector_store_retrieve = Endpoint(asynchronous=True)
    vector_store_retrieve = Endpoint(asynchronous=False)
    avector_store_list = Endpoint(asynchronous=True)
    vector_store_list = Endpoint(asynchronous=False)
    avector_store_update = Endpoint(asynchronous=True)
    vector_store_update = Endpoint(asynchronous=False)
    avector_store_delete = Endpoint(asynchronous=True)
    vector_store_delete = Endpoint(asynchronous=False)
    avector_store_file_create = Endpoint(asynchronous=True)
    vector_store_file_create = Endpoint(asynchronous=False)
    avector_store_file_list = Endpoint(asynchronous=True)
    vector_store_file_list = Endpoint(asynchronous=False)
    avector_store_file_retrieve = Endpoint(asynchronous=True)
    vector_store_file_retrieve = Endpoint(asynchronous=False)
    avector_store_file_content = Endpoint(asynchronous=True)
    vector_store_file_content = Endpoint(asynchronous=False)
    avector_store_file_update = Endpoint(asynchronous=True)
    vector_store_file_update = Endpoint(asynchronous=False)
    avector_store_file_delete = Endpoint(asynchronous=True)
    vector_store_file_delete = Endpoint(asynchronous=False)
    generate_content = Endpoint(asynchronous=False)
    agenerate_content_stream = Endpoint(asynchronous=True)
    generate_content_stream = Endpoint(asynchronous=False)
    aocr = Endpoint(asynchronous=True)
    ocr = Endpoint(asynchronous=False)
    asearch = Endpoint(asynchronous=True)
    search = Endpoint(asynchronous=False)
    adecisions = Endpoint(asynchronous=True)
    decisions = Endpoint(asynchronous=False)
    asystemone = Endpoint(asynchronous=True)
    systemone = Endpoint(asynchronous=False)
    avideo_generation = Endpoint(asynchronous=True)
    video_generation = Endpoint(asynchronous=False)
    avideo_list = Endpoint(asynchronous=True)
    video_list = Endpoint(asynchronous=False)
    avideo_status = Endpoint(asynchronous=True)
    video_status = Endpoint(asynchronous=False)
    avideo_content = Endpoint(asynchronous=True)
    video_content = Endpoint(asynchronous=False)
    avideo_remix = Endpoint(asynchronous=True)
    video_remix = Endpoint(asynchronous=False)
    avideo_create_character = Endpoint(asynchronous=True)
    video_create_character = Endpoint(asynchronous=True)
    avideo_get_character = Endpoint(asynchronous=True)
    video_get_character = Endpoint(asynchronous=True)
    avideo_edit = Endpoint(asynchronous=True)
    video_edit = Endpoint(asynchronous=True)
    avideo_extension = Endpoint(asynchronous=True)
    video_extension = Endpoint(asynchronous=True)
    acreate_container = Endpoint(asynchronous=True)
    create_container = Endpoint(asynchronous=False)
    alist_containers = Endpoint(asynchronous=True)
    list_containers = Endpoint(asynchronous=False)
    aretrieve_container = Endpoint(asynchronous=True)
    retrieve_container = Endpoint(asynchronous=False)
    adelete_container = Endpoint(asynchronous=True)
    delete_container = Endpoint(asynchronous=False)
    list_container_files = Endpoint(asynchronous=True)
    alist_container_files = Endpoint(asynchronous=True)
    upload_container_file = Endpoint(asynchronous=True)
    aupload_container_file = Endpoint(asynchronous=True)
    retrieve_container_file = Endpoint(asynchronous=True)
    aretrieve_container_file = Endpoint(asynchronous=True)
    delete_container_file = Endpoint(asynchronous=True)
    adelete_container_file = Endpoint(asynchronous=True)
    # ast-grep-ignore: no-long-names
    retrieve_container_file_content = Endpoint(asynchronous=True)
    # ast-grep-ignore: no-long-names
    aretrieve_container_file_content = Endpoint(asynchronous=True)
    acreate_skill = Endpoint(asynchronous=True)
    alist_skills = Endpoint(asynchronous=True)
    aget_skill = Endpoint(asynchronous=True)
    adelete_skill = Endpoint(asynchronous=True)
    acreate_interaction = Endpoint(asynchronous=True)
    create_interaction = Endpoint(asynchronous=True)
    aget_interaction = Endpoint(asynchronous=True)
    get_interaction = Endpoint(asynchronous=True)
    adelete_interaction = Endpoint(asynchronous=True)
    delete_interaction = Endpoint(asynchronous=True)
    acancel_interaction = Endpoint(asynchronous=True)
    cancel_interaction = Endpoint(asynchronous=True)
    acreate_agent = Endpoint(asynchronous=True)
    create_agent = Endpoint(asynchronous=False)
    alist_agents = Endpoint(asynchronous=True)
    list_agents = Endpoint(asynchronous=False)
    aget_agent = Endpoint(asynchronous=True)
    get_agent = Endpoint(asynchronous=False)
    adelete_agent = Endpoint(asynchronous=True)
    delete_agent = Endpoint(asynchronous=False)
    alist_agent_versions = Endpoint(asynchronous=True)
    list_agent_versions = Endpoint(asynchronous=False)
