import asyncio
import base64
import json
from collections.abc import Awaitable, Callable, Mapping
from typing import Final, Literal, Protocol

from pydantic import JsonValue, TypeAdapter
from typing_extensions import NotRequired, TypedDict

import betterlite
from betterlite._completion.arguments import MESSAGES, settings_snapshot
from betterlite._completion.errors import UnsupportedCallArgument
from betterlite._completion.stream import CustomStreamWrapper, response_from_wire
from betterlite._completion.wire import RESPONSE
from betterlite._cost.objects import private_fields
from betterlite._embeddings.embedding import SETTINGS as EMBEDDING_SETTINGS
from betterlite._endpoints import acall_native, call_native, read_settings, to_call_payload
from betterlite._endpoints.payload import LOGGER, LOGGER_FN_DROPPED, CallValue
from betterlite._native import NativeRagError, NativeRagSession
from betterlite._rerank.limits import rerank_settings
from betterlite._settings.cost import cost_discount_config, cost_margin_config, model_cost
from betterlite._text.stream import ChunkList
from betterlite.evals._runs import CREDENTIALS, CredentialEntry
from betterlite.types.llms.openai import AllMessageValues
from betterlite.types.rag import RAGIngestResponse, RAGRerankConfig, RAGRetrievalConfig
from betterlite.types.utils import ModelResponse

# litellm/rag/main.py: the provider whose class runs an ingest pipeline.
INGESTION_REGISTRY: Final[dict[str, str]] = {
    "openai": "openai",
    "bedrock": "bedrock",
    "gemini": "gemini",
    "s3_vectors": "s3_vectors",
    "vertex_ai": "vertex_ai",
}
FIELDS: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])


class VectorStoreOptions(TypedDict, total=False):
    custom_llm_provider: str | None


class IngestOptions(TypedDict, total=False):
    vector_store: VectorStoreOptions | None


class IngestAnswer(TypedDict):
    id: str
    status: Literal["completed", "in_progress", "failed"]
    vector_store_id: NotRequired[str | None]
    file_id: NotRequired[str | None]
    error: NotRequired[str | None]


class QueryOptions(TypedDict):
    rerank: RAGRerankConfig | None
    stream: bool
    vector_store_params: Mapping[str, JsonValue] | None


class AnswerKind(TypedDict):
    kind: Literal["response", "stream"]


class ResponseAnswer(TypedDict):
    body: dict[str, JsonValue]


class StreamAnswer(TypedDict):
    chunks: list[str]


OPTIONS: Final[TypeAdapter[IngestOptions]] = TypeAdapter(IngestOptions)
INGEST_ANSWER: Final[TypeAdapter[IngestAnswer]] = TypeAdapter(IngestAnswer)
ANSWER_KIND: Final[TypeAdapter[AnswerKind]] = TypeAdapter(AnswerKind)
RESPONSE_ANSWER: Final[TypeAdapter[ResponseAnswer]] = TypeAdapter(ResponseAnswer)
STREAM_ANSWER: Final[TypeAdapter[StreamAnswer]] = TypeAdapter(StreamAnswer)


# The native session's calls: the sync entries block on them, the async entries await them.
class RagSession(Protocol):
    def query(self, request: str, blobs: list[bytes], /) -> str: ...

    def aingest(self, request: str, blobs: list[bytes], /) -> Awaitable[str]: ...

    def aquery(self, request: str, blobs: list[bytes], /) -> Awaitable[str]: ...


SESSION_FACTORY: Callable[[str], RagSession] = NativeRagSession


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
    file_data: tuple[str, bytes, str] | None = None, file: Mapping[str, str] | None = None,
    file_url: str | None = None, file_id: str | None = None,
    timeout: float | None = None, **kwargs: CallValue,
) -> RAGIngestResponse | Awaitable[RAGIngestResponse]:
    if kwargs.pop("aingest", None) is True:
        return aingest(ingest_options, file_data, file, file_url, file_id, timeout, **kwargs)
    return asyncio.run(
        aingest(ingest_options, file_data, file, file_url, file_id, timeout, **kwargs)
    )


async def aingest(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L138-L147
    ingest_options: Mapping[str, JsonValue],
    file_data: tuple[str, bytes, str] | None = None, file: Mapping[str, str] | None = None,
    file_url: str | None = None, file_id: str | None = None,
    timeout: float | None = None,  # noqa: ARG001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L145
    **kwargs: CallValue,
) -> RAGIngestResponse:
    request = ingest_request(ingest_options, file_data, file, file_url, file_id)
    _ = extra_arguments(kwargs)
    session = SESSION_FACTORY(session_text("ingest"))
    answer = await acall_native(session.aingest, to_call_payload(request), NativeRagError)
    return ingest_response(answer)


def query(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L402-L410
    model: str, messages: list[AllMessageValues], retrieval_config: RAGRetrievalConfig,
    rerank: RAGRerankConfig | None = None,
    stream: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L408
    vector_store_params: Mapping[str, JsonValue] | None = None, **kwargs: CallValue,
) -> ModelResponse | CustomStreamWrapper | Awaitable[ModelResponse | CustomStreamWrapper]:
    if kwargs.pop("aquery", None) is True:
        return aquery(
            model, messages, retrieval_config, rerank, stream, vector_store_params, **kwargs
        )
    options: Final[QueryOptions] = {
        "rerank": rerank,
        "stream": stream,
        "vector_store_params": vector_store_params,
    }
    request = query_request(model, messages, retrieval_config, options, kwargs)
    session = SESSION_FACTORY(session_text("query"))
    answer = call_native(session.query, to_call_payload(request), NativeRagError)
    return query_response(answer)


async def aquery(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L353-L361
    model: str, messages: list[AllMessageValues], retrieval_config: RAGRetrievalConfig,
    rerank: RAGRerankConfig | None = None,
    stream: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/rag/main.py#L359
    vector_store_params: Mapping[str, JsonValue] | None = None, **kwargs: CallValue,
) -> ModelResponse | CustomStreamWrapper:
    options: Final[QueryOptions] = {
        "rerank": rerank,
        "stream": stream,
        "vector_store_params": vector_store_params,
    }
    request = query_request(model, messages, retrieval_config, options, kwargs)
    payload = to_call_payload(request)
    session = SESSION_FACTORY(session_text("query"))
    answer = await acall_native(session.aquery, payload, NativeRagError)
    return query_response(answer)


# litellm.rag.rag_ingest and litellm.rag.arag_ingest are the same calls under another name.
rag_ingest = ingest
arag_ingest = aingest


def ingest_request(
    ingest_options: Mapping[str, JsonValue],
    file_data: tuple[str, bytes, str] | None,
    file: Mapping[str, str] | None,
    file_url: str | None,
    file_id: str | None,
) -> dict[str, CallValue]:
    options: Final = OPTIONS.validate_python(ingest_options)
    vector_store: Final = options.get("vector_store")
    named: Final = None if vector_store is None else vector_store.get("custom_llm_provider")
    provider = "openai" if named is None else named
    get_ingestion_class(provider)
    return {
        "ingest_options": FIELDS.validate_python(ingest_options),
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
        given_filename: Final = file.get("filename")
        given_content: Final = file.get("content")
        given_content_type: Final = file.get("content_type")
        return {
            "filename": "document" if given_filename is None else given_filename,
            "content": "" if given_content is None else given_content,
            "content_type": (
                "application/octet-stream" if given_content_type is None else given_content_type
            ),
        }
    return None


def ingest_response(answer: JsonValue) -> RAGIngestResponse:
    data: Final = INGEST_ANSWER.validate_python(answer)
    store_id: Final = data.get("vector_store_id")
    response: RAGIngestResponse = {
        "id": data["id"],
        "status": data["status"],
        "vector_store_id": "" if store_id is None else store_id,
        "file_id": data.get("file_id"),
    }
    error: Final = data.get("error")
    if error is not None:
        response["error"] = error
    return response


def query_request(
    model: str,
    messages: list[AllMessageValues],
    retrieval_config: RAGRetrievalConfig,
    options: QueryOptions,
    kwargs: Mapping[str, CallValue],
) -> dict[str, CallValue]:
    rerank: Final = options["rerank"]
    return {
        "model": model,
        "messages": MESSAGES.validate_python(messages),
        "retrieval_config": FIELDS.validate_python(retrieval_config),
        "rerank": None if rerank is None else FIELDS.validate_python(rerank),
        "stream": options["stream"],
        "vector_store_params": (
            None
            if options["vector_store_params"] is None
            else FIELDS.validate_python(options["vector_store_params"])
        ),
        "extras": extra_arguments(kwargs),
    }


# LiteLLM's Python clients, its router and its logger never cross into the Rust session.
def extra_arguments(kwargs: Mapping[str, CallValue]) -> dict[str, CallValue]:
    values: Final = dict(kwargs)
    for flag in ("aingest", "aquery"):
        values.pop(flag, None)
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
    hidden: Final = body.get("_hidden_params")
    private: Final = private_fields(response)
    if hidden is not None:
        private["_hidden_params"] = FIELDS.validate_python(hidden)
    return response


# One session per call: the ports aingest needs, or the wheel sessions aquery borrows.
def session_text(entry: Literal["ingest", "query"]) -> str:
    if entry == "ingest":
        credentials: Final[list[CredentialEntry]] = CREDENTIALS.validate_python(
            betterlite.credential_list
        )
        return json.dumps(
            {
                "entry": "ingest",
                "credentials": credentials,
                "embedding": read_settings(EMBEDDING_SETTINGS),
            }
        )
    return json.dumps(
        {
            "entry": "query",
            "completion_session": {},
            "completion_settings": settings_snapshot(),
            "vector_store": read_settings(("api_base", "api_key", "openai_key", "organization")),
            "rerank": rerank_settings(),
            "cost": {
                "model_cost": model_cost,
                "cost_discount_config": FIELDS.validate_python(cost_discount_config),
                "cost_margin_config": FIELDS.validate_python(cost_margin_config),
            },
        }
    )
