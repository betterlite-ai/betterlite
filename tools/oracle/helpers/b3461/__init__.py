from collections.abc import Mapping, Sequence
from typing import Final, Literal, Protocol, TypeAlias, TypedDict, runtime_checkable

from litellm.rag.rag_query import RAGQuery
from litellm.types.utils import ModelResponse
from pydantic import BaseModel, ConfigDict, JsonValue, TypeAdapter


@runtime_checkable
class RagQueryView(Protocol):
    def extract_query_from_messages(self, messages: Sequence[JsonValue]) -> JsonValue: ...

    def build_context_message(self, chunks: Sequence[JsonValue]) -> JsonValue: ...

    def extract_documents_from_search(
        self, search: Mapping[str, JsonValue]
    ) -> list[JsonValue]: ...

    def get_top_chunks_from_rerank(
        self, search: Mapping[str, JsonValue], rerank: Mapping[str, JsonValue]
    ) -> list[JsonValue]: ...

    def add_search_results_to_response(
        self,
        response: ModelResponse,
        search: Mapping[str, JsonValue],
        rerank: Mapping[str, JsonValue] | None = None,
    ) -> ModelResponse: ...


class RagQueryRecord(BaseModel):
    model_config = ConfigDict(arbitrary_types_allowed=True)
    module: RagQueryView


QUERY_VALUES: Final = {"module": RAGQuery}
QUERY: Final = RagQueryRecord.model_validate(QUERY_VALUES).module


class ExtractQueryCall(TypedDict):
    function: Literal["extract_query"]
    messages: list[JsonValue]


class ContextMessageCall(TypedDict):
    function: Literal["context_message"]
    chunks: list[JsonValue]


class DocumentsCall(TypedDict):
    function: Literal["documents"]
    search: dict[str, JsonValue]


class TopChunksCall(TypedDict):
    function: Literal["top_chunks"]
    search: dict[str, JsonValue]
    rerank: dict[str, JsonValue]


class AttachCall(TypedDict):
    function: Literal["attach_results"]
    choices: list[JsonValue]
    search: dict[str, JsonValue]
    rerank: dict[str, JsonValue] | None


class AttachMessageView(TypedDict):
    provider_specific_fields: dict[str, JsonValue] | None


class AttachChoiceView(TypedDict):
    message: AttachMessageView


class AttachView(TypedDict):
    choices: list[AttachChoiceView]


ATTACH_VIEW: Final[TypeAdapter[AttachView]] = TypeAdapter(AttachView)

Input: TypeAlias = (
    ExtractQueryCall | ContextMessageCall | DocumentsCall | TopChunksCall | AttachCall
)


def attach(call: AttachCall) -> JsonValue:
    response = ModelResponse(choices=call["choices"])
    rewritten = QUERY.add_search_results_to_response(response, call["search"], call["rerank"])
    view = ATTACH_VIEW.validate_json(rewritten.model_dump_json())
    fields: list[JsonValue] = [
        choice["message"]["provider_specific_fields"] for choice in view["choices"]
    ]
    return {"provider_fields": fields}


def run(input_value: Input) -> JsonValue:
    answer: JsonValue = None
    match input_value["function"]:
        case "extract_query":
            answer = {"query": QUERY.extract_query_from_messages(input_value["messages"])}
        case "context_message":
            answer = {"message": QUERY.build_context_message(input_value["chunks"])}
        case "documents":
            answer = {"documents": QUERY.extract_documents_from_search(input_value["search"])}
        case "top_chunks":
            chunks = QUERY.get_top_chunks_from_rerank(input_value["search"], input_value["rerank"])
            answer = {"chunks": chunks}
        case "attach_results":
            answer = attach(input_value)
    return answer
