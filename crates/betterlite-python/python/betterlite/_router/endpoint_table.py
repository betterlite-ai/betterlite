import json
from base64 import b64encode
from collections.abc import Coroutine
from dataclasses import dataclass
from typing import Final, Generic, Literal, Protocol, TypeAlias, TypeVar, overload

from pydantic import BaseModel, JsonValue

from betterlite._completion.arguments import JSON, JSON_OBJECT, CallValue
from betterlite._completion.completion import MODEL
from betterlite._endpoints.payload import file_value
from betterlite._native import (
    NativeRouterChatStream,
    NativeRouterEndpoints,
    NativeRouterMessagesStream,
)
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
    kind: str, value: str | bytes | NativeRouterChatStream | NativeRouterMessagesStream,
) -> Answer:
    match value:
        case bytes():
            return value
        case NativeRouterMessagesStream():
            return MessagesStream(value)
        case NativeRouterChatStream():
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
    native: NativeRouterEndpoints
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
    def __init__(self, call_type: str, *, asynchronous: Mode) -> None:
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
        bound = BoundCall(instance.native_endpoints, self.call_type, self.name)
        return bound.acall if self.asynchronous else bound.sync


class EndpointTable:
    def __init__(self, native_endpoints: NativeRouterEndpoints) -> None:
        self.native_endpoints = native_endpoints

    acreate_assistants = Endpoint("assistants", asynchronous=True)
    adelete_assistant = Endpoint("assistants", asynchronous=True)
    aget_assistants = Endpoint("assistants", asynchronous=True)
    acreate_thread = Endpoint("assistants", asynchronous=True)
    aget_thread = Endpoint("assistants", asynchronous=True)
    a_add_message = Endpoint("assistants", asynchronous=True)
    aget_messages = Endpoint("assistants", asynchronous=True)
    arun_thread = Endpoint("assistants", asynchronous=True)
    amoderation = Endpoint("moderation", asynchronous=True)
    agenerate_content = Endpoint("agenerate_content", asynchronous=True)
    aadapter_generate_content = Endpoint("aadapter_generate_content", asynchronous=True)
    aresponses = Endpoint("aresponses", asynchronous=True)
    afile_delete = Endpoint("afile_delete", asynchronous=True)
    afile_content = Endpoint("afile_content", asynchronous=True)
    responses = Endpoint("responses", asynchronous=False)
    aget_responses = Endpoint("aget_responses", asynchronous=True)
    acancel_responses = Endpoint("acancel_responses", asynchronous=True)
    acompact_responses = Endpoint("acompact_responses", asynchronous=True)
    adelete_responses = Endpoint("adelete_responses", asynchronous=True)
    alist_input_items = Endpoint("alist_input_items", asynchronous=True)
    _arealtime = Endpoint("_arealtime", asynchronous=True)
    acreate_realtime_client_secret = Endpoint("acreate_realtime_client_secret", asynchronous=True)
    arealtime_calls = Endpoint("arealtime_calls", asynchronous=True)
    # ast-grep-ignore: no-long-names
    acreate_realtime_transcription_session = Endpoint(
        "acreate_realtime_transcription_session", asynchronous=True,
    )
    _aresponses_websocket = Endpoint("_aresponses_websocket", asynchronous=True)
    acreate_fine_tuning_job = Endpoint("acreate_fine_tuning_job", asynchronous=True)
    acancel_fine_tuning_job = Endpoint("acancel_fine_tuning_job", asynchronous=True)
    alist_fine_tuning_jobs = Endpoint("alist_fine_tuning_jobs", asynchronous=True)
    aretrieve_fine_tuning_job = Endpoint("aretrieve_fine_tuning_job", asynchronous=True)
    afile_list = Endpoint("alist_files", asynchronous=True)
    aimage_edit = Endpoint("aimage_edit", asynchronous=True)
    allm_passthrough_route = Endpoint("allm_passthrough_route", asynchronous=True)
    avector_store_search = Endpoint("avector_store_search", asynchronous=True)
    vector_store_search = Endpoint("vector_store_search", asynchronous=False)
    vector_store_create = Endpoint("vector_store_create", asynchronous=False)
    avector_store_retrieve = Endpoint("avector_store_retrieve", asynchronous=True)
    vector_store_retrieve = Endpoint("vector_store_retrieve", asynchronous=False)
    avector_store_list = Endpoint("avector_store_list", asynchronous=True)
    vector_store_list = Endpoint("vector_store_list", asynchronous=False)
    avector_store_update = Endpoint("avector_store_update", asynchronous=True)
    vector_store_update = Endpoint("vector_store_update", asynchronous=False)
    avector_store_delete = Endpoint("avector_store_delete", asynchronous=True)
    vector_store_delete = Endpoint("vector_store_delete", asynchronous=False)
    avector_store_file_create = Endpoint("avector_store_file_create", asynchronous=True)
    vector_store_file_create = Endpoint("vector_store_file_create", asynchronous=False)
    avector_store_file_list = Endpoint("avector_store_file_list", asynchronous=True)
    vector_store_file_list = Endpoint("vector_store_file_list", asynchronous=False)
    avector_store_file_retrieve = Endpoint("avector_store_file_retrieve", asynchronous=True)
    vector_store_file_retrieve = Endpoint("vector_store_file_retrieve", asynchronous=False)
    avector_store_file_content = Endpoint("avector_store_file_content", asynchronous=True)
    vector_store_file_content = Endpoint("vector_store_file_content", asynchronous=False)
    avector_store_file_update = Endpoint("avector_store_file_update", asynchronous=True)
    vector_store_file_update = Endpoint("vector_store_file_update", asynchronous=False)
    avector_store_file_delete = Endpoint("avector_store_file_delete", asynchronous=True)
    vector_store_file_delete = Endpoint("vector_store_file_delete", asynchronous=False)
    generate_content = Endpoint("generate_content", asynchronous=False)
    agenerate_content_stream = Endpoint("agenerate_content_stream", asynchronous=True)
    generate_content_stream = Endpoint("generate_content_stream", asynchronous=False)
    aocr = Endpoint("aocr", asynchronous=True)
    ocr = Endpoint("ocr", asynchronous=False)
    asearch = Endpoint("asearch", asynchronous=True)
    search = Endpoint("search", asynchronous=False)
    adecisions = Endpoint("adecisions", asynchronous=True)
    decisions = Endpoint("decisions", asynchronous=False)
    asystemone = Endpoint("asystemone", asynchronous=True)
    systemone = Endpoint("systemone", asynchronous=False)
    avideo_generation = Endpoint("avideo_generation", asynchronous=True)
    video_generation = Endpoint("video_generation", asynchronous=False)
    avideo_list = Endpoint("avideo_list", asynchronous=True)
    video_list = Endpoint("video_list", asynchronous=False)
    avideo_status = Endpoint("avideo_status", asynchronous=True)
    video_status = Endpoint("video_status", asynchronous=False)
    avideo_content = Endpoint("avideo_content", asynchronous=True)
    video_content = Endpoint("video_content", asynchronous=False)
    avideo_remix = Endpoint("avideo_remix", asynchronous=True)
    video_remix = Endpoint("video_remix", asynchronous=False)
    avideo_create_character = Endpoint("avideo_create_character", asynchronous=True)
    video_create_character = Endpoint("video_create_character", asynchronous=True)
    avideo_get_character = Endpoint("avideo_get_character", asynchronous=True)
    video_get_character = Endpoint("video_get_character", asynchronous=True)
    avideo_edit = Endpoint("avideo_edit", asynchronous=True)
    video_edit = Endpoint("video_edit", asynchronous=True)
    avideo_extension = Endpoint("avideo_extension", asynchronous=True)
    video_extension = Endpoint("video_extension", asynchronous=True)
    acreate_container = Endpoint("acreate_container", asynchronous=True)
    create_container = Endpoint("create_container", asynchronous=False)
    alist_containers = Endpoint("alist_containers", asynchronous=True)
    list_containers = Endpoint("list_containers", asynchronous=False)
    aretrieve_container = Endpoint("aretrieve_container", asynchronous=True)
    retrieve_container = Endpoint("retrieve_container", asynchronous=False)
    adelete_container = Endpoint("adelete_container", asynchronous=True)
    delete_container = Endpoint("delete_container", asynchronous=False)
    list_container_files = Endpoint("list_container_files", asynchronous=True)
    alist_container_files = Endpoint("alist_container_files", asynchronous=True)
    upload_container_file = Endpoint("upload_container_file", asynchronous=True)
    aupload_container_file = Endpoint("aupload_container_file", asynchronous=True)
    retrieve_container_file = Endpoint("retrieve_container_file", asynchronous=True)
    aretrieve_container_file = Endpoint("aretrieve_container_file", asynchronous=True)
    delete_container_file = Endpoint("delete_container_file", asynchronous=True)
    adelete_container_file = Endpoint("adelete_container_file", asynchronous=True)
    # ast-grep-ignore: no-long-names
    retrieve_container_file_content = Endpoint(
        "retrieve_container_file_content", asynchronous=True,
    )
    # ast-grep-ignore: no-long-names
    aretrieve_container_file_content = Endpoint(
        "aretrieve_container_file_content", asynchronous=True,
    )
    acreate_skill = Endpoint("acreate_skill", asynchronous=True)
    alist_skills = Endpoint("alist_skills", asynchronous=True)
    aget_skill = Endpoint("aget_skill", asynchronous=True)
    adelete_skill = Endpoint("adelete_skill", asynchronous=True)
    acreate_interaction = Endpoint("acreate_interaction", asynchronous=True)
    create_interaction = Endpoint("create_interaction", asynchronous=True)
    aget_interaction = Endpoint("aget_interaction", asynchronous=True)
    get_interaction = Endpoint("get_interaction", asynchronous=True)
    adelete_interaction = Endpoint("adelete_interaction", asynchronous=True)
    delete_interaction = Endpoint("delete_interaction", asynchronous=True)
    acancel_interaction = Endpoint("acancel_interaction", asynchronous=True)
    cancel_interaction = Endpoint("cancel_interaction", asynchronous=True)
    acreate_agent = Endpoint("acreate_agent", asynchronous=True)
    create_agent = Endpoint("create_agent", asynchronous=False)
    alist_agents = Endpoint("alist_agents", asynchronous=True)
    list_agents = Endpoint("list_agents", asynchronous=False)
    aget_agent = Endpoint("aget_agent", asynchronous=True)
    get_agent = Endpoint("get_agent", asynchronous=False)
    adelete_agent = Endpoint("adelete_agent", asynchronous=True)
    delete_agent = Endpoint("delete_agent", asynchronous=False)
    alist_agent_versions = Endpoint("alist_agent_versions", asynchronous=True)
    list_agent_versions = Endpoint("list_agent_versions", asynchronous=False)
