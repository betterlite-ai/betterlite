import asyncio
import importlib
import inspect
from collections.abc import Awaitable, Iterator
from contextlib import closing
from typing import Final, Protocol

import pytest
from batch_server import parameter_rows
from completion_server import GOOD_KEY
from endpoint_server import EndpointServer
from pydantic import JsonValue
from test_native_router_call import RouterServer, deployment
from test_router_calls import reply
from typing_extensions import override

import betterlite
import betterlite._router_types as router_models
from betterlite import Router
from betterlite import router as public_router
from betterlite._completion.arguments import JSON_OBJECT
from betterlite._completion.completion import settle_outcome
from betterlite._completion.stream import CustomStreamWrapper
from betterlite._custom_routing import CustomRoutingStrategyBase
from betterlite._native import NativeError, NativeRouterEndpoints
from betterlite._router.settings import normalize_strategy, settings_text
from betterlite.types import router as router_types
from betterlite.types.router import (
    AlertingConfig,
    AllowedFailsPolicy,
    DeploymentTypedDict,
    RetryPolicy,
    RouterGeneralSettings,
    RoutingStrategy,
)
from betterlite.types.utils import EmbeddingResponse, ModelResponse


class ReferenceRouter(Protocol):
    @staticmethod
    def get_valid_args() -> list[str]: ...


class ReferenceModule(Protocol):
    def __getattr__(self, name: str) -> type[ReferenceRouter]: ...


REFERENCE: Final[ReferenceModule] = importlib.import_module("litellm")
SIGNATURE: Final = inspect.signature(Router.__init__)
RETRIES: Final = 2
GLOBAL_FAILS: Final = 7


@pytest.fixture(autouse=True)
def _restore_debug_flag() -> Iterator[None]:
    original = betterlite.suppress_debug_info
    try:
        yield
    finally:
        betterlite.suppress_debug_info = original


def test_signature_parameters() -> None:
    expected = inspect.signature(REFERENCE.Router.__init__)
    assert parameter_rows(SIGNATURE) == parameter_rows(expected)
    assert Router.get_valid_args() == REFERENCE.Router.get_valid_args()


def test_exports() -> None:
    assert public_router.Router is Router
    assert public_router.CustomRoutingStrategyBase is CustomRoutingStrategyBase
    assert router_types.CustomRoutingStrategyBase is CustomRoutingStrategyBase
    assert set(router_types.__all__) == {*router_models.__all__, "CustomRoutingStrategyBase"}
    assert router_types.Deployment is router_models.Deployment
    assert router_types.RetryPolicy is router_models.RetryPolicy


def test_build_completion(monkeypatch: pytest.MonkeyPatch) -> None:
    with RouterServer() as server:
        monkeypatch.setenv("OPENAI_API_BASE", server.url)
        monkeypatch.setenv("OPENAI_API_KEY", GOOD_KEY)
        models = [
            deployment("primary", "openai/gpt-4o", server.url, GOOD_KEY),
            deployment("backup", "openai/gpt-4o-mini", server.url, GOOD_KEY),
        ]
        fallbacks: list[JsonValue] = [{"primary": ["backup"]}]
        router = Router(models, fallbacks=fallbacks, num_retries=0)
        answer = asyncio.run(
            router.acompletion("primary", [{"role": "user", "content": "echo"}])
        )
    assert reply(answer).choices[0].message.content == "echo"
    assert router.model_list == models
    assert router.model_names == {"primary", "backup"}
    assert router.fallbacks == fallbacks
    assert router.num_retries == 0
    assert router.routing_strategy == "simple-shuffle"
    assert router.cache_responses is False


def test_build_endpoint() -> None:
    with closing(EndpointServer()) as server:
        entry = deployment(
            "vectors", "openai/text-embedding-3-small", f"{server.url}/v1", GOOD_KEY
        )
        router = Router([entry], num_retries=0)
        match asyncio.run(router.aembedding("vectors", ["hello"])):
            case EmbeddingResponse() as answer:
                assert answer.model == "text-embedding-3-small"
            case object():
                pytest.fail("expected an embedding response")
        (sent,) = server.calls
    assert sent["path"] == "/v1/embeddings"
    assert JSON_OBJECT.validate_json(sent["body"])["input"] == ["hello"]


def test_build_chat(monkeypatch: pytest.MonkeyPatch) -> None:
    with RouterServer() as server:
        monkeypatch.setenv("OPENAI_API_BASE", server.url)
        monkeypatch.setenv("OPENAI_API_KEY", GOOD_KEY)
        model = deployment("chat", "openai/gpt-4o", server.url, GOOD_KEY)
        router = Router([model])
        result = router.chat.completions.create(
            model="chat", messages=[{"role": "user", "content": "sync"}]
        )
        match result:
            case ModelResponse():
                assert result.choices[0].message.content == "sync"
            case CustomStreamWrapper() | Awaitable():
                pytest.fail("expected a synchronous completion")


def test_build_async_chat(monkeypatch: pytest.MonkeyPatch) -> None:
    with RouterServer() as server:
        monkeypatch.setenv("OPENAI_API_BASE", server.url)
        monkeypatch.setenv("OPENAI_API_KEY", GOOD_KEY)
        model = deployment("chat", "openai/gpt-4o", server.url, GOOD_KEY)
        router = Router([model], default_litellm_params={"acompletion": True})
        result = router.chat.completions.create(
            model="chat", messages=[{"role": "user", "content": "async"}]
        )
        match asyncio.run(settle_outcome(result)):
            case ModelResponse() as answer:
                assert answer.choices[0].message.content == "async"
            case CustomStreamWrapper():
                pytest.fail("expected an asynchronous completion")


def test_build_chat_errors() -> None:
    sync = Router()
    with pytest.raises(ValueError, match="model"):
        _ = sync.chat.completions.create(messages=[])
    asynchronous = Router(default_litellm_params={"acompletion": True})
    create = asynchronous.chat.completions.create
    with pytest.raises(ValueError, match="model"):
        asyncio.run(settle_outcome(create(messages=[])))
    with pytest.raises(ValueError, match="stream"):
        asyncio.run(settle_outcome(create(messages=[], model="chat", stream="invalid")))


def test_build_defaults() -> None:
    first = Router()
    first.fallbacks.append({"primary": ["backup"]})
    first.context_window_fallbacks.append({"small": ["large"]})
    first.content_policy_fallbacks.append({"primary": ["safe"]})
    first.default_litellm_params["user"] = "alice"
    first.model_group_alias["alias"] = "primary"
    first.model_group_retry_policy["primary"] = RetryPolicy(DefaultRetries=1)
    first.routing_strategy_args["ttl"] = 1
    first.cache_kwargs["ttl"] = 1
    first.router_general_settings.async_only_mode = True
    second = Router()
    assert second.model_list == []
    assert second.model_list is not first.model_list
    assert second.model_names == set()
    assert second.fallbacks == []
    assert second.context_window_fallbacks == []
    assert second.content_policy_fallbacks == []
    assert second.default_litellm_params == {}
    assert second.model_group_alias == {}
    assert second.model_group_retry_policy == {}
    assert second.routing_strategy_args == {}
    assert second.cache_kwargs == {}
    assert second.router_general_settings == RouterGeneralSettings()
    assert second.num_retries == RETRIES


def test_build_timeouts(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("REQUEST_TIMEOUT", raising=False)
    monkeypatch.delenv("DEFAULT_COOLDOWN_TIME_SECONDS", raising=False)
    monkeypatch.delenv("ROUTER_MAX_FALLBACKS", raising=False)
    defaults = Router()
    assert (defaults.timeout, defaults.request_timeout) == (6000, None)
    assert (defaults.cooldown_time, defaults.max_fallbacks) == (5, 5)
    assert Router(timeout=12).request_timeout is None
    monkeypatch.setenv("REQUEST_TIMEOUT", "")
    monkeypatch.setenv("DEFAULT_COOLDOWN_TIME_SECONDS", "")
    monkeypatch.setenv("ROUTER_MAX_FALLBACKS", "")
    empty = Router(timeout=12)
    assert (empty.timeout, empty.request_timeout) == (12, None)
    assert (empty.cooldown_time, empty.max_fallbacks) == (5, 5)
    monkeypatch.setenv("REQUEST_TIMEOUT", "90.5")
    monkeypatch.setenv("DEFAULT_COOLDOWN_TIME_SECONDS", "3")
    monkeypatch.setenv("ROUTER_MAX_FALLBACKS", "4")
    configured = Router()
    assert (configured.timeout, configured.request_timeout) == (90.5, None)
    assert (configured.cooldown_time, configured.max_fallbacks) == (3, 4)
    explicit = Router(timeout=2, cooldown_time=0)
    assert (explicit.timeout, explicit.request_timeout) == (2, 90.5)
    assert explicit.cooldown_time == 0


def test_build_explicit_settings() -> None:
    params: dict[str, JsonValue] = {"temperature": 0}
    router = Router(
        cache_responses=True,
        default_litellm_params=params,
        context_window_fallbacks=[{"small": ["large"]}],
        content_policy_fallbacks=[{"first": ["second"]}],
        allowed_fails_policy=AllowedFailsPolicy(TimeoutErrorAllowedFails=1),
        disable_cooldowns=True,
    )
    params.clear()
    assert router.cache_responses is True
    assert router.default_litellm_params == {"temperature": 0}
    assert router.context_window_fallbacks == [{"small": ["large"]}]
    assert router.content_policy_fallbacks == [{"first": ["second"]}]
    assert router.allowed_fails_policy == AllowedFailsPolicy(TimeoutErrorAllowedFails=1)
    assert router.disable_cooldowns is True


def test_settings_defaults() -> None:
    text = settings_text(
        SIGNATURE, cache_kwargs={}, fallbacks=[], model_group_alias={},
        router_general_settings=RouterGeneralSettings(), enable_weighted_failover=False,
        routing_strategy="simple-shuffle", client_ttl=3600, tag_filtering_match_any=True,
    )
    assert JSON_OBJECT.validate_json(text) == {}
    router = Router(router_general_settings=RouterGeneralSettings(), model_group_alias={})
    assert router.allowed_fails == betterlite.allowed_fails
    nullable = Router(model_group_alias=None, router_general_settings=None, cache_responses=None)
    assert nullable.model_group_alias == {}
    assert nullable.router_general_settings == RouterGeneralSettings()
    assert nullable.cache_responses is False


def test_settings_nondefaults() -> None:
    text = settings_text(
        SIGNATURE, enable_weighted_failover=True, default_fallbacks=[], redis_host="",
        client_ttl=0, tag_filtering_match_any=False, num_retries=0, disable_cooldowns=False,
    )
    assert JSON_OBJECT.validate_json(text) == {
        "enable_weighted_failover": True, "default_fallbacks": [], "redis_host": "",
        "client_ttl": 0, "tag_filtering_match_any": False, "num_retries": 0,
        "disable_cooldowns": False,
    }
    with pytest.raises(ValueError, match="enable_weighted_failover"):
        Router(enable_weighted_failover=True)
    with pytest.raises(ValueError, match="tag_filtering_match_any"):
        Router(tag_filtering_match_any=False)
    with pytest.raises(ValueError, match="default_fallbacks"):
        Router(default_fallbacks=[])


def test_settings_unsupported() -> None:
    with pytest.raises(ValueError, match="redis_host") as refused:
        Router(redis_host="cache")
    assert type(refused.value.__cause__).__name__ == NativeError.__name__
    with pytest.raises(ValueError, match="model_group_alias"):
        Router(model_group_alias={"x": "y"})
    with pytest.raises(ValueError, match="router_general_settings"):
        Router(router_general_settings=RouterGeneralSettings(async_only_mode=True))
    with pytest.raises(ValueError, match="plugins"):
        Router(plugins=[])
    with pytest.raises(ValueError, match="auto_router_capability_limit"):
        Router(auto_router_capability_limit=int)


def test_settings_validation() -> None:
    with pytest.raises(ValueError, match="retry_policy"):
        Router(retry_policy={"UnknownRetries": 0})
    with pytest.raises(ValueError, match="exactly one key"):
        Router(fallbacks=[{"first": ["fallback"], "second": ["fallback"]}])
    with pytest.raises(ValueError, match="dictionary"):
        Router(content_policy_fallbacks=["invalid"])


def test_settings_deployment_mock() -> None:
    mock = ModelResponse(model="gpt-4o")
    item: DeploymentTypedDict = {
        "model_name": "demo",
        "litellm_params": {"model": "openai/gpt-4o", "mock_response": mock},
    }
    text = settings_text(SIGNATURE, model_list=[item])
    assert JSON_OBJECT.validate_json(text)["model_list"] == [{
        "model_name": "demo",
        "litellm_params": {
            "model": "openai/gpt-4o", "mock_response": mock.model_dump(exclude_none=True),
        },
    }]
    failure = ValueError("failed mock")
    item["litellm_params"]["mock_response"] = failure
    with pytest.raises(ValueError, match="mock_response") as error:
        Router([item])
    assert error.value.__cause__ is failure


def test_settings_models() -> None:
    assert normalize_strategy(None) is None
    assert normalize_strategy("simple-shuffle") == "simple-shuffle"
    assert normalize_strategy(RoutingStrategy.COST_BASED) == "cost-based-routing"
    text = settings_text(
        SIGNATURE,
        retry_policy=RetryPolicy(DefaultRetries=0),
        allowed_fails_policy=AllowedFailsPolicy(TimeoutErrorAllowedFails=1),
        alerting_config=AlertingConfig(webhook_url="https://example.org", alerting_threshold=None),
        routing_strategy=RoutingStrategy.LEAST_BUSY,
    )
    assert JSON_OBJECT.validate_json(text) == {
        "retry_policy": {"DefaultRetries": 0},
        "allowed_fails_policy": {"TimeoutErrorAllowedFails": 1},
        "alerting_config": {"webhook_url": "https://example.org"},
        "routing_strategy": "least-busy",
    }
    with pytest.raises(ValueError, match="least-busy"):
        Router(routing_strategy=RoutingStrategy.LEAST_BUSY)
    with pytest.raises(ValueError, match="unknown-strategy"):
        Router(routing_strategy="unknown-strategy")


def test_settings_globals() -> None:
    original = betterlite.allowed_fails
    original_retries = betterlite.num_retries
    try:
        betterlite.allowed_fails = GLOBAL_FAILS
        betterlite.num_retries = 0
        betterlite.suppress_debug_info = False
        assert JSON_OBJECT.validate_json(settings_text(SIGNATURE, allowed_fails=1)) == {
            "litellm_allowed_fails": GLOBAL_FAILS, "allowed_fails": 1,
        }
        router = Router()
        assert betterlite.suppress_debug_info
        assert router.allowed_fails == GLOBAL_FAILS
        assert router.num_retries == 0
        explicit = Router(allowed_fails=1, num_retries=RETRIES)
        assert explicit.allowed_fails == 1
        assert explicit.num_retries == RETRIES
    finally:
        betterlite.allowed_fails = original
        betterlite.num_retries = original_retries


def test_build_global_fallbacks() -> None:
    original = betterlite.fallbacks
    context = betterlite.context_window_fallbacks
    content = betterlite.content_policy_fallbacks
    default = betterlite.default_fallbacks
    try:
        betterlite.fallbacks = [{"primary": ["backup"]}]
        betterlite.context_window_fallbacks = [{"small": ["large"]}]
        betterlite.content_policy_fallbacks = [{"first": ["second"]}]
        betterlite.default_fallbacks = ["last"]
        router = Router()
        assert router.fallbacks == [{"primary": ["backup"]}, {"*": ["last"]}]
        assert router.context_window_fallbacks == [{"small": ["large"]}]
        assert router.content_policy_fallbacks == [{"first": ["second"]}]
        assert betterlite.fallbacks == [{"primary": ["backup"]}]
        betterlite.default_fallbacks = None
        explicit = Router(fallbacks=[], context_window_fallbacks=[], content_policy_fallbacks=[])
        assert explicit.fallbacks == []
        assert explicit.context_window_fallbacks == []
        assert explicit.content_policy_fallbacks == []
    finally:
        betterlite.fallbacks = original
        betterlite.context_window_fallbacks = context
        betterlite.content_policy_fallbacks = content
        betterlite.default_fallbacks = default


class RecordingRouter(Router):
    initialized = False
    flushed = False

    @override
    def apply_default_settings(self) -> None:
        assert self.retry_policy == RetryPolicy(DefaultRetries=1)
        assert self.native_endpoints.__class__ is NativeRouterEndpoints
        assert self.model_names == set()
        self.initialized = True
        super().apply_default_settings()

    @override
    def flush_cache(self) -> None:
        assert self.retry_policy is None
        self.flushed = True
        super().flush_cache()


def test_methods_lifecycle() -> None:
    router = RecordingRouter(retry_policy={"DefaultRetries": 1})
    assert router.initialized
    assert not router.flushed
    router.discard()
    assert router.retry_policy == RetryPolicy(DefaultRetries=1)
    router.reset()
    assert router.retry_policy is None
    assert router.flushed
    other = Router(retry_policy=RetryPolicy(DefaultRetries=0))
    other.flush_cache()
    assert other.retry_policy == RetryPolicy(DefaultRetries=0)


@pytest.mark.parametrize(
    ("key", "masked"),
    [("abcd", "ab**********"), ("a", "a**********"), ("", "**********")],
)
def test_methods_mask(key: str, masked: str) -> None:
    item: DeploymentTypedDict = {
        "model_name": "primary",
        "litellm_params": {"api_key": key, "model": "openai/gpt-4o"},
        "model_info": {"id": "test"},
    }
    printed = Router().print_deployment(item)
    assert printed["litellm_params"] == {"api_key": masked, "model": "openai/gpt-4o"}
    assert item["litellm_params"].get("api_key") == key
    assert printed.get("model_info") is not item.get("model_info")


def test_methods_no_key() -> None:
    item: DeploymentTypedDict = {"model_name": "primary", "litellm_params": {"model": "test"}}
    printed = Router().print_deployment(item)
    assert printed == item
    assert printed["litellm_params"] is not item["litellm_params"]


def test_methods_redaction_flag() -> None:
    original = betterlite.redact_user_api_key_info
    item: DeploymentTypedDict = {
        "model_name": "primary",
        "litellm_params": {"api_key": GOOD_KEY, "aws_secret_access_key": GOOD_KEY},
    }
    try:
        betterlite.redact_user_api_key_info = True
        printed = Router().print_deployment(item)
        assert printed["litellm_params"] == {
            "api_key": "sk**********", "aws_secret_access_key": GOOD_KEY,
        }
    finally:
        betterlite.redact_user_api_key_info = original
