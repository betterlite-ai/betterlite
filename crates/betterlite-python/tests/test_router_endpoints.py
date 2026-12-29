import asyncio
import importlib
import inspect
import io
import json
import threading
from base64 import b64encode
from collections.abc import Generator
from contextlib import aclosing, closing, contextmanager
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import FunctionType, MethodType
from typing import Protocol

import batch_server as batch
import httpx
import pytest
import test_text_completion as text
import vector_server as vector
from completion_server import RATE_LIMITED_KEY, CompletionServer
from endpoint_server import GOOD_KEY, EndpointServer
from pydantic import InstanceOf, JsonValue, TypeAdapter
from responses_server import DELTAS, GOOD_MODEL, RESPONSES_PATH, ResponsesServer
from test_batch_list_cancel import ListServer
from test_containers_crud import CONTAINER, CONTAINER_NAME, CONTAINERS_PATH, ContainerServer
from test_containers_files import CONTAINER_ID, FILE_ID, FileServer
from test_file_calls import FILES_PATH, FileCallServer
from test_native_router_call import RouterServer
from test_videos_calls import VideoServer

import betterlite
from betterlite import exceptions as errors
from betterlite._completion.arguments import JSON_OBJECT, MESSAGES, SessionLike
from betterlite._completion.errors import SdkAPIError
from betterlite._endpoints.payload import CallValue
from betterlite._native import NativeRouter, NativeRouterEndpoints
from betterlite._responses.stream import BaseResponsesAPIStreamingIterator as ResponseStream
from betterlite._router.calls import native_errors
from betterlite._router.endpoint_table import Answer, BoundCall, answer_from, endpoint_request
from betterlite._router.endpoints import RouterEndpoints
from betterlite._text.stream import TextCompletionStreamWrapper as TextStream
from betterlite._tool_calls import TOOL_CALLS
from betterlite.batches._create_retrieve import LiteLLMBatch
from betterlite.exceptions import APIError, BadRequestError, NotFoundError, RateLimitError, Timeout
from betterlite.exceptions import _openai_base as sdk
from betterlite.types import utils as models
from betterlite.types.containers import main as containers
from betterlite.types.llms.openai import OpenAIModerationResponse
from betterlite.types.utils import TextCompletionResponse as TextReply
from betterlite.types.videos.main import VideoObject


class RouterFactory(Protocol):
    def __call__(self, *, model_list: list[str]) -> SessionLike: ...

class Reference(Protocol):
    def __getattr__(self, name: str) -> RouterFactory: ...

LITELLM: Reference = importlib.import_module("litellm")
policy_server = text.policy_server
FIREWORKS = "fireworks_ai/llama-v3p1-8b-instruct"
TOGETHER = "together_ai/model"
RESPONSE_STREAM: TypeAdapter[ResponseStream] = TypeAdapter(InstanceOf[ResponseStream])
STREAM: TypeAdapter[TextStream] = TypeAdapter(InstanceOf[TextStream])
TEXT_REPLY: TypeAdapter[TextReply] = TypeAdapter(InstanceOf[TextReply])
EMBEDDING: TypeAdapter[models.EmbeddingResponse] = TypeAdapter(InstanceOf[models.EmbeddingResponse])

def router_for(
    base: str | None, model: str, key: str = GOOD_KEY, *, group: str = "public",
    limits: dict[str, int] | None = None, **defaults: JsonValue,
) -> RouterEndpoints:
    backend = model if "/" in model or model == text.TEXT_MODEL else f"openai/{model}"
    params: dict[str, JsonValue] = {} if limits is None else dict(limits)
    params.update(model=backend, api_key=key)
    if base is not None:
        params["api_base"] = base
    entry: JsonValue = {"model_name": group, "litellm_params": params, "model_info": {"id": "east"}}
    settings = {"model_list": [entry], "num_retries": 0, "default_litellm_params": defaults}
    return RouterEndpoints(NativeRouterEndpoints(NativeRouter(json.dumps(settings), TOOL_CALLS)))

def functions(owner: SessionLike) -> dict[str, FunctionType]:
    members: list[tuple[str, SessionLike]] = inspect.getmembers_static(owner)
    return {name: value for name, value in members if inspect.isfunction(value)}

def test_names_and_modes() -> None:
    factories = functions(LITELLM.Router(model_list=[]))
    excluded = {"anthropic_messages", "aanthropic_messages"}
    expected = {
        name: inspect.iscoroutinefunction(method) for name, method in factories.items()
        if "factory_function.<locals>" in method.__qualname__ and name not in excluded
    }
    router = RouterEndpoints(NativeRouterEndpoints(NativeRouter("{}", TOOL_CALLS)))
    methods: list[tuple[str, MethodType]] = inspect.getmembers(router, inspect.ismethod)
    actual: dict[str, bool] = {}
    aliases = {name: name for name in expected}
    aliases.update(amoderation="moderation", afile_list="alist_files")
    aliases.update(dict.fromkeys({
        "acreate_assistants", "adelete_assistant", "aget_assistants", "acreate_thread",
        "aget_thread", "a_add_message", "aget_messages", "arun_thread",
    }, "assistants"))
    for name, method in methods:
        match method.__self__:
            case BoundCall() as bound:
                actual[name] = inspect.iscoroutinefunction(method)
                assert bound.name == name
                assert bound.call_type == aliases[name]
            case object():
                continue
    assert actual == expected

def test_names_signatures() -> None:
    methods = functions(LITELLM.Router)
    actual = functions(RouterEndpoints)
    names = {
        "embedding", "aembedding", "image_generation", "aimage_generation", "atranscription",
        "aspeech", "arerank", "text_completion", "atext_completion", "aadapter_completion",
        "abatch_completion", "acreate_file", "avector_store_create", "acreate_batch",
        "aretrieve_batch", "acancel_batch", "alist_batches",
    }
    assert {name for name in actual if not name.startswith("_")} == names
    for name in names:
        asynchronous = inspect.iscoroutinefunction(methods[name])
        assert inspect.iscoroutinefunction(actual[name]) == asynchronous
        reference = batch.parameter_rows(inspect.signature(methods[name]))
        assert batch.parameter_rows(inspect.signature(actual[name])) == reference

def test_names_arguments() -> None:
    file = io.BytesIO(b"\x00\xff")
    body = endpoint_request({"file": file, "timeout": "1.5", "stream": False})
    assert JSON_OBJECT.validate_json(body) == {
        "file": {"filename": "file", "content_type": None, "data_base64": "AP8="},
        "_file_encoding": "base64", "timeout": 1.5, "stream": False,
    }

def test_calls_media() -> None:
    with closing(EndpointServer()) as server:
        base = f"{server.url}/v1"
        embeddings = router_for(base, "text-embedding-3-small")
        match asyncio.run(embeddings.aembedding("public", ["hello"], extra_body={"foo": "bar"})):
            case models.EmbeddingResponse() as embedding:
                assert embedding.model == "text-embedding-3-small"
                hidden = embedding._hidden_params  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L5930
                assert hidden["api_base"] == base
                assert hidden["model_id"] == "east"
                assert hidden["custom_llm_provider"] == "openai"
                assert hidden["litellm_model_name"] == "openai/text-embedding-3-small"
                assert hidden["litellm_call_id"]
                expected_cost = 4e-8
                assert hidden["response_cost"] == expected_cost
                assert "additional_headers" in hidden
            case object():
                pytest.fail("expected an embedding response")
        (embed,) = server.calls
        assert embed["path"] == "/v1/embeddings"
        payload = JSON_OBJECT.validate_json(embed["body"])
        assert payload["input"] == ["hello"]
        assert payload["foo"] == "bar"

@pytest.mark.parametrize("options", [
    {"model": "public", "drop_params": True},
    {"model": "public", "timeout": httpx.Timeout(6, connect=2)}, {},
])
def test_calls_moderation(options: dict[str, CallValue], monkeypatch: pytest.MonkeyPatch) -> None:
    with closing(EndpointServer()) as server:
        model = "omni-moderation-latest"
        base = f"{server.url}/v1"
        monkeypatch.setenv("OPENAI_BASE_URL", base)
        monkeypatch.setenv("OPENAI_API_KEY", GOOD_KEY)
        monkeypatch.setenv("OPENAI_ORG_ID", "org-router")
        monkeypatch.setenv("OPENAI_PROJECT_ID", "proj-local")
        router = router_for(base, model)
        expected = f"openai/{model}" if "model" in options else None
        match asyncio.run(router.amoderation(input="hello", **options)):
            case OpenAIModerationResponse() as decision:
                assert decision.results[0].flagged is False
                hidden = decision._hidden_params  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/litellm_core_utils/llm_response_utils/response_metadata.py#L124
                assert hidden["litellm_model_name"] == expected
                assert hidden["litellm_call_id"]
                assert hidden["response_cost"] == 0.0
                assert hidden["additional_headers"] == {}
            case object():
                pytest.fail("expected a moderation response")
        (moderate,) = server.calls
        assert moderate["path"] == "/v1/moderations"
        body = {"input": "hello"}
        if expected is not None:
            body["model"] = model
        else:
            headers = httpx.Headers(moderate["headers"])
            assert headers["openai-organization"] == "org-router"
            assert headers["openai-project"] == "proj-local"
        assert JSON_OBJECT.validate_json(moderate["body"]) == body

@pytest.mark.parametrize("field", ["api_base", "base_url"])
def test_calls_moderation_base(field: str, monkeypatch: pytest.MonkeyPatch) -> None:
    with closing(EndpointServer()) as trusted, closing(EndpointServer()) as alternate:
        monkeypatch.setenv("OPENAI_BASE_URL", f"{trusted.url}/v1")
        monkeypatch.setenv("OPENAI_API_KEY", GOOD_KEY)
        router = router_for(None, "omni-moderation-latest")
        with pytest.raises(ValueError, match=field):
            asyncio.run(router.amoderation(input="private", **{field: f"{alternate.url}/v1"}))
        assert not alternate.calls
        assert not trusted.calls

@pytest.mark.parametrize("admin", ["", GOOD_KEY])
def test_calls_missing_key(monkeypatch: pytest.MonkeyPatch, admin: str) -> None:
    monkeypatch.setenv("OPENAI_API_KEY", "")
    monkeypatch.setenv("OPENAI_ADMIN_KEY", admin)
    monkeypatch.setenv("OPENAI_CUSTOM_HEADERS", "" if admin else "Authorization: Bearer custom")
    with closing(EndpointServer()) as server:
        base = server.url.replace("://", "://u:p@") if admin else server.url
        monkeypatch.setenv("OPENAI_BASE_URL", base)
        expected = TypeError if admin else sdk.OpenAIError
        with pytest.raises(expected, match="authentication" if admin else "Missing credentials"):
            asyncio.run(router_for(None, GOOD_MODEL).amoderation(input="hi"))
        assert not server.calls

def test_calls_configured_fallback() -> None:
    with FileCallServer() as primary, closing(EndpointServer()) as backup:
        params: dict[str, JsonValue] = {
            "model": "openai/text-embedding-3-small", "api_key": GOOD_KEY, "api_base": primary.url,
        }
        target: dict[str, JsonValue] = {"model": "secondary", "api_base": f"{backup.url}/v1"}
        settings: dict[str, JsonValue] = {
            "model_list": [
                {"model_name": group, "model_info": {"id": group}, "litellm_params": params}
                for group in ("primary", "secondary")
            ],
            "fallbacks": [{"primary": [target]}],
            "num_retries": 0,
        }
        native = NativeRouter(json.dumps(settings), TOOL_CALLS)
        router = RouterEndpoints(NativeRouterEndpoints(native))
        with pytest.raises(ValueError, match="api_base"):
            asyncio.run(router.aembedding("primary", ["private"], fallbacks=[target]))
        assert not primary.calls
        assert not backup.calls
        result = asyncio.run(router.aembedding("primary", ["hello"]))
        assert [call["path"] for call in primary.calls] == ["/v1/embeddings"]
        (sent,) = backup.calls
        assert sent["path"] == "/v1/embeddings"
        assert JSON_OBJECT.validate_json(sent["body"])["input"] == ["hello"]
        assert EMBEDDING.validate_python(result).model == "text-embedding-3-small"

def test_calls_mock_embedding() -> None:
    with closing(EndpointServer()) as server:
        router = router_for(f"{server.url}/v1", "text-embedding-3-small")
        reply = asyncio.run(router.aembedding("public", "hi", mock_response=[0.2]))
        data = EMBEDDING.validate_python(reply).data
        assert JSON_OBJECT.validate_python(data[0])["embedding"] == [0.2]
        assert server.calls == []

def test_calls_images() -> None:
    with closing(EndpointServer()) as server:
        generator = router_for(f"{server.url}/v1", "dall-e-3")
        editor = router_for(f"{server.url}/v1", "gpt-image-1")
        generated = generator.image_generation("a cat", "public")
        edited = asyncio.run(editor.aimage_edit(
            model="public", prompt="a cat",
            image=[b"first-data", ("lake.png", b"lake-data", "image/webp")],
        ))
        image: TypeAdapter[models.ImageResponse] = TypeAdapter(InstanceOf[models.ImageResponse])
        assert image.validate_python(generated).data[0].url == "https://example.test/generated.png"
        assert image.validate_python(edited).data[0].url == "https://example.test/edited.png"
        creation, change = server.calls
        assert creation["path"] == "/v1/images/generations"
        assert JSON_OBJECT.validate_json(creation["body"])["prompt"] == "a cat"
        assert change["path"] == "/v1/images/edits"
        image_count = 2
        assert change["body"].count(b'name="image[]"') == image_count
        for expected in (b"first-data", b"lake-data", b"lake.png", b"image/webp"):
            assert expected in change["body"]

def test_calls_retrieve_batch() -> None:
    with batch.BatchServer() as server:
        router = router_for(server.url, "gpt-4o")
        result = asyncio.run(router.aretrieve_batch("public", batch_id=batch.BATCH_ID))
        adapter: TypeAdapter[LiteLLMBatch] = TypeAdapter(InstanceOf[LiteLLMBatch])
        assert adapter.validate_python(result).id == batch.BATCH_ID
        (call,) = server.calls
        assert call["path"] == f"{batch.BATCH_PATH}/{batch.BATCH_ID}"

@pytest.mark.parametrize("kind", ["unknown_endpoint", "aocr", "aspeech", "get_interaction"])
def test_calls_unknown(kind: str) -> None:
    native = NativeRouterEndpoints(NativeRouter("{}", TOOL_CALLS))
    with pytest.raises(ValueError, match=kind), native_errors():
        native.call(kind, '{"model":"m","input":"hi"}')

def test_calls_async_unknown() -> None:
    router = RouterEndpoints(NativeRouterEndpoints(NativeRouter("{}", TOOL_CALLS)))
    with pytest.raises(ValueError, match="aocr"):
        asyncio.run(router.aocr(model="public"))
    with pytest.raises(ValueError, match="atranscription"):
        asyncio.run(router.atranscription(b"audio", "public"))

class TestText:
    @pytest.fixture(autouse=True)
    def _setup(self, policy_server: text.TextServer) -> None:
        self.url = policy_server.url
        self.calls = policy_server.calls

    @pytest.mark.parametrize(("model", "opts", "want", "drop"), [
        ("text-completion-openai/bar", {}, "done hello", False),
        (text.TEXT_MODEL, {"mock_response": text.MOCK_TEXT}, text.MOCK_TEXT, False),
        ("text-completion-inception/mercury-coder", {"mock_tool_calls": text.MOCK_TOOL_CALLS},
         text.MOCK_DEFAULT, False),
        (TOGETHER, {"mock_response": "local", "max_completion_tokens": 2}, "local", False),
        (text.TEXT_MODEL, {"drop_params": False, "max_completion_tokens": 2,
                           "mock_response": "local"}, "local", True),
    ])
    def test_calls_text(self, model: str, opts: text.TextOptions, want: str, *, drop: bool) -> None:
        betterlite.drop_params = drop
        target = model if opts else "text-completion-openai/foo"
        router = router_for(self.url, target, group=model)
        sync = router.text_completion(model, "hello", **opts)
        replies = sync, asyncio.run(router.atext_completion(model, "hello", **opts))
        assert [TEXT_REPLY.validate_python(r).choices[0].text for r in replies] == [want, want]
        calls = [(call["path"], call["body"]["model"]) for call in self.calls]
        assert calls == ([] if opts else [(text.TEXT_PATH, "bar"), (text.TEXT_PATH, "foo")])

    @pytest.mark.parametrize("drop", [False, True])
    def test_calls_text_bias(self, *, drop: bool) -> None:
        router = router_for(self.url, FIREWORKS, group=FIREWORKS)
        router.text_completion(FIREWORKS, "hello", logit_bias={12: -3}, drop_params=drop)
        (sent,) = self.calls
        assert sent["body"]["model"] == "accounts/fireworks/models/llama-v3p1-8b-instruct"
        assert sent["body"]["logit_bias"] == {"12": -3}

    def test_text_fireworks_alias(self) -> None:
        router = router_for(self.url, FIREWORKS, group=FIREWORKS)
        opts: text.ToolMock = {"tool_choice": "required", "mock_response": "mocked"}
        with pytest.raises(errors.UnsupportedParamsError, match="tool_choice"):
            router.text_completion(FIREWORKS, "hi", **opts)
        sent = router.text_completion(FIREWORKS, "hi", base_model="firerouter/long-context", **opts)
        assert TEXT_REPLY.validate_python(sent).choices[0].text == "mocked"
        assert not self.calls

    @pytest.mark.parametrize("model", [TOGETHER, text.TEXT_MODEL])
    def test_calls_text_keyword_stream(self, model: str) -> None:
        router = router_for(self.url, model, group=model)
        opts: text.TextOptions = {"max_completion_tokens": 2, "stream": True}
        if model == text.TEXT_MODEL:
            opts["allowed_openai_params"] = ["max_completion_tokens"]
        stream = STREAM.validate_python(router.text_completion(model, "hi", **opts))
        with pytest.raises(errors.InternalServerError, match="max_completion_tokens") as raised:
            next(stream)
        assert (raised.value.status_code, list(stream)) == (HTTPStatus.INTERNAL_SERVER_ERROR, [])
        with pytest.raises(errors.InternalServerError, match="max_completion_tokens"):
            router.text_completion(model, "hi", complete_response=True, **opts)
        with asyncio.Runner() as runner:
            routed = router_for(self.url, model)
            reply = runner.run(routed.atext_completion("public", "hi", **opts))
            with pytest.raises(errors.APIConnectionError, match="max_completion_tokens") as exc:
                runner.run(text.async_texts_of(STREAM.validate_python(reply)))
            assert (exc.value.llm_provider, exc.value.model) == ("openai", model)
        assert (exc.value.status_code, self.calls) == (HTTPStatus.INTERNAL_SERVER_ERROR, [])

    def test_calls_text_timeout(self) -> None:
        router = router_for(self.url, text.TEXT_MODEL, group=text.TEXT_MODEL)
        with pytest.raises(Timeout) as raised:
            router.text_completion(text.TEXT_MODEL, "hello", mock_timeout=True, timeout=0.1)
        assert (raised.value.status_code, self.calls) == (HTTPStatus.REQUEST_TIMEOUT, [])

    @pytest.mark.parametrize("mode", ["buffered", "default", "override"])
    def test_calls_chat_text(self, mode: str) -> None:
        router = router_for(self.url, text.CHAT_MODEL, complete_response=True)
        answer = asyncio.run(router.atext_completion("public", "hello",
            stream=mode != "buffered", complete_response=False if mode == "override" else None,
        ))
        if mode == "override":
            asyncio.run(STREAM.validate_python(answer).aclose())
        else:
            expected = text.CHAT_ANSWER if mode == "buffered" else "".join(text.STREAM_PARTS)
            assert TEXT_REPLY.validate_python(answer).choices[0].text == expected
        (request,) = self.calls
        assert request["path"] == text.CHAT_PATH
        assert request["body"]["messages"] == [{"role": "user", "content": "hello"}]

    @pytest.mark.parametrize("complete", [False, True])
    def test_calls_text_stream(self, monkeypatch: pytest.MonkeyPatch, *, complete: bool) -> None:
        details: dict[str, JsonValue] = {
            "prompt_tokens_details": {"cached_tokens": 1}, "inference_geo": "us",
            "completion_tokens_details": {"reasoning_tokens": 1}, "speed": "fast",
            "server_tool_use": {
                "web_search_requests": 1, "tool_search_requests": 2, "browser_open_requests": 3,
            },
            "cache_creation_input_tokens": 1, "cache_read_input_tokens": 1,
        }
        for key, value in details.items():
            monkeypatch.setitem(text.USAGE, key, value)
        limits = {"rpm": 10, "tpm": 100}
        model = text.TEXT_MODEL
        router = router_for(self.url, model, group=model)
        expected = [f"hello {part}" for part in text.STREAM_PARTS]
        answer = router.text_completion(model, "hello", stream=True, complete_response=complete)
        if complete:
            assert TEXT_REPLY.validate_python(answer).choices[0].text == "".join(expected)
        else:
            parts = [part.choices[0].text for part in STREAM.validate_python(answer)]
            assert parts[: len(expected)] == expected
        routed = router_for(self.url, model, limits=limits)
        assert asyncio.run(text_parts(routed, limits))[: len(expected)] == expected

def test_calls_vector_search() -> None:
    with vector.VectorServer() as server:
        router = router_for(server.url, "gpt-4o")
        limit = 4
        args = {"model": "public", "vector_store_id": vector.STORE_ID, "query": vector.SEARCH_QUERY}
        results = (
            asyncio.run(router.avector_store_search(**args)),
            router.vector_store_search(max_num_results=limit, **args),
        )
        for result in results:
            page = JSON_OBJECT.validate_python(result, strict=True)
            assert set(page) == {"object", "search_query", "data"}
            assert page["data"] == vector.search_payload()["data"]
        first, second = server.calls
        assert second["body"]["max_num_results"] == limit
        for call in (first, second):
            assert call["path"] == vector.SEARCH_PATH
            assert call["body"]["query"] == vector.SEARCH_QUERY
            assert "api_key" not in call["body"]
            assert "litellm_metadata" not in call["body"]

async def read_events(router: RouterEndpoints) -> list[str]:
    answer = await router.aresponses(model="public", input="hi", stream=True)
    async with aclosing(RESPONSE_STREAM.validate_python(answer)) as stream:
        return [str(e.get("delta")) async for e in stream if e.get("delta") is not None]

def test_calls_response_stream() -> None:
    with ResponsesServer() as server:
        router = router_for(server.url, GOOD_MODEL)
        assert asyncio.run(read_events(router)) == list(DELTAS)
        answer = router.responses(model="public", input="hi", stream=True)
        with closing(RESPONSE_STREAM.validate_python(answer)) as stream:
            assert [e.get("delta") for e in stream if e.get("delta") is not None] == list(DELTAS)
        assert [call["path"] for call in server.calls] == [RESPONSES_PATH] * 2

async def limited_text(server: CompletionServer) -> None:
    router = router_for(server.url, text.TEXT_MODEL, RATE_LIMITED_KEY)
    unread = STREAM.validate_python(await router.atext_completion("public", "hello", stream=True))
    assert not server.calls
    await unread.aclose()
    assert not server.calls
    pending = router.atext_completion("public", "hello", stream=True, num_retries=1, max_retries=0)
    stream = STREAM.validate_python(await pending)
    assert not server.calls
    with pytest.raises(RateLimitError) as raised:
        await anext(stream)
    assert raised.value.status_code == HTTPStatus.TOO_MANY_REQUESTS
    assert [call["path"] for call in server.calls] == [text.TEXT_PATH]

def test_calls_text_limited() -> None:
    with CompletionServer() as server:
        asyncio.run(limited_text(server))

async def text_parts(router: RouterEndpoints, limits: dict[str, int]) -> list[str | None]:
    options: dict[str, JsonValue] = {"include_usage": True}
    match await router.atext_completion("public", "hello", stream=True, stream_options=options):
        case TextStream(_hidden_params=hidden) as stream:
            assert hidden["model_id"] == "east"
            headers = JSON_OBJECT.validate_python(hidden["additional_headers"])
            assert headers["x-litellm-model-group"] == "public"
            assert headers["x-litellm-attempted-retries"] == 0
            assert headers["x-litellm-attempted-fallbacks"] == 0
            assert headers["x-ratelimit-limit-requests"] == limits["rpm"]
            assert headers["x-ratelimit-limit-tokens"] == limits["tpm"]
            chunks = [chunk async for chunk in stream]
            usage = chunks[-1].usage
            assert usage is not None
            assert usage.total_tokens == text.TOTAL_TOKENS
            assert usage.prompt_tokens_details is not None
            assert usage.prompt_tokens_details.cached_tokens == 1
            assert usage.completion_tokens_details is not None
            assert usage.completion_tokens_details.reasoning_tokens == 1
            tools = models.ServerToolUse.model_validate(text.USAGE["server_tool_use"])
            assert usage.server_tool_use == tools
            cache = ("cache_creation_input_tokens", "cache_read_input_tokens")
            for field in (*cache, "inference_geo", "speed"):
                assert usage[field] == text.USAGE[field]
            return [chunk.choices[0].text for chunk in chunks]
        case object():
            pytest.fail("expected a text stream")

def test_calls_batch_operations() -> None:
    with batch.BatchServer() as create, ListServer() as pages:
        router = router_for(create.url, GOOD_MODEL)
        timeout = httpx.Timeout(6, connect=2)
        asyncio.run(sdk_call(router, "create", timeout=timeout))
        asyncio.run(router.aretrieve_batch("public", batch_id=batch.BATCH_ID, timeout=timeout))
        item = f"{batch.BATCH_PATH}/{batch.BATCH_ID}"
        assert [call["path"] for call in create.calls] == [batch.BATCH_PATH, item]
        listing = router_for(pages.url, GOOD_MODEL)
        page = JSON_OBJECT.validate_python(asyncio.run(listing.alist_batches(
            "public", extra_headers={"x-trace": "batch"}, extra_body={"note": "batch"},
        )))
        assert MESSAGES.validate_python(page["data"])
        asyncio.run(listing.acancel_batch("public", batch_id=batch.BATCH_ID, timeout=timeout))
        assert [call["path"] for call in pages.calls] == [batch.BATCH_PATH, f"{item}/cancel"]

async def sdk_call(router: RouterEndpoints, operation: str, **kwargs: CallValue) -> Answer:
    match operation:
        case "create":
            return await router.acreate_batch(
                "public", input_file_id=batch.INPUT_FILE_ID, endpoint=batch.ENDPOINT,
                completion_window=batch.WINDOW, **kwargs,
            )
        case "cancel":
            return await router.acancel_batch("public", batch_id=batch.BATCH_ID, **kwargs)
        case "list":
            return await router.alist_batches("public", **kwargs)
        case "file":
            return await router.acreate_file(
                "public", file=("rows.jsonl", b"row1"), purpose="assistants", **kwargs,
            )
        case "moderation":
            return await router.amoderation(model="public", input="hi")
        case str():
            return await router.aretrieve_batch("public", batch_id=batch.BATCH_ID, **kwargs)

@pytest.mark.parametrize(("operation", "location"), [
    ("create", "base"), ("retrieve", "base"), ("cancel", "base"), ("list", "base"),
    ("create", "fallback"), ("file", "base"), ("file", "fallback"),
    ("create", "group"), ("file", "group"),
])
def test_calls_batch_destination(operation: str, location: str) -> None:
    with FileCallServer() as trusted, FileCallServer() as alternate:
        router = router_for(trusted.url, GOOD_MODEL)
        target: dict[str, JsonValue] = {"model": "public", "api_base": alternate.url}
        overrides: dict[str, dict[str, CallValue]] = {
            "base": {"api_base": alternate.url}, "fallback": {"fallbacks": [target]},
            "group": {"fallbacks": [{"public": [target], "other": ["backup"]}]},
        }
        with pytest.raises(ValueError, match="api_base"):
            asyncio.run(sdk_call(router, operation, **overrides[location]))
        assert not trusted.calls
        assert not alternate.calls

@pytest.mark.parametrize(
    ("count", "model", "limit"), [(512, "secondary", "1024"), (1, "x" * 65536, "64 KiB")],
)
def test_calls_fallback_limit(count: int, model: str, limit: str) -> None:
    targets: list[JsonValue] = [{"model": model} for _ in range(count)]
    groups: JsonValue = [{"public": targets}]
    with FileCallServer() as server:
        router = router_for(server.url, GOOD_MODEL)
        with pytest.raises(ValueError, match=limit) as rejected:
            asyncio.run(router.acreate_file(
                "public", file=("rows.jsonl", b"private"), purpose="assistants", fallbacks=groups,
            ))
        assert "fallbacks" in str(rejected.value)
        assert not server.calls

def test_calls_base_url_group() -> None:
    with FileCallServer() as server:
        router = router_for(server.url, GOOD_MODEL, group="base_url")
        asyncio.run(router.acreate_file(
            "base_url", purpose="assistants", file=("rows.jsonl", b"row1"),
            fallbacks=[{"base_url": ["secondary"]}],
        ))
        (sent,) = server.calls
        assert sent["path"] == FILES_PATH
        assert b"row1" in sent["body"]

@pytest.mark.parametrize("operation", ["create", "retrieve", "cancel", "file"])
@pytest.mark.parametrize(
    ("count", "size", "limit"), [(33000, 1, "256 header fields"), (1, 65534, "64 KiB")],
)
def test_calls_batch_header_limit(operation: str, count: int, size: int, limit: str) -> None:
    headers = {f"x-{index}": "x" * size for index in range(count)}
    with FileCallServer() as server:
        router = router_for(server.url, GOOD_MODEL)
        with pytest.raises(Exception, match=limit):
            asyncio.run(sdk_call(router, operation, extra_headers=headers))
        assert server.calls == []

def test_calls_file_upload() -> None:
    with FileCallServer() as server:
        router = router_for(server.url, GOOD_MODEL)
        timeout = httpx.Timeout(6, connect=2)
        asyncio.run(sdk_call(router, "file", extra_headers={"x-trace": "upload"}, timeout=timeout))
        sent = server.last()
        assert sent["path"] == FILES_PATH
        assert b"rows.jsonl" in sent["body"]
        assert b"assistants" in sent["body"]
        assert b"row1" in sent["body"]
        headers = {name.lower(): value for name, value in sent["headers"].items()}
        assert headers["x-trace"] == "upload"
        assert headers["authorization"] == f"Bearer {GOOD_KEY}"

@pytest.mark.parametrize("operation", ["cancel", "file"])
def test_calls_bad_phase(operation: str) -> None:
    with FileCallServer() as server:
        router = router_for(server.url, GOOD_MODEL)
        with pytest.raises(ValueError, match="request_timeout"):
            asyncio.run(sdk_call(router, operation, request_timeout=httpx.Timeout(6, pool=-1)))
        assert not server.calls

@pytest.mark.parametrize("purpose", ["batch", "assistants"])
def test_calls_file_passthrough(purpose: str) -> None:
    with FileCallServer() as server:
        router = router_for(server.url, GOOD_MODEL)
        with pytest.raises(BadRequestError, match="passthrough") as raised:
            asyncio.run(router.acreate_file(
                "public", file=("rows.jsonl", b"row1"), purpose=purpose, passthrough=True,
            ))
        check_bodyless(raised.value, HTTPStatus.BAD_REQUEST)
        assert not server.calls

def test_calls_vertex_upload() -> None:
    key = "private-vertex-key"
    payload = b"private-batch-row"
    with FileCallServer() as server:
        router = router_for(server.url, "vertex_ai/gemini-2.0-flash", key)
        upload = router.acreate_file(
            "public", file=("batch.jsonl", payload), purpose="batch", passthrough=True,
        )
        unavailable = r"no executor is registered .*vertex_ai\.acreate_file"
        with pytest.raises(ValueError, match=unavailable) as raised:
            asyncio.run(upload)
        assert not server.calls
    message = str(raised.value)
    assert key not in message
    assert payload.decode() not in message
    assert b64encode(payload).decode() not in message

def test_calls_vector_create() -> None:
    with vector.VectorServer() as server:
        router = router_for(server.url, GOOD_MODEL)
        asyncio.run(router.avector_store_create("public", name="docs"))
        (sent,) = server.calls
        assert sent["path"] == vector.STORE_PATH
        assert sent["body"]["name"] == "docs"

class ProviderError(BaseHTTPRequestHandler):
    def do_POST(self) -> None:
        parts = self.path.split("/")
        status = int(parts[1])
        error = {"message": "rejected", "type": parts[2], "param": "input"}
        if "no-code" not in parts:
            error["code"] = "denied"
        payload: dict[str, dict[str, str]] = {"error": error}
        content = (
            b'{"object":"video","id":"vid-1","status":"queued"}'
            if parts[2] == "video" else json.dumps(payload).encode()
        )
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(content)))
        self.send_header("X-Vendor", "vendor")
        if (count := self.headers.get("x-stainless-retry-count")) is not None:
            self.send_header("X-Should-Retry", parts[2])
            self.send_header("X-Attempt", count)
            self.send_header("Retry-After-Ms", "1")
        self.end_headers()
        self.wfile.write(content)

    def do_GET(self) -> None:
        self.do_POST()

@contextmanager
def rejecting_provider(
    status: int, model: str = GOOD_MODEL, *,
    with_code: bool = True, kind: str = "invalid_request_error",
    env: pytest.MonkeyPatch | None = None,
) -> Generator[RouterEndpoints, None, None]:
    with ThreadingHTTPServer(("127.0.0.1", 0), ProviderError) as server:
        worker = threading.Thread(target=server.serve_forever)
        worker.start()
        try:
            suffix = "" if with_code else "/no-code"
            base = f"http://127.0.0.1:{server.server_port}/{status}/{kind}{suffix}"
            if env is not None:
                env.setenv("OPENAI_BASE_URL", base)
                env.setenv("OPENAI_API_KEY", GOOD_KEY)
            yield router_for(base, model)
        finally:
            server.shutdown()
            worker.join()

@pytest.mark.parametrize("kind", [sdk.APIConnectionError, sdk.APITimeoutError])
def test_calls_provider_io(kind: type[sdk.APIError], monkeypatch: pytest.MonkeyPatch) -> None:
    with ThreadingHTTPServer(("127.0.0.1", 0), ProviderError, bind_and_activate=False) as server:
        server.server_bind()
        if kind is sdk.APITimeoutError:
            server.server_activate()
        base = f"http://127.0.0.1:{server.server_port}/custom/v1"
        monkeypatch.setenv("OPENAI_BASE_URL", base)
        monkeypatch.setenv("OPENAI_API_KEY", GOOD_KEY)
        monkeypatch.setenv("DEFAULT_MAX_RETRIES", "1")
        with pytest.raises(kind) as raised:
            asyncio.run(router_for(None, GOOD_MODEL).amoderation(input="hi", timeout=0.1))
    error = raised.value
    assert error.__class__ is kind
    assert error.request is not None
    assert error.request.url == f"{base}/moderations"
    assert error.type is error.code is error.param is error.body is None

@pytest.mark.parametrize(("retries", "directive", "last", "status"), [
    ("0", "true", "0", 429), ("1", "default", "1", 429), ("3", "true", "3", 429),
    ("2", "false", "0", 429), ("1", "true", "1", 408),
])
def test_calls_moderation_retries(
    monkeypatch: pytest.MonkeyPatch, retries: str, directive: str, last: str, status: int,
) -> None:
    monkeypatch.setenv("DEFAULT_MAX_RETRIES", retries)
    server = rejecting_provider(status, kind=directive, env=monkeypatch)
    expected = Timeout if status == HTTPStatus.REQUEST_TIMEOUT else RateLimitError
    with server as router, pytest.raises(expected) as raised:
        asyncio.run(router.amoderation(input="hi"))
    match raised.value:
        case (Timeout() | RateLimitError()) as error:
            assert error.code == "denied"
            assert error.status_code == status
            assert error.response is not None
            assert error.response.headers["x-attempt"] == last
        case object():
            pytest.fail("expected an HTTP moderation error")

@pytest.mark.parametrize("status", [400, 429])
def test_calls_provider_error(status: int) -> None:
    limited = status == HTTPStatus.TOO_MANY_REQUESTS
    expected = RateLimitError if limited else BadRequestError
    with rejecting_provider(status) as router, pytest.raises(expected) as raised:
        asyncio.run(router.aembedding("public", ["hi"]))
    assert raised.value.status_code == status
    assert raised.value.param is None
    match raised.value:
        case RateLimitError() as error:
            assert not error.headers
        case object():
            assert raised.value.type is raised.value.code is None

@pytest.mark.parametrize("moderation", [False, True])
def test_calls_rate_limit_headers(*, moderation: bool) -> None:
    with rejecting_provider(429, kind="rate_limit_error") as router:
        if moderation:
            pending = router.amoderation(model="public", input="hi")
        else:
            pending = router.avector_store_search(
                model="public", vector_store_id=vector.STORE_ID, query=vector.SEARCH_QUERY,
            )
        with pytest.raises(RateLimitError) as raised:
            asyncio.run(pending)
    assert raised.value.status_code == HTTPStatus.TOO_MANY_REQUESTS
    assert not raised.value.headers
    response = raised.value.response
    assert response is not None
    if moderation:
        assert response.headers["x-vendor"] == "vendor"
    else:
        assert not response.headers

def test_calls_vector_bad_request() -> None:
    with rejecting_provider(429) as router, pytest.raises(BadRequestError) as raised:
        asyncio.run(router.avector_store_search(
            model="public", vector_store_id=vector.STORE_ID, query=vector.SEARCH_QUERY,
        ))
    check_bodyless(raised.value, HTTPStatus.TOO_MANY_REQUESTS)

@pytest.mark.parametrize(("status", "kind", "expected"), [
    (400, "bad_input", BadRequestError), (429, "rate_limit_error", RateLimitError),
])
def test_calls_edit_error(status: int, kind: str, expected: type[sdk.APIStatusError]) -> None:
    server = rejecting_provider(status, "dall-e-2", kind=kind)
    with server as router, pytest.raises(expected) as raised:
        asyncio.run(router.aimage_edit(model="public", image=b"image", prompt="cat"))
    error = raised.value
    match error:
        case BadRequestError():
            check_bodyless(error, HTTPStatus.BAD_REQUEST)
        case RateLimitError():
            assert error.status_code == HTTPStatus.TOO_MANY_REQUESTS
            assert not error.headers
        case sdk.APIStatusError():
            pytest.fail(f"unexpected image edit error: {error!r}")
    response = error.response
    assert response is not None
    assert response.status_code == status
    assert not response.headers

@pytest.mark.parametrize("operation", ["vector", "edit"])
def test_calls_wrapped_timeout(operation: str) -> None:
    with rejecting_provider(504, "dall-e-2", kind="gateway_timeout") as router:
        if operation == "edit":
            pending = router.aimage_edit(model="public", image=b"image", prompt="cat")
        else:
            pending = router.avector_store_search(
                model="public", vector_store_id=vector.STORE_ID, query=vector.SEARCH_QUERY,
            )
        with pytest.raises(Timeout) as raised:
            asyncio.run(pending)
    assert raised.value.status_code == HTTPStatus.GATEWAY_TIMEOUT

VIDEO_ERROR_CASES: tuple[tuple[str, dict[str, CallValue]], ...] = (
    ("avideo_generation", {"prompt": "cat"}),
    ("avideo_edit", {"prompt": "cat", "video_id": "vid-1"}),
    ("avideo_remix", {"prompt": "cat", "video_id": "vid-1"}),
    ("avideo_extension", {"prompt": "cat", "video_id": "vid-1", "seconds": "4"}),
    ("avideo_create_character", {"name": "hero", "video": ("clip.mp4", b"video")}),
    ("avideo_get_character", {"character_id": "char-1"}),
)

@pytest.mark.parametrize(("operation", "arguments"), VIDEO_ERROR_CASES)
def test_calls_video_error(operation: str, arguments: dict[str, CallValue]) -> None:
    with rejecting_provider(400, "sora-2", kind="bad_input") as router:
        methods = {
            "avideo_generation": router.avideo_generation, "avideo_edit": router.avideo_edit,
            "avideo_remix": router.avideo_remix, "avideo_extension": router.avideo_extension,
            "avideo_create_character": router.avideo_create_character,
            "avideo_get_character": router.avideo_get_character,
        }
        with pytest.raises(BadRequestError) as raised:
            asyncio.run(methods[operation](model="public", **arguments))
    check_bodyless(raised.value, HTTPStatus.BAD_REQUEST)

@pytest.mark.parametrize("channel", ["metadata", "litellm_metadata", None])
def test_calls_video_list(channel: str | None) -> None:
    limits = {"rpm": 7, "tpm": 120}
    marker: dict[str, JsonValue] = {"_litellm_router_usage_counted_tokens": 0}
    defaults: dict[str, JsonValue] = {"model_group": "misc", **(marker if channel is None else {})}
    with closing(VideoServer()) as server:
        router = router_for(server.url, "sora-2", limits=limits, metadata=defaults)
        args: dict[str, CallValue] = {} if channel is None else {channel: marker}
        page = JSON_OBJECT.validate_python(router.video_list(model="public"))
        reply = JSON_OBJECT.validate_python(asyncio.run(router.avideo_list(model="public", **args)))
    assert "_hidden_params" not in page
    hidden = JSON_OBJECT.validate_python(reply.pop("_hidden_params"))
    assert hidden["model_id"] == "east"
    headers = JSON_OBJECT.validate_python(hidden["additional_headers"])
    assert headers["x-litellm-model-group"] == "public"
    assert headers["x-ratelimit-limit-requests"] == limits["rpm"]
    assert headers["x-ratelimit-remaining-requests"] == limits["rpm"] - 1
    assert headers["x-ratelimit-limit-tokens"] == limits["tpm"]
    assert headers["x-ratelimit-remaining-tokens"] == limits["tpm"]
    assert page == reply
    assert page["data"]

def test_calls_video_get_errors() -> None:
    detail = {"message": "rejected", "type": "bad_input", "param": "input", "code": "denied"}
    expected = {"error": detail}
    with rejecting_provider(400, "sora-2", kind="bad_input") as router:
        assert router.video_list(model="public") == expected
        content = asyncio.run(router.avideo_content(model="public", video_id="vid-1"))
        listed = asyncio.run(router.avideo_list(model="public"))
    assert content == json.dumps(expected).encode()
    page = JSON_OBJECT.validate_python(listed)
    hidden = JSON_OBJECT.validate_python(page.pop("_hidden_params"))
    assert page == expected
    assert "data" not in page
    assert hidden["model_id"] == "east"
    headers = JSON_OBJECT.validate_python(hidden["additional_headers"])
    assert headers["x-litellm-model-group"] == "public"
    assert headers["x-litellm-attempted-retries"] == 0
    assert headers["x-litellm-attempted-fallbacks"] == 0

def test_calls_video_status() -> None:
    server = rejecting_provider(400, "sora-2", kind="bad_input")
    with server as router, pytest.raises(errors.InternalServerError) as raised:
        asyncio.run(router.avideo_status(model="public", video_id="vid-1"))
    error = raised.value
    assert error.status_code == HTTPStatus.INTERNAL_SERVER_ERROR
    assert error.type == "internal_server_error"
    assert error.param is error.code is None
    with rejecting_provider(400, "sora-2", kind="video") as valid:
        result = asyncio.run(valid.avideo_status(model="public", video_id="vid-1"))
    match result:
        case VideoObject():
            assert result.id.startswith("video_")
            assert result.status == "queued"
        case object():
            pytest.fail("expected the video status object")


def check_bodyless(error: BadRequestError, status: HTTPStatus) -> None:
    assert error.status_code == status
    assert error.type is error.param is error.code is None

@pytest.mark.parametrize("operation", ["create", "retrieve", "moderation", "cancel", "file"])
@pytest.mark.parametrize(("status", "expected", "with_code"), [
    (400, BadRequestError, False), (400, BadRequestError, True), (404, NotFoundError, True),
    (408, Timeout, True), (409, APIError, True), (429, RateLimitError, True), (504, Timeout, True),
])
def test_calls_sdk_status(
    operation: str, status: int,
    expected: type[BadRequestError | NotFoundError | RateLimitError | Timeout | APIError],
    *, with_code: bool,
) -> None:
    server = rejecting_provider(status, with_code=with_code)
    with server as router, pytest.raises(expected) as raised:
        asyncio.run(sdk_call(router, operation))
    error = raised.value
    assert error.type == "invalid_request_error"
    assert error.param == "input"
    assert error.code == ("denied" if with_code else None)
    match error:
        case sdk.APIStatusError() | Timeout() | SdkAPIError():
            assert error.status_code == status
            response = error.response
            assert response is not None
            assert response.status_code == status
            assert response.headers["x-vendor"] == "vendor"
        case object():
            pytest.fail("expected an SDK exception with an HTTP response")
    match error:
        case RateLimitError():
            assert not error.headers
        case object():
            pass

def test_calls_responses_error() -> None:
    with ResponsesServer() as server:
        router = router_for(server.url, GOOD_MODEL, "bad-key")
        with pytest.raises(errors.AuthenticationError) as raised:
            asyncio.run(router.aresponses(model="public", input="hi"))
        assert raised.value.status_code == HTTPStatus.UNAUTHORIZED

def test_calls_hidden_params() -> None:
    fields: dict[str, JsonValue] = {
        "id": "cntr_1", "object": "container", "created_at": 1, "status": "active",
        "_hidden_params": {"model_id": "east"},
    }
    match answer_from("acreate_container", json.dumps(fields)):
        case containers.ContainerObject() as result:
            hidden = result._hidden_params  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L2159
            assert hidden == {"model_id": "east"}
            assert "_hidden_params" not in JSON_OBJECT.validate_json(result.model_dump_json())
        case object():
            pytest.fail("expected a container with private routing metadata")

@pytest.mark.parametrize(
    "kind", ["avideo_content", "aretrieve_container_file_content", "allm_passthrough_route"],
)
def test_calls_bytes(kind: str) -> None:
    content = b"\x00\xff"
    assert answer_from(kind, content) is content

@pytest.mark.parametrize(("wire", "expected"), [
    ('{"data":[],"_hidden_params":{"model_id":"east"}}', '{"data":[]}'),
    ('[{"data":[]}]', '[{"data":[]}]'), ("false", "false"), ("null", "null"),
])
def test_calls_plain_json(wire: str, expected: str) -> None:
    result = answer_from("allm_passthrough_route", wire)
    assert json.dumps(result, separators=(",", ":")) == expected

def test_calls_container_server() -> None:
    with closing(ContainerServer()) as server:
        base = f"{server.url}/v1"
        router = router_for(base, GOOD_MODEL)
        result = asyncio.run(router.acreate_container(model="public", name=CONTAINER_NAME))
        (call,) = server.calls
        assert call["path"] == CONTAINERS_PATH
        assert JSON_OBJECT.validate_json(call["body"])["name"] == CONTAINER_NAME
    check_container(result, base)

def test_calls_container_mock() -> None:
    router = router_for(None, GOOD_MODEL)
    pending = router.acreate_container(model="public", name=CONTAINER_NAME, mock_response=CONTAINER)
    check_container(asyncio.run(pending), "https://api.openai.com")


def check_container(result: Answer, base: str) -> None:
    match result:
        case containers.ContainerObject():
            assert result.name == CONTAINER_NAME
            hidden = result._hidden_params  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/litellm_core_utils/llm_response_utils/response_metadata.py#L118
            assert hidden["api_base"] == base
            assert hidden["model_id"] == "east"
        case object():
            pytest.fail("expected a container")

def test_calls_container_files() -> None:
    with closing(FileServer()) as server:
        router = router_for(f"{server.url}/v1", GOOD_MODEL)
        args = {"model": "public", "container_id": CONTAINER_ID, "file_id": FILE_ID}
        retrieved = asyncio.run(router.aretrieve_container_file(**args))
        deleted = asyncio.run(router.adelete_container_file(**args))
        match retrieved, deleted:
            case (
                containers.ContainerFileObject(id=file_id),
                containers.DeleteContainerFileResponse(id=deleted_id, deleted=True),
            ):
                assert file_id == deleted_id == FILE_ID
            case object():
                pytest.fail("expected container file response models")

@pytest.mark.parametrize("grouped", [False, True])
def test_calls_batch_groups(*, grouped: bool) -> None:
    first: JsonValue = [{"role": "user", "content": "first"}]
    messages: JsonValue = [first, [{"role": "user", "content": "fail"}]] if grouped else first
    with RouterServer() as server:
        router = router_for(server.url, GOOD_MODEL)
        success, *failures = asyncio.run(router.abatch_completion(["public"], messages))
    match success, failures:
        case models.ModelResponse() as reply, [] if not grouped:
            assert reply.choices[0].message.content == "first"
        case [models.ModelResponse() as row], [[BadRequestError()]] if grouped:
            assert row.choices[0].message.content == "first"
        case object():
            pytest.fail("unexpected batch response shape")
