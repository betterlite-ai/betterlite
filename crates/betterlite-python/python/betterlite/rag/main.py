from __future__ import annotations

import base64
import json
from collections.abc import Mapping
from typing import Final, Literal

from pydantic import JsonValue, TypeAdapter
from typing_extensions import NotRequired, TypedDict

from betterlite._completion.arguments import MESSAGES, settings_snapshot
from betterlite._completion.errors import UnsupportedCallArgument
from betterlite._completion.stream import CustomStreamWrapper, response_from_wire
from betterlite._completion.wire import RESPONSE
from betterlite._endpoints import CallValue, acall_native, call_native, read_settings, to_call_payload
from betterlite._endpoints.payload import LOGGER, LOGGER_FN_DROPPED
from betterlite._native import NativeRagError, NativeRagSession
from betterlite._settings.cost import cost_discount_config, cost_margin_config, model_cost
from betterlite._text.stream import ChunkList
from betterlite.types.llms.openai import AllMessageValues
from betterlite.types.rag import RAGIngestResponse, RAGRetrievalConfig, RAGRerankConfig
from betterlite.types.utils import ModelResponse

# litellm/rag/main.py: the provider whose class runs an ingest pipeline.
INGESTION_REGISTRY: Final[dict[str, str]] = {
    "openai": "openai",
    "bedrock": "bedrock",
    "gemini": "gemini",
    "s3_vectors": "s3_vectors",
    "vertex_ai": "vertex_ai",
}
DEFAULT_PROVIDER: Final = "openai"
DEFAULT_FILENAME: Final = "document"
DEFAULT_CONTENT_TYPE: Final = "application/octet-stream"
VECTOR_STORE_SETTINGS: Final[tuple[str, ...]] = ("api_base", "api_key", "openai_key", "organization")
EMBEDDING_SETTINGS: Final[tuple[str, ...]] = ("api_base", "api_key")
COST_SETTINGS: Final[dict[str, object]] = {
    "model_cost": model_cost,
    "cost_discount_config": cost_discount_config,
    "cost_margin_config": cost_margin_config,
}
HIDDEN_KEY: Final = "_hidden_params"

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
RETRIEVAL: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
RERANK: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
STORE_PARAMS: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])


class VectorStoreOptions(TypedDict, total=False):
    custom_llm_provider: str


class IngestOptions(TypedDict, total=False):
    vector_store: VectorStoreOptions


class IngestAnswer(TypedDict):
    id: str
    status: Literal["completed", "in_progress", "failed"]
    vector_store_id: NotRequired[str | None]
    file_id: NotRequired[str | None]
    error: NotRequired[str | None]


class AnswerKind(TypedDict):
    kind: Literal["response", "stream"]


class ResponseAnswer(TypedDict):
    kind: Literal["response"]
    body: dict[str, JsonValue]


class StreamAnswer(TypedDict):
    kind: Literal["stream"]
    chunks: list[str]


OPTIONS: Final[TypeAdapter[IngestOptions]] = TypeAdapter(IngestOptions)
INGEST_ANSWER: Final[TypeAdapter[IngestAnswer]] = TypeAdapter(IngestAnswer)
ANSWER_KIND: Final[TypeAdapter[AnswerKind]] = TypeAdapter(AnswerKind)
RESPONSE_ANSWER: Final[TypeAdapter[ResponseAnswer]] = TypeAdapter(ResponseAnswer)
STREAM_ANSWER: Final[TypeAdapter[StreamAnswer]] = TypeAdapter(StreamAnswer)
HIDDEN: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])


def get_ingestion_class(provider: str) -> str:
    ingestion_class: Final = INGESTION_REGISTRY.get(provider)
    if ingestion_class is None:
        supported: Final = ", ".join(INGESTION_REGISTRY.keys())
        raise ValueError(
            f"Provider '{provider}' is not supported for RAG ingestion. "
            f"Supported providers: {supported}"
        )
    return ingestion_class


def ingest(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L451-L460
    ingest_options: Mapping[str, JsonValue],
    file_data: tuple[str, bytes, str] | None = None,
    file: Mapping[str, str] | None = None,
    file_url: str | None = None,
    file_id: str | None = None,
    timeout: float | None = None,  # noqa: ARG001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L458
    **kwargs: CallValue,
) -> RAGIngestResponse:
    request = ingest_request(ingest_options, file_data, file, file_url, file_id, kwargs)
    session = NativeRagSession(ingest_session())
    answer = call_native(session.ingest, to_call_payload(request), NativeRagError)
    return ingest_response(answer)


async def aingest(  # noqa: PLR0913, PLR0917, ASYNC109  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L138-L147
    ingest_options: Mapping[str, JsonValue],
    file_data: tuple[str, bytes, str] | None = None,
    file: Mapping[str, str] | None = None,
    file_url: str | None = None,
    file_id: str | None = None,
    timeout: float | None = None,  # noqa: ARG001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L145
    **kwargs: CallValue,
) -> RAGIngestResponse:
    request = ingest_request(ingest_options, file_data, file, file_url, file_id, kwargs)
    session = NativeRagSession(ingest_session())
    answer = await acall_native(session.aingest, to_call_payload(request), NativeRagError)
    return ingest_response(answer)


def query(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L402-L410
    model: str,
    messages: list[AllMessageValues],
    retrieval_config: RAGRetrievalConfig,
    rerank: RAGRerankConfig | None = None,
    stream: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L408
    vector_store_params: Mapping[str, JsonValue] | None = None,
    **kwargs: CallValue,
) -> ModelResponse | CustomStreamWrapper:
    request = query_request(model, messages, retrieval_config, rerank, stream, vector_store_params, kwargs)
    session = NativeRagSession(query_session())
    answer = call_native(session.query, to_call_payload(request), NativeRagError)
    return query_response(answer)


async def aquery(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L353-L361
    model: str,
    messages: list[AllMessageValues],
    retrieval_config: RAGRetrievalConfig,
    rerank: RAGRerankConfig | None = None,
    stream: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L359
    vector_store_params: Mapping[str, JsonValue] | None = None,
    **kwargs: CallValue,
) -> ModelResponse | CustomStreamWrapper:
    request = query_request(model, messages, retrieval_config, rerank, stream, vector_store_params, kwargs)
    session = NativeRagSession(query_session())
    answer = await acall_native(session.aquery, to_call_payload(request), NativeRagError)
    return query_response(answer)


# litellm.rag.rag_ingest and litellm.rag.arag_ingest are the same calls under another name.
rag_ingest = ingest
arag_ingest = aingest


def ingest_request(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L94-L99
    ingest_options: Mapping[str, JsonValue],
    file_data: tuple[str, bytes, str] | None,
    file: Mapping[str, str] | None,
    file_url: str | None,
    file_id: str | None,
    kwargs: Mapping[str, CallValue],
) -> dict[str, CallValue]:
    options: Final = OPTIONS.validate_python(ingest_options)
    vector_store: Final = options.get("vector_store")
    provider: Final = (
        DEFAULT_PROVIDER
        if vector_store is None
        else vector_store.get("custom_llm_provider", DEFAULT_PROVIDER)
    )
    get_ingestion_class(provider)
    _ = extra_arguments(kwargs)
    return {
        "ingest_options": JSON.validate_python(ingest_options),
        "file_data": file_dict(file_data, file),
        "file": None,
        "file_url": file_url,
        "file_id": file_id,
    }


def file_dict(
    file_data: tuple[str, bytes, str] | None, file: Mapping[str, str] | None
) -> dict[str, JsonValue] | None:
    if file_data is not None:
        filename, content, content_type = file_data
        return {
            "filename": filename,
            "content": base64.b64encode(content).decode("ascii"),
            "content_type": content_type,
        }
    if file is not None:
        return {
            "filename": file.get("filename", DEFAULT_FILENAME),
            "content": file.get("content", ""),
            "content_type": file.get("content_type", DEFAULT_CONTENT_TYPE),
        }
    return None


def ingest_response(answer: JsonValue) -> RAGIngestResponse:
    data: Final = INGEST_ANSWER.validate_python(answer)
    response: RAGIngestResponse = {
        "id": data["id"],
        "status": data["status"],
        "vector_store_id": data.get("vector_store_id") or "",
        "file_id": data.get("file_id"),
    }
    error: Final = data.get("error")
    if error is not None:
        response["error"] = error
    return response


def query_request(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L226-L233
    model: str,
    messages: list[AllMessageValues],
    retrieval_config: RAGRetrievalConfig,
    rerank: RAGRerankConfig | None,
    stream: bool,  # noqa: FBT001
    vector_store_params: Mapping[str, JsonValue] | None,
    kwargs: Mapping[str, CallValue],
) -> dict[str, CallValue]:
    return {
        "model": model,
        "messages": MESSAGES.validate_python(messages),
        "retrieval_config": RETRIEVAL.validate_python(retrieval_config),
        "rerank": None if rerank is None else RERANK.validate_python(rerank),
        "stream": stream,
        "vector_store_params": (
            None if vector_store_params is None else STORE_PARAMS.validate_python(vector_store_params)
        ),
        "extras": extra_arguments(kwargs),
    }


# LiteLLM's Python clients, its router and its logger never cross into the Rust session.
def extra_arguments(kwargs: Mapping[str, CallValue]) -> dict[str, CallValue]:
    values: Final = dict(kwargs)
    if values.pop("router", None) is not None:
        raise UnsupportedCallArgument("router")
    for name in ("client", "shared_session"):
        if values.pop(name, None) is not None:
            raise UnsupportedCallArgument(name)
    values.pop("litellm_logging_obj", None)
    logger_fn: Final = values.pop("logger_fn", None)
    if logger_fn is not None:
        LOGGER.warning(LOGGER_FN_DROPPED)
    return values


def query_response(answer: JsonValue) -> ModelResponse | CustomStreamWrapper:
    kind: Final = ANSWER_KIND.validate_python(answer)
    if kind["kind"] == "response":
        return response_from_body(RESPONSE_ANSWER.validate_python(answer)["body"])
    return CustomStreamWrapper(ChunkList(STREAM_ANSWER.validate_python(answer)["chunks"]))


# add_search_results_to_response rewrites the settled body; the folded sub-call cost stays private.
def response_from_body(body: dict[str, JsonValue]) -> ModelResponse:
    response: Final = response_from_wire(RESPONSE.validate_python(body))
    hidden: Final = body.get(HIDDEN_KEY)
    if hidden is not None:
        private: Final = response.__pydantic_private__
        if private is not None:
            private[HIDDEN_KEY] = HIDDEN.validate_python(hidden)
    return response


# One session per entry: the ports aingest needs, or the wheel sessions aquery borrows.
def ingest_session() -> str:
    return json.dumps(
        {
            "entry": "ingest",
            "credentials": [],
            "embedding": read_settings(EMBEDDING_SETTINGS),
        }
    )


def query_session() -> str:
    return json.dumps(
        {
            "entry": "query",
            "completion_session": {},
            "completion_settings": settings_snapshot(),
            "vector_store": read_settings(VECTOR_STORE_SETTINGS),
            "rerank": {},
            "cost": COST_SETTINGS,
        }
    )
