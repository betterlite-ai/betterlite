import asyncio
import base64
import importlib
import inspect
import json
from types import ModuleType
from typing import ClassVar, Final

import pytest
from pydantic import JsonValue, TypeAdapter

from betterlite._completion.errors import UnsupportedCallArgument
from betterlite._completion.stream import CustomStreamWrapper
from betterlite._cost.objects import private_fields
from betterlite.rag import main as rag_main
from betterlite.rag.main import (
    aingest,
    aquery,
    get_ingestion_class,
    ingest,
    query,
    rag_ingest,
)
from betterlite.rag.utils import get_rag_ingestion_class, get_rag_transformation_class
from betterlite.types.rag import RAGIngestResponse
from betterlite.types.utils import ModelResponse

REFERENCE: Final[ModuleType] = importlib.import_module("litellm")
REFERENCE_MAIN: Final[ModuleType] = importlib.import_module("litellm.rag.main")
REFERENCE_UTILS: Final[ModuleType] = importlib.import_module("litellm.rag.utils")

SESSION: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
REQUEST: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])

ANSWER_TEXT: Final = "the answer"
COMPLETED_ID: Final = "store-1"
FILE_ID: Final = "file-1"
RESPONSE_COST: Final = 0.42
UNSUPPORTED_PROVIDER: Final = "not_a_provider"
SUPPORTED: Final = "openai, bedrock, gemini, s3_vectors, vertex_ai"
UTILS_SUPPORTED: Final = "['openai', 'bedrock', 'vertex_ai']"

CHAT_BODY: Final[dict[str, JsonValue]] = {
    "id": "chatcmpl-1",
    "created": 1_700_000_000,
    "model": "gpt-4o",
    "object": "chat.completion",
    "choices": [
        {
            "index": 0,
            "message": {
                "role": "assistant",
                "content": ANSWER_TEXT,
                "provider_specific_fields": {"search_results": {"data": []}},
            },
            "finish_reason": "stop",
        }
    ],
    "_hidden_params": {"response_cost": RESPONSE_COST},
}
STREAM_CHUNKS: Final[list[str]] = [
    json.dumps(
        {
            "id": "chatcmpl-1",
            "created": 1_700_000_000,
            "model": "gpt-4o",
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "hi"}}],
        }
    )
]
COMPLETED: Final[dict[str, JsonValue]] = {
    "id": COMPLETED_ID,
    "status": "completed",
    "vector_store_id": COMPLETED_ID,
    "file_id": FILE_ID,
}


def parameters(signature: inspect.Signature) -> list[tuple[str, str]]:
    return [(parameter.name, str(parameter.kind)) for parameter in signature.parameters.values()]


# The one native class each call builds, with the settings text and request it was handed.
class FakeSession:
    settings: ClassVar[list[str]] = []
    requests: ClassVar[list[dict[str, JsonValue]]] = []
    answer: ClassVar[JsonValue] = None

    def __init__(self, settings: str) -> None:
        FakeSession.settings.append(settings)

    def answer_text(self, request: str) -> str:
        FakeSession.requests.append(REQUEST.validate_json(request))
        return json.dumps(FakeSession.answer)

    def ingest(self, request: str, _blobs: list[bytes]) -> str:
        return self.answer_text(request)

    async def aingest(self, request: str, _blobs: list[bytes]) -> str:
        return self.answer_text(request)

    def query(self, request: str, _blobs: list[bytes]) -> str:
        return self.answer_text(request)

    async def aquery(self, request: str, _blobs: list[bytes]) -> str:
        return self.answer_text(request)


@pytest.fixture
def fake(monkeypatch: pytest.MonkeyPatch) -> type[FakeSession]:
    FakeSession.settings = []
    FakeSession.requests = []
    FakeSession.answer = COMPLETED
    monkeypatch.setattr(rag_main, "NativeRagSession", FakeSession)
    return FakeSession


def test_ingest_signature() -> None:
    assert parameters(inspect.signature(ingest)) == parameters(
        inspect.signature(REFERENCE.ingest)
    )
    assert parameters(inspect.signature(aingest)) == parameters(
        inspect.signature(REFERENCE.aingest)
    )


def test_query_signature() -> None:
    assert parameters(inspect.signature(query)) == parameters(
        inspect.signature(REFERENCE.query)
    )
    assert parameters(inspect.signature(aquery)) == parameters(
        inspect.signature(REFERENCE.aquery)
    )


def test_get_ingestion_class_signature() -> None:
    assert parameters(inspect.signature(get_ingestion_class)) == parameters(
        inspect.signature(REFERENCE_MAIN.get_ingestion_class)
    )
    assert parameters(inspect.signature(get_rag_ingestion_class)) == parameters(
        inspect.signature(REFERENCE_UTILS.get_rag_ingestion_class)
    )
    assert parameters(inspect.signature(get_rag_transformation_class)) == parameters(
        inspect.signature(REFERENCE_UTILS.get_rag_transformation_class)
    )


def ingest_options() -> dict[str, JsonValue]:
    return {"vector_store": {"custom_llm_provider": "openai", "vector_store_id": COMPLETED_ID}}


def test_ingest_calls_the_native_session(fake: type[FakeSession]) -> None:
    answer = ingest(
        ingest_options=ingest_options(),
        file_data=("doc.txt", b"Hello", "text/plain"),
    )
    settings = SESSION.validate_json(fake.settings[0])
    request = fake.requests[0]
    assert settings["entry"] == "ingest"
    assert request["file_data"] == {
        "filename": "doc.txt",
        "content": base64.b64encode(b"Hello").decode("ascii"),
        "content_type": "text/plain",
    }
    expected: RAGIngestResponse = {
        "id": COMPLETED_ID,
        "status": "completed",
        "vector_store_id": COMPLETED_ID,
        "file_id": FILE_ID,
    }
    assert answer == expected


def test_rag_ingest_calls_the_native_session(fake: type[FakeSession]) -> None:
    assert rag_ingest is ingest
    answer = rag_ingest(ingest_options=ingest_options(), file_url="https://example.test/doc.pdf")
    assert fake.requests[0]["file_url"] == "https://example.test/doc.pdf"
    assert answer["status"] == "completed"


def test_aingest_calls_the_native_session(fake: type[FakeSession]) -> None:
    answer = asyncio.run(
        aingest(ingest_options=ingest_options(), file_id=FILE_ID)
    )
    assert fake.requests[0]["file_id"] == FILE_ID
    assert answer["id"] == COMPLETED_ID


def test_ingest_calls_the_json_file_form(fake: type[FakeSession]) -> None:
    content = base64.b64encode(b"Hello").decode("ascii")
    _ = ingest(ingest_options=ingest_options(), file={"content": content})
    assert fake.requests[0]["file_data"] == {
        "filename": "document",
        "content": content,
        "content_type": "application/octet-stream",
    }


def test_query_calls_the_native_session(fake: type[FakeSession]) -> None:
    fake.answer = {"kind": "response", "body": CHAT_BODY}
    response = query(
        model="gpt-4o",
        messages=[{"role": "user", "content": "who wrote this"}],
        retrieval_config={"vector_store_id": COMPLETED_ID},
        temperature=0.2,
    )
    settings = SESSION.validate_json(fake.settings[0])
    request = fake.requests[0]
    assert settings["entry"] == "query"
    assert request["model"] == "gpt-4o"
    assert request["retrieval_config"] == {"vector_store_id": COMPLETED_ID}
    assert request["extras"] == {"temperature": 0.2}
    assert isinstance(response, ModelResponse)
    assert response.choices[0].message.provider_specific_fields == {
        "search_results": {"data": []}
    }
    assert private_fields(response)["response_cost"] == RESPONSE_COST


def test_query_calls_stream_the_chunks(fake: type[FakeSession]) -> None:
    fake.answer = {"kind": "stream", "chunks": STREAM_CHUNKS}
    answer = query(
        model="gpt-4o",
        messages=[{"role": "user", "content": "who wrote this"}],
        retrieval_config={"vector_store_id": COMPLETED_ID},
        stream=True,
    )
    assert isinstance(answer, CustomStreamWrapper)
    chunks = list(answer)
    assert len(chunks) == 1
    assert chunks[0].choices[0].delta.content == "hi"


def test_aquery_calls_the_native_session(fake: type[FakeSession]) -> None:
    fake.answer = {"kind": "response", "body": CHAT_BODY}
    answer = asyncio.run(
        aquery(
            model="gpt-4o",
            messages=[{"role": "user", "content": "who wrote this"}],
            retrieval_config={"vector_store_id": COMPLETED_ID},
        )
    )
    assert isinstance(answer, ModelResponse)
    assert answer.choices[0].message.content == ANSWER_TEXT


def test_ingest_error_for_an_unsupported_provider(fake: type[FakeSession]) -> None:
    with pytest.raises(ValueError) as ours:
        _ = ingest(ingest_options={"vector_store": {"custom_llm_provider": UNSUPPORTED_PROVIDER}})
    with pytest.raises(ValueError) as theirs:
        _ = REFERENCE_MAIN.get_ingestion_class(UNSUPPORTED_PROVIDER)
    assert str(ours.value) == str(theirs.value)
    assert str(ours.value) == (
        f"Provider '{UNSUPPORTED_PROVIDER}' is not supported for RAG ingestion. "
        f"Supported providers: {SUPPORTED}"
    )
    assert fake.settings == []


def test_rag_utils_error_for_an_unsupported_provider() -> None:
    with pytest.raises(ValueError) as ours:
        _ = get_rag_ingestion_class(UNSUPPORTED_PROVIDER)
    with pytest.raises(ValueError) as theirs:
        _ = REFERENCE_UTILS.get_rag_ingestion_class(UNSUPPORTED_PROVIDER)
    assert str(ours.value) == str(theirs.value)
    assert str(ours.value) == (
        f"RAG ingestion not supported for provider: {UNSUPPORTED_PROVIDER}. "
        f"Supported providers: {UTILS_SUPPORTED}"
    )


def test_rag_utils_supported_providers() -> None:
    # betterlite answers the provider name where LiteLLM answers its ingestion class
    assert get_rag_ingestion_class("bedrock") == "bedrock"
    assert isinstance(REFERENCE_UTILS.get_rag_ingestion_class("bedrock"), type)
    assert get_rag_transformation_class("vertex_ai") == "vertex_ai"
    assert get_rag_transformation_class("openai") is None
    assert REFERENCE_UTILS.get_rag_transformation_class("openai") is None


def test_ingest_unsupported_router(fake: type[FakeSession]) -> None:
    with pytest.raises(UnsupportedCallArgument) as raised:
        _ = ingest(ingest_options=ingest_options(), router="router")
    assert raised.value.argument == "router"
    assert fake.settings == []


def test_aingest_unsupported_shared_session(fake: type[FakeSession]) -> None:
    with pytest.raises(UnsupportedCallArgument) as raised:
        _ = asyncio.run(aingest(ingest_options=ingest_options(), shared_session="session"))
    assert raised.value.argument == "shared_session"
    assert fake.settings == []


def test_query_unsupported_router(fake: type[FakeSession]) -> None:
    with pytest.raises(UnsupportedCallArgument) as raised:
        _ = query(
            model="gpt-4o",
            messages=[{"role": "user", "content": "who wrote this"}],
            retrieval_config={"vector_store_id": COMPLETED_ID},
            router="router",
        )
    assert raised.value.argument == "router"
    assert fake.settings == []


def test_aquery_unsupported_client(fake: type[FakeSession]) -> None:
    with pytest.raises(UnsupportedCallArgument) as raised:
        _ = asyncio.run(
            aquery(
                model="gpt-4o",
                messages=[{"role": "user", "content": "who wrote this"}],
                retrieval_config={"vector_store_id": COMPLETED_ID},
                client="client",
            )
        )
    assert raised.value.argument == "client"
    assert fake.settings == []
