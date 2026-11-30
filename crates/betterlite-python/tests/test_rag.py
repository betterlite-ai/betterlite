import asyncio
import base64
import importlib
import inspect
import json
import logging
from collections.abc import Awaitable, Generator
from contextlib import contextmanager
from typing import ClassVar, Final, Protocol

import pytest
from pydantic import JsonValue, TypeAdapter

import betterlite
from betterlite import rag as rag_package
from betterlite._completion.errors import UnsupportedCallArgument
from betterlite._completion.stream import CustomStreamWrapper
from betterlite._cost.objects import private_fields
from betterlite._endpoints import read_settings
from betterlite._endpoints.payload import LOGGER_FN_DROPPED
from betterlite._rerank.limits import rerank_settings
from betterlite.rag import main as rag_main
from betterlite.rag.main import (
    aingest,
    aquery,
    arag_ingest,
    get_ingestion_class,
    ingest,
    query,
    rag_ingest,
)
from betterlite.rag.utils import get_rag_ingestion_class, get_rag_transformation_class
from betterlite.types.rag import RAGIngestResponse
from betterlite.types.utils import ModelResponse


class RefCall(Protocol):
    def __call__(self, *args: JsonValue, **kwargs: JsonValue) -> JsonValue: ...


class RefModule(Protocol):
    def __getattr__(self, name: str) -> RefCall: ...


class DefaultView(Protocol):
    @property
    def default(self) -> JsonValue: ...


REFERENCE: RefModule = importlib.import_module("litellm")
REFERENCE_MAIN: RefModule = importlib.import_module("litellm.rag.main")
REFERENCE_UTILS: RefModule = importlib.import_module("litellm.rag.utils")

SESSION: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
REQUEST: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])

ANSWER_TEXT: Final = "the answer"
COMPLETED_ID: Final = "store-1"
FILE_ID: Final = "file-1"
RESPONSE_COST: Final = 0.42
UNSUPPORTED_PROVIDER: Final = "not_a_provider"
SUPPORTED: Final = "openai, bedrock, gemini, s3_vectors, vertex_ai"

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
STREAM_CHUNK: Final[dict[str, JsonValue]] = {
    "id": "chatcmpl-1",
    "created": 1_700_000_000,
    "model": "gpt-4o",
    "object": "chat.completion.chunk",
    "choices": [{"index": 0, "delta": {"role": "assistant", "content": "hi"}}],
}
STREAM_CHUNKS: Final[list[JsonValue]] = [json.dumps(STREAM_CHUNK)]
COMPLETED: Final[dict[str, JsonValue]] = {
    "id": COMPLETED_ID,
    "status": "completed",
    "vector_store_id": COMPLETED_ID,
    "file_id": FILE_ID,
}
COMPLETED_RESPONSE: Final[RAGIngestResponse] = {
    "id": COMPLETED_ID,
    "status": "completed",
    "vector_store_id": COMPLETED_ID,
    "file_id": FILE_ID,
}
FAILED: Final[dict[str, JsonValue]] = {
    "id": COMPLETED_ID,
    "status": "failed",
    "error": "boom",
}
FAILED_RESPONSE: Final[RAGIngestResponse] = {
    "id": COMPLETED_ID,
    "status": "failed",
    "vector_store_id": "",
    "file_id": None,
    "error": "boom",
}


# The one native class each call builds, with the settings text and request it was handed.
class FakeSession:
    answer: ClassVar[JsonValue] = None
    entries: ClassVar[list[str]] = []
    requests: ClassVar[list[dict[str, JsonValue]]] = []
    settings: ClassVar[list[str]] = []

    def __init__(self, settings: str) -> None:
        FakeSession.settings.append(settings)

    def answer_text(self, request: str) -> str:
        FakeSession.requests.append(REQUEST.validate_json(request))
        return json.dumps(FakeSession.answer)

    def query(self, request: str, _blobs: list[bytes]) -> str:
        FakeSession.entries.append("query")
        return self.answer_text(request)

    async def aingest(self, request: str, _blobs: list[bytes]) -> str:
        FakeSession.entries.append("aingest")
        return self.answer_text(request)

    async def aquery(self, request: str, _blobs: list[bytes]) -> str:
        FakeSession.entries.append("aquery")
        return self.answer_text(request)


@contextmanager
def fake_session() -> Generator[type[FakeSession], None, None]:
    original = rag_main.SESSION_FACTORY
    FakeSession.answer = COMPLETED
    FakeSession.entries = []
    FakeSession.requests = []
    FakeSession.settings = []
    rag_main.SESSION_FACTORY = FakeSession
    try:
        yield FakeSession
    finally:
        rag_main.SESSION_FACTORY = original


def assert_same_signature(ours: inspect.Signature, reference: inspect.Signature) -> None:
    assert list(ours.parameters) == list(reference.parameters)
    assert [parameter.kind for parameter in ours.parameters.values()] == [
        parameter.kind for parameter in reference.parameters.values()
    ]
    ours_defaults: list[str] = []
    reference_defaults: list[str] = []
    for parameter in ours.parameters.values():
        ours_view: DefaultView = parameter
        ours_defaults.append(repr(ours_view.default))
    for parameter in reference.parameters.values():
        reference_view: DefaultView = parameter
        reference_defaults.append(repr(reference_view.default))
    assert ours_defaults == reference_defaults


def ingest_options() -> dict[str, JsonValue]:
    store: dict[str, JsonValue] = {
        "custom_llm_provider": "openai",
        "vector_store_id": COMPLETED_ID,
    }
    return {"vector_store": store}


def test_ingest_signature() -> None:
    assert_same_signature(inspect.signature(ingest), inspect.signature(REFERENCE.ingest))
    assert_same_signature(inspect.signature(aingest), inspect.signature(REFERENCE.aingest))


def test_query_signature() -> None:
    assert_same_signature(inspect.signature(query), inspect.signature(REFERENCE.query))
    assert_same_signature(inspect.signature(aquery), inspect.signature(REFERENCE.aquery))


def test_ingestion_class_signature() -> None:
    assert "get_ingestion_class" in rag_main.__all__
    assert_same_signature(
        inspect.signature(get_ingestion_class),
        inspect.signature(REFERENCE_MAIN.get_ingestion_class),
    )
    assert_same_signature(
        inspect.signature(get_rag_ingestion_class),
        inspect.signature(REFERENCE_UTILS.get_rag_ingestion_class),
    )
    assert_same_signature(
        inspect.signature(get_rag_transformation_class),
        inspect.signature(REFERENCE_UTILS.get_rag_transformation_class),
    )


def test_ingest_calls() -> None:
    with fake_session() as fake:
        answer = ingest(
            ingest_options=ingest_options(),
            file_data=("doc.txt", b"Hello", "text/plain"),
            file_url="https://example.com/doc.txt",
        )
        assert answer == COMPLETED_RESPONSE
        assert fake.entries == ["aingest"]
        assert SESSION.validate_json(fake.settings[0])["entry"] == "ingest"
        assert fake.requests[0]["ingest_options"] == ingest_options()
        assert fake.requests[0]["file_url"] == "https://example.com/doc.txt"


def test_ingest_settings_calls() -> None:
    with fake_session() as fake:
        _ = ingest(ingest_options=ingest_options())
        settings = SESSION.validate_json(fake.settings[0])
        embedding = read_settings(("api_base", "api_key", "drop_params", "openai_key"))
        assert settings["embedding"] == embedding
        assert settings["credentials"] == []


def test_ingest_credential_calls() -> None:
    stored: dict[str, JsonValue] = {
        "credential_name": "openai-creds",
        "credential_values": {"api_key": "sk-stored"},
    }
    betterlite.credential_list.append(stored)
    try:
        with fake_session() as fake:
            _ = ingest(ingest_options=ingest_options())
            settings = SESSION.validate_json(fake.settings[0])
            assert settings["credentials"] == [stored]
    finally:
        betterlite.credential_list.remove(stored)


def test_rag_ingest_signature() -> None:
    assert rag_ingest is ingest
    assert arag_ingest is aingest
    assert rag_package.rag_ingest is ingest
    assert rag_package.arag_ingest is aingest


def test_aingest_calls() -> None:
    with fake_session() as fake:
        answer = asyncio.run(aingest(ingest_options=ingest_options(), file_id=FILE_ID))
        assert fake.entries == ["aingest"]
        assert fake.requests[0]["file_id"] == FILE_ID
        assert answer.get("id") == COMPLETED_ID


def test_ingest_file_calls() -> None:
    with fake_session() as fake:
        content = base64.b64encode(b"Hello").decode("ascii")
        _ = ingest(ingest_options=ingest_options(), file={"content": content})
        assert fake.requests[0]["file_data"] == {
            "filename": "document",
            "content": content,
            "content_type": "application/octet-stream",
        }
        _ = ingest(
            ingest_options=ingest_options(),
            file={"filename": "given.txt", "content": content, "content_type": "text/plain"},
        )
        assert fake.requests[1]["file_data"] == {
            "filename": "given.txt",
            "content": content,
            "content_type": "text/plain",
        }
        _ = ingest(
            ingest_options=ingest_options(),
            file_data=("tuple.txt", b"Hello", "text/plain"),
            file={"filename": "ignored.txt", "content": content, "content_type": "text/plain"},
        )
        assert fake.requests[2]["file_data"] == {
            "filename": "tuple.txt",
            "content": content,
            "content_type": "text/plain",
        }


def test_ingest_provider_calls() -> None:
    for provider in ("openai", "bedrock", "gemini", "s3_vectors", "vertex_ai"):
        assert get_ingestion_class(provider) == provider
    with fake_session() as fake:
        _ = ingest(ingest_options={})
        assert fake.entries == ["aingest"]


def test_ingest_failed_calls() -> None:
    with fake_session() as fake:
        fake.answer = FAILED
        answer = ingest(ingest_options=ingest_options())
        assert answer == FAILED_RESPONSE


def test_query_calls(caplog: pytest.LogCaptureFixture) -> None:
    with fake_session() as fake:
        fake.answer = {"kind": "response", "body": CHAT_BODY}
        with caplog.at_level(logging.WARNING, logger="LiteLLM"):
            response = query(
                model="gpt-4o",
                messages=[{"role": "user", "content": "who wrote this"}],
                retrieval_config={"vector_store_id": COMPLETED_ID},
                rerank={"enabled": True, "model": "rerank-1", "top_n": 3},
                vector_store_params={"max_num_results": 3},
                temperature=0.2,
                litellm_logging_obj="logging",
                logger_fn="logger",
            )
        settings = SESSION.validate_json(fake.settings[0])
        request = fake.requests[0]
        assert LOGGER_FN_DROPPED in caplog.messages
        assert settings["entry"] == "query"
        assert settings["rerank"] == rerank_settings()
        assert fake.entries == ["query"]
        assert request["model"] == "gpt-4o"
        assert request["messages"] == [{"role": "user", "content": "who wrote this"}]
        assert request["retrieval_config"] == {"vector_store_id": COMPLETED_ID}
        assert request["rerank"] == {"enabled": True, "model": "rerank-1", "top_n": 3}
        assert request["vector_store_params"] == {"max_num_results": 3}
        assert request["extras"] == {"temperature": 0.2}
        match response:
            case ModelResponse():
                assert response.choices[0].message.provider_specific_fields == {
                    "search_results": {"data": []}
                }
                assert private_fields(response)["_hidden_params"] == {
                    "response_cost": RESPONSE_COST
                }
            case CustomStreamWrapper():
                pytest.fail("a settled query streamed")
            case object():
                pytest.fail("a settled query answered its coroutine instead")


def test_query_stream_calls() -> None:
    with fake_session() as fake:
        fake.answer = {"kind": "stream", "chunks": STREAM_CHUNKS}
        answer = query(
            model="gpt-4o",
            messages=[{"role": "user", "content": "who wrote this"}],
            retrieval_config={"vector_store_id": COMPLETED_ID},
            stream=True,
        )
        assert fake.requests[0]["stream"] is True
        match answer:
            case CustomStreamWrapper():
                chunks = list(answer)
                assert [chunk.choices[0].delta.content for chunk in chunks] == ["hi"]
            case ModelResponse():
                pytest.fail("a streamed query answered a settled response")
            case object():
                pytest.fail("a streamed query answered its coroutine instead")


def test_aquery_calls() -> None:
    with fake_session() as fake:
        fake.answer = {"kind": "response", "body": CHAT_BODY}
        answer = asyncio.run(
            aquery(
                model="gpt-4o",
                messages=[{"role": "user", "content": "who wrote this"}],
                retrieval_config={"vector_store_id": COMPLETED_ID},
            )
        )
        assert fake.entries == ["aquery"]
        match answer:
            case ModelResponse():
                assert answer.choices[0].message.content == ANSWER_TEXT
            case CustomStreamWrapper():
                pytest.fail("aquery streamed a settled answer")


# LiteLLM's aingest and aquery flags: the sync call hands the pipeline's coroutine back unawaited
def test_ingest_flag_calls() -> None:
    with fake_session() as fake:
        pending = ingest(ingest_options=ingest_options(), aingest=True)
        match pending:
            case Awaitable():
                returned = pending
                assert inspect.iscoroutine(pending)
                answer = asyncio.run(asyncio.wait_for(returned, None))
                assert fake.entries == ["aingest"]
                assert answer == COMPLETED_RESPONSE
            case object():
                raise AssertionError("aingest=True answered a response, not a coroutine")


def test_query_flag_calls() -> None:
    with fake_session() as fake:
        fake.answer = {"kind": "response", "body": CHAT_BODY}
        pending = query(
            model="gpt-4o",
            messages=[{"role": "user", "content": "who wrote this"}],
            retrieval_config={"vector_store_id": COMPLETED_ID},
            aquery=True,
        )
        match pending:
            case Awaitable():
                returned = pending
                assert inspect.iscoroutine(pending)
                answer = asyncio.run(asyncio.wait_for(returned, None))
                assert fake.entries == ["aquery"]
                match answer:
                    case ModelResponse():
                        assert answer.choices[0].message.content == ANSWER_TEXT
                    case CustomStreamWrapper():
                        pytest.fail("the flagged query streamed")
            case object():
                raise AssertionError("aquery=True answered a response, not a coroutine")
    with fake_session() as fake:
        fake.answer = {"kind": "response", "body": CHAT_BODY}
        _ = asyncio.run(
            aquery(
                model="gpt-4o",
                messages=[{"role": "user", "content": "who wrote this"}],
                retrieval_config={"vector_store_id": COMPLETED_ID},
                aquery=True,
            )
        )
        assert fake.requests[0]["extras"] == {}


def test_ingest_unsupported() -> None:
    with fake_session() as fake:
        with pytest.raises(ValueError, match=UNSUPPORTED_PROVIDER) as raised:
            _ = ingest(
                ingest_options={"vector_store": {"custom_llm_provider": UNSUPPORTED_PROVIDER}}
            )
        expected = (
            f"Provider '{UNSUPPORTED_PROVIDER}' is not supported for RAG ingestion. "
            f"Supported providers: {SUPPORTED}"
        )
        assert str(raised.value) == expected
        assert fake.settings == []


def test_utils_unsupported() -> None:
    with pytest.raises(ValueError, match=UNSUPPORTED_PROVIDER) as ours:
        _ = get_rag_ingestion_class(UNSUPPORTED_PROVIDER)
    with pytest.raises(ValueError, match=UNSUPPORTED_PROVIDER) as theirs:
        _ = REFERENCE_UTILS.get_rag_ingestion_class(UNSUPPORTED_PROVIDER)
    assert str(ours.value) == str(theirs.value)


def test_utils_provider_calls() -> None:
    # betterlite answers the provider name where LiteLLM answers its ingestion class
    for provider in ("openai", "bedrock", "vertex_ai"):
        assert get_rag_ingestion_class(provider) == provider
    assert get_rag_transformation_class("vertex_ai") == "vertex_ai"
    assert get_rag_transformation_class("openai") is None
    assert REFERENCE_UTILS.get_rag_transformation_class("openai") is None


def test_ingest_router_error() -> None:
    with fake_session() as fake:
        with pytest.raises(UnsupportedCallArgument) as raised:
            _ = ingest(ingest_options=ingest_options(), router="router")
        assert raised.value.argument == "router"
        assert fake.settings == []


def test_aingest_session_error() -> None:
    with fake_session() as fake:
        with pytest.raises(UnsupportedCallArgument) as raised:
            _ = asyncio.run(aingest(ingest_options=ingest_options(), shared_session="session"))
        assert raised.value.argument == "shared_session"
        assert fake.settings == []


def test_query_router_error() -> None:
    with fake_session() as fake:
        with pytest.raises(UnsupportedCallArgument) as raised:
            _ = query(
                model="gpt-4o",
                messages=[{"role": "user", "content": "who wrote this"}],
                retrieval_config={"vector_store_id": COMPLETED_ID},
                router="router",
            )
        assert raised.value.argument == "router"
        assert fake.settings == []


def test_aquery_client_error() -> None:
    with fake_session() as fake:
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
