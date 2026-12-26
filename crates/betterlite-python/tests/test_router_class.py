import asyncio
import importlib
import inspect
from typing import Final, Protocol

import pytest
from completion_server import GOOD_KEY
from pydantic import JsonValue
from test_fine_tuning import parameter_rows
from test_native_router_call import RouterServer, deployment
from test_router_calls import reply
from typing_extensions import override

import betterlite
from betterlite import _router_types
from betterlite._completion.arguments import JSON_OBJECT
from betterlite._custom_routing import CustomRoutingStrategyBase
from betterlite._native import NativeError, NativeRouterEndpoints
from betterlite._router.settings import settings_text
from betterlite.router import Router
from betterlite.router import CustomRoutingStrategyBase as RouterStrategy
from betterlite.types import router as router_types
from betterlite.types.router import (
    AlertingConfig,
    AllowedFailsPolicy,
    DeploymentTypedDict,
    RetryPolicy,
    RouterGeneralSettings,
    RoutingStrategy,
)


class ReferenceRouter(Protocol):
    @staticmethod
    def get_valid_args() -> list[str]: ...


class ReferenceModule(Protocol):
    def __getattr__(self, name: str) -> type[ReferenceRouter]: ...


REFERENCE: Final[ReferenceModule] = importlib.import_module("litellm")
SIGNATURE: Final = inspect.signature(Router.__init__)
RETRIES: Final = 2
GLOBAL_FAILS: Final = 7


def test_signature_parameters() -> None:
    expected = inspect.signature(REFERENCE.Router.__init__)
    assert parameter_rows(SIGNATURE) == parameter_rows(expected)
    assert Router.get_valid_args() == REFERENCE.Router.get_valid_args()


def test_exports() -> None:
    assert betterlite.Router is Router
    assert RouterStrategy is CustomRoutingStrategyBase
    assert router_types.CustomRoutingStrategyBase is CustomRoutingStrategyBase
    assert set(router_types.__all__) == {*_router_types.__all__, "CustomRoutingStrategyBase"}
    assert router_types.Deployment is _router_types.Deployment
    assert router_types.RetryPolicy is _router_types.RetryPolicy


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


def test_settings_models() -> None:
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
        assert JSON_OBJECT.validate_json(settings_text(SIGNATURE, allowed_fails=1)) == {
            "litellm_allowed_fails": GLOBAL_FAILS, "allowed_fails": 1,
        }
        router = Router()
        assert router.allowed_fails == GLOBAL_FAILS
        assert router.num_retries == 0
        explicit = Router(allowed_fails=1, num_retries=RETRIES)
        assert explicit.allowed_fails == 1
        assert explicit.num_retries == RETRIES
    finally:
        betterlite.allowed_fails = original
        betterlite.num_retries = original_retries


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
