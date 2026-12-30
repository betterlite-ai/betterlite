import asyncio
import datetime as dt
import importlib
import inspect
import subprocess
import sys
from collections.abc import Callable, Generator, Iterator, Mapping, Sequence
from contextlib import closing, contextmanager
from copy import deepcopy
from functools import partial
from typing import Final, Protocol

import httpx
import pytest
import test_native_router_cooldown as cooldown
import test_router_defaults as checks
from batch_server import parameter_rows
from completion_server import BROKEN_MODEL, GOOD_KEY, GOOD_MODEL, CompletionServer, model_response
from endpoint_server import EndpointServer
from pydantic import JsonValue
from test_model_info import REFERENCE_COST
from test_native_router_call import RouterServer, deployment
from test_router_calls import PROMPT, Answer, reply
from test_router_defaults import DEADLINE, stream_deadlines
from typing_extensions import override

import betterlite
import betterlite._router_types as router_models
from betterlite import Router, exceptions
from betterlite import router as public_router
from betterlite._completion.arguments import JSON_OBJECT, CallValue, response_format_value
from betterlite._completion.classes import Chat
from betterlite._completion.completion import settle_outcome
from betterlite._custom_routing import CustomRoutingStrategyBase
from betterlite._native import NativeError, NativeRouterEndpoints
from betterlite._router.settings import normalize_strategy, settings_text
from betterlite.caching import Cache, LiteLLMCacheType, disable_cache
from betterlite.exceptions import BadRequestError, ContextWindowExceededError, InternalServerError
from betterlite.types import router as router_types
from betterlite.types.router import AlertingConfig, AllowedFailsPolicy, RouterGeneralSettings
from betterlite.types.utils import EmbeddingResponse, ModelResponse


class ReferencePatterns(Protocol):
    patterns: dict[str, list[router_types.CatalogRow]]


class ReferenceRouter(Protocol):
    model_list: list[router_types.CatalogRow]
    pattern_router: ReferencePatterns
    team_pattern_routers: dict[str, ReferencePatterns]
    deployment_names: list[str]
    deployment_latency_map: dict[str, int]
    model_id_to_deployment_index_map: dict[str, int]  # ast-grep-ignore: no-long-names
    model_name_to_deployment_indices: dict[str, list[int]]  # ast-grep-ignore: no-long-names
    default_litellm_params: dict[str, JsonValue]

    def __init__(
        self, model_list: Sequence[Mapping[str, CallValue]], *, timeout: float | None = None,
        default_litellm_params: dict[str, JsonValue] | None = None,
    ) -> None: ...

    def discard(self) -> None: ...

    @staticmethod
    def get_valid_args() -> list[str]: ...


class ReferenceSets(Protocol):
    def __getattr__(self, name: str) -> set[str]: ...


class ReferenceModule(Protocol):
    def __getattr__(self, name: str) -> type[ReferenceRouter]: ...


recorded = checks.recorded
REFERENCE: Final[ReferenceModule] = importlib.import_module("litellm")
provider = cooldown.provider
SIGNATURE: Final = inspect.signature(Router.__init__)
RETRIES: Final = 2
GLOBAL_FAILS: Final = 7
AFFINITY_TTL: Final = 3600
DEFAULT_TIMEOUT: Final = 6000.0
EMPTY_FALLBACKS: Final[list[str]] = []
MODEL_ALIASES: Final[dict[str, str | router_types.RouterModelGroupAliasItem]] = {"x": "y"}
EMPTY_PLUGINS: Final[list[router_types.RoutingPlugin]] = []


@contextmanager
def discarding(router: ReferenceRouter) -> Generator[ReferenceRouter, None, None]:
    try:
        yield router
    finally:
        router.discard()


@pytest.fixture(autouse=True)
def restore_router_globals() -> Iterator[None]:
    costs = betterlite.model_cost.copy()
    reference_costs = deepcopy(REFERENCE_COST.model_cost)
    models = betterlite.open_ai_chat_completion_models.copy()
    original = (
        betterlite.suppress_debug_info, betterlite.redact_user_api_key_info,
        betterlite.allowed_fails, betterlite.num_retries,
        betterlite.fallbacks, betterlite.default_fallbacks,
        betterlite.context_window_fallbacks, betterlite.content_policy_fallbacks,
        betterlite.request_timeout, betterlite.request_timeout_explicitly_set,
        betterlite.cache,
    )
    try:
        yield
    finally:
        betterlite.model_cost.clear()
        betterlite.model_cost.update(costs)
        REFERENCE_COST.model_cost.clear()
        REFERENCE_COST.model_cost.update(reference_costs)
        betterlite.open_ai_chat_completion_models.intersection_update(models)
        if betterlite.cache is not original[-1]:
            disable_cache()
        (
            betterlite.suppress_debug_info, betterlite.redact_user_api_key_info,
            betterlite.allowed_fails, betterlite.num_retries,
            betterlite.fallbacks, betterlite.default_fallbacks,
            betterlite.context_window_fallbacks, betterlite.content_policy_fallbacks,
            betterlite.request_timeout, betterlite.request_timeout_explicitly_set,
            betterlite.cache,
        ) = original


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


@pytest.mark.parametrize("inherited", [False, True])
def test_build_completion(provider: CompletionServer, *, inherited: bool) -> None:
    fallbacks: list[JsonValue] = [{"primary": ["backup"]}]
    models = [
        deployment("primary", f"openai/{BROKEN_MODEL}", provider.url, GOOD_KEY),
        deployment("backup", f"openai/{GOOD_MODEL}", provider.url, GOOD_KEY),
    ]
    if inherited:
        betterlite.fallbacks = fallbacks
        router = Router(models, num_retries=0)
    else:
        router = Router(models, fallbacks=fallbacks, num_retries=0)
    answer = asyncio.run(router.acompletion("primary", [{"role": "user", "content": "echo"}]))
    assert [call["body"].get("model") for call in provider.calls] == [BROKEN_MODEL, GOOD_MODEL]
    assert reply(answer).model == GOOD_MODEL
    assert (router.fallbacks, router.num_retries) == (fallbacks, 0)


@pytest.mark.parametrize(("retries", "attempts"), [(None, 1), (1, 2)])
def test_build_retry_defaults(
    provider: CompletionServer, retries: int | None, attempts: int,
) -> None:
    entry = deployment("primary", f"openai/{BROKEN_MODEL}", provider.url, GOOD_KEY)
    if retries is not None:
        params = JSON_OBJECT.validate_python(entry["litellm_params"])
        entry["litellm_params"] = {**params, "num_retries": retries}
    router = Router([entry], num_retries=0, disable_cooldowns=True)
    with pytest.raises(InternalServerError) as failure:
        asyncio.run(router.acompletion(
            "primary", [{"role": "user", "content": "echo"}], disable_fallbacks=True,
        ))
    assert [call["body"].get("model") for call in provider.calls] == [BROKEN_MODEL] * attempts
    if retries is not None:
        assert failure.value.num_retries == retries
        assert failure.value.max_retries == retries


def test_build_catalog(provider: CompletionServer, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("ROUTER_MODEL", "openai/gpt-4o-mini")
    monkeypatch.setenv("ROUTER_DROP", "true")
    shared: dict[str, JsonValue] = {
        "model": "openai/gpt-4o", "organization": ["x", "y"],
        "api_base": provider.url, "api_key": GOOD_KEY, "drop_params": "os.environ/ROUTER_DROP",
        "metadata": {"source": "constructor", "enabled": True},
    }
    models: list[dict[str, JsonValue]] = [
        deployment("solo", "os.environ/ROUTER_MODEL", provider.url, GOOD_KEY),
        {"model_name": "team", "litellm_params": shared},
        {
            "model_name": "fixed", "litellm_params": {"model": "openai/gpt-4o"},
            "model_info": {"id": "pinned", "team_id": "team", "team_public_model_name": "public"},
        },
    ]
    router = Router(models)
    with discarding(REFERENCE.Router(models)) as reference:
        assert router.model_list == reference.model_list
        assert router.deployment_names == reference.deployment_names
        assert router.deployment_latency_map == reference.deployment_latency_map
        assert router.model_id_to_deployment_index_map == reference.model_id_to_deployment_index_map
        assert router.model_name_to_deployment_indices == reference.model_name_to_deployment_indices
    solo, first, second, fixed = router.model_list
    assert router.deployment_latency_map["os.environ/ROUTER_MODEL"] == 0
    assert solo["litellm_params"]["model"] == "openai/gpt-4o-mini"
    assert first["litellm_params"]["drop_params"] is True
    assert solo["model_info"]["id"]
    assert first["model_info"]["id"] == second["model_info"]["id"]
    assert first["litellm_params"]["organization"] == "x"
    assert second["litellm_params"]["organization"] == "y"
    assert fixed["model_info"]["id"] == "pinned"
    assert router.team_model_to_deployment_indices == {("team", "public"): [3]}
    assert router.team_public_model_names == frozenset({"public"})
    assert router.healthy_deployments is router.model_list
    assert "model_info" not in models[0]
    assert shared["organization"] == ["x", "y"]
    masked = router.print_deployment(solo)
    assert masked["litellm_params"]["api_key"] == "sk**********"
    assert solo["litellm_params"]["api_key"] == GOOD_KEY


def deployment_ids(router: Router | ReferenceRouter) -> tuple[list[JsonValue], dict[str, int]]:
    ids = [row["model_info"]["id"] for row in router.model_list]
    return ids, router.model_id_to_deployment_index_map


def check_deployment_ids(rows: list[dict[str, CallValue]]) -> Router:
    with discarding(REFERENCE.Router(deepcopy(rows))) as reference:
        router = Router(rows)
        assert deployment_ids(router) == deployment_ids(reference)
    assert len(router.model_id_to_deployment_index_map) == len(rows)
    return router


@pytest.mark.parametrize("key", ["metadata", "litellm_metadata"])
def test_build_metadata_ids(key: str) -> None:
    first, second = check_deployment_ids(checks.metadata_rows(key)).model_list
    assert first["litellm_params"][key] == second["litellm_params"][key]


@pytest.mark.parametrize("key", [None, "metadata", "litellm_metadata"])
def test_build_format_ids(key: str | None, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("ROUTER_MODEL", "openai/gpt-4o")
    first, second = check_deployment_ids(checks.format_rows(key)).model_list
    assert first["litellm_params"] == second["litellm_params"]


def test_build_azure_patterns(monkeypatch: pytest.MonkeyPatch) -> None:
    endpoint = "https://search.example.org"
    monkeypatch.setenv("SEARCH_URL", endpoint)
    monkeypatch.setenv("SEARCH_KEY", GOOD_KEY)
    sources: list[JsonValue] = [
        {"parameters": {"endpoint": "os.environ/SEARCH_URL", "key": "os.environ/SEARCH_KEY"}},
    ]
    monkeypatch.setenv("LITELLM_ENVIRONMENT", "development")
    monkeypatch.setenv("ROUTER_ORGANIZATION", "dev")
    params: dict[str, JsonValue] = {
        "model": "openai/gpt-4o", "organization": "os.environ/ROUTER_ORGANIZATION",
        "metadata": {"source": "router"}, "tpm": 120, "dataSources": sources,
    }
    entries: list[dict[str, JsonValue]] = [
        {
            "model_name": "openai/*", "litellm_params": params, "rpm": 4, "tpm": 240,
            "model_info": {
                "supported_environments": ["development"],
                "team_id": "trial", "team_public_model_name": "client/*",
            },
        },
        {
            "model_name": "inactive", "litellm_params": {"model": "openai/gpt-4o-mini"},
            "model_info": {"id": "staged", "supported_environments": ["production"]},
        },
        {
            "model_name": "empty", "model_info": {"id": "absent"},
            "litellm_params": {"model": "openai/empty", "organization": []},
        },
    ]
    router = Router(entries)
    patterns = router.pattern_router.patterns
    team = router.team_pattern_routers["trial"].patterns
    with discarding(REFERENCE.Router(entries)) as reference:
        assert patterns == reference.pattern_router.patterns
        assert team == reference.team_pattern_routers["trial"].patterns
        assert router.model_list == reference.model_list
    wildcard = patterns["openai/(.*)"][0]["litellm_params"]
    public = team["client/(.*)"][0]["litellm_params"]
    assert wildcard["dataSources"] == sources
    assert public["dataSources"] == sources
    assert wildcard["dataSources"] is not public["dataSources"]
    assert router.model_list[0]["litellm_params"]["dataSources"] == [
        {"parameters": {"endpoint": endpoint, "key": GOOD_KEY}},
    ]
    (active,) = router.model_list
    assert active["litellm_params"]["organization"] == "dev"
    assert (active["litellm_params"]["rpm"], active["litellm_params"]["tpm"]) == (4, 120)
    assert router.provider_default_deployment_ids == [active["model_info"]["id"]]
    assert router.model_names == {"openai/*", "inactive", "empty"}
    assert "staged" in betterlite.model_cost
    assert {"absent", "openai/empty"}.isdisjoint(betterlite.model_cost)
    assert params["organization"] == "os.environ/ROUTER_ORGANIZATION"


def test_build_pattern_order(provider: CompletionServer) -> None:
    names = ("*", "openai/*", "o*ai*")
    models = [deployment(name, "openai/gpt-4o", provider.url, GOOD_KEY) for name in names]
    models.append(deployment("openai/*", "openai/gpt-4o-mini", provider.url, GOOD_KEY))
    router = Router(models)
    patterns = router.pattern_router.patterns
    assert list(patterns) == ["o(.*)ai(.*)", "openai/(.*)", "(.*)"]
    assert patterns["openai/(.*)"] == [router.model_list[1], router.model_list[3]]


def test_build_invalid_environment(monkeypatch: pytest.MonkeyPatch) -> None:
    entry: dict[str, JsonValue] = {
        "model_name": "demo", "litellm_params": {"model": "openai/gpt-4o"},
        "model_info": {"supported_environments": ["unknown"]},
    }
    text = settings_text(SIGNATURE, model_list=[entry])
    monkeypatch.delenv("LITELLM_ENVIRONMENT", raising=False)
    for environment in (None, "invalid", "production"):
        if environment is not None:
            monkeypatch.setenv("LITELLM_ENVIRONMENT", environment)
        field = "supported_environments" if environment == "production" else "LITELLM_ENVIRONMENT"
        with pytest.raises(ValueError, match=field):
            router_types.DeploymentCatalog(text)


def test_build_endpoint() -> None:
    with closing(EndpointServer()) as server:
        entry = deployment("vectors", "openai/text-embedding-3-small", f"{server.url}/v1", GOOD_KEY)
        router = Router([entry], num_retries=0)
        match asyncio.run(router.aembedding("vectors", ["hello"])):
            case EmbeddingResponse() as answer:
                assert answer.model == "text-embedding-3-small"
            case object():
                pytest.fail("expected an embedding response")
        (sent,) = server.calls
    assert sent["path"] == "/v1/embeddings"
    assert JSON_OBJECT.validate_json(sent["body"])["input"] == ["hello"]


@pytest.mark.parametrize("asynchronous", [False, True])
def test_build_chat(*, asynchronous: bool) -> None:
    with RouterServer(delay=3) as server:
        entry = deployment("chat", f"openai/{GOOD_MODEL}", server.url, GOOD_KEY)
        params = JSON_OBJECT.validate_python(entry["litellm_params"])
        entry["litellm_params"] = {**params, "timeout": 2}
        defaults: dict[str, JsonValue] = {"acompletion": asynchronous}
        router = Router([entry], timeout=12, num_retries=0, default_litellm_params=defaults)
        assert router.chat.__class__ is Chat
        assert router.chat.params is router.default_litellm_params
        assert router.chat.completions.router_obj is router
        assert router.chat.params["timeout"] == router.timeout
        outcome = router.chat.completions.create(messages=PROMPT, model="chat")
        assert inspect.isawaitable(outcome) is asynchronous
        assert model_response(asyncio.run(settle_outcome(outcome))).model == GOOD_MODEL
        with pytest.raises(exceptions.Timeout):
            asyncio.run(router.acompletion("chat", PROMPT))
        assert defaults == {"acompletion": asynchronous}
        checks.check_chat_timeout(entry, asynchronous=asynchronous)


@pytest.mark.parametrize("asynchronous", [False, True])
def test_build_chat_params(recorded: list[dict[str, JsonValue]], *, asynchronous: bool) -> None:
    model, bias = checks.check_chat_params(recorded, asynchronous=asynchronous)
    assert (model, bias) == (GOOD_MODEL, {"12": -3})


@pytest.mark.parametrize("asynchronous", [False, True])
def test_build_chat_user_dict(recorded: list[dict[str, JsonValue]], *, asynchronous: bool) -> None:
    encoded = checks.check_chat_mapping(asynchronous=asynchronous)
    (settings,) = recorded
    params = JSON_OBJECT.validate_python(settings["default_litellm_params"])
    assert params["metadata"] == params["litellm_metadata"] == encoded


@pytest.mark.parametrize(("timeout", "params"), [
    (None, {}), (12, {"temperature": 0.2}), (None, {"acompletion": True}),
    (None, {"metadata": {"source": "client", "caching_groups": [["a", "b"]]}}),
    (12, {"timeout": 8, "max_retries": 3, "metadata": {"source": "client"}}),
])
def test_build_call_defaults(timeout: float | None, params: dict[str, JsonValue]) -> None:
    expected = REFERENCE.Router([], timeout=timeout, default_litellm_params=deepcopy(params))
    with discarding(expected):
        router = Router(timeout=timeout, default_litellm_params=params)
        assert router.default_litellm_params == expected.default_litellm_params
        assert router.chat.params == expected.default_litellm_params


def test_build_defaults() -> None:
    first = Router()
    first.fallbacks.append({"primary": ["backup"]})
    first.context_window_fallbacks.append({"small": ["large"]})
    first.content_policy_fallbacks.append({"primary": ["safe"]})
    first.default_litellm_params["user"] = "alice"
    assert first.model_group_alias is not None
    first.model_group_alias["alias"] = "primary"
    assert first.model_group_retry_policy is not None
    first.model_group_retry_policy["primary"] = router_types.RetryPolicy(DefaultRetries=1)
    assert first.routing_strategy_args is not None
    first.routing_strategy_args["ttl"] = 1
    first.cache_kwargs["ttl"] = 1
    first.router_general_settings.async_only_mode = True
    second = Router()
    assert second.model_list is not first.model_list
    assert second.model_names == set()
    for empty in (
        second.model_list, second.fallbacks, second.context_window_fallbacks,
        second.content_policy_fallbacks, second.search_tools, second.guardrail_list,
        second.routing_plugins, second.model_group_alias, second.model_group_retry_policy,
        second.routing_strategy_args, second.cache_kwargs, second.auto_routers,
        second.adaptive_routers, second.complexity_routers, second.quality_routers,
        second.team_pattern_routers, second.pattern_router.patterns,
    ):
        assert not empty
    assert second.router_general_settings == RouterGeneralSettings()
    assert "user" not in second.default_litellm_params
    assert second.num_retries == RETRIES


def test_build_public_settings() -> None:
    router = Router()
    for flag in (
        router.set_verbose, router.ignore_invalid_deployments, router.enable_pre_call_checks,
        router.enable_tag_filtering, router.enable_health_check_routing, router.cache_responses,
        router.enable_weighted_failover, router.health_check_ignore_transient_errors,
    ):
        assert flag is False
    for optional in (
        router.auto_router_capability_limit, router.fallback_access_check,
        router.fallback_budget_check, router.assistants_config, router.default_priority,
        router.disable_cooldowns, router.stream_timeout, router.retry_policy,
        router.allowed_fails_policy, router.background_health_check_model_groups,
        router.model_group_affinity_config, router.provider_budget_config, router.alerting_config,
        router.default_max_parallel_requests, router.default_deployment, router.access_groups,
        router.router_budget_logger, router.leastbusy_logger, router.lowesttpm_logger,
        router.lowesttpm_logger_v2, router.lowestlatency_logger, router.lowestcost_logger,
    ):
        assert optional is None
    assert router.debug_level == "INFO"
    assert router.tag_filtering_match_any is True
    assert (router.tag_routing_prefix, router.routing_strategy) == ("", "simple-shuffle")
    assert router.client_ttl == AFFINITY_TTL
    assert router.retry_after == 0
    assert router.deployment_affinity_ttl_seconds == AFFINITY_TTL


def test_build_per_router_state() -> None:
    first, second = Router(), Router()
    for left, right in (
        (first.pattern_router, second.pattern_router),
        (first.team_pattern_routers, second.team_pattern_routers),
        (first.search_tools, second.search_tools), (first.guardrail_list, second.guardrail_list),
        (first.routing_plugins, second.routing_plugins), (first.cache, second.cache),
    ):
        assert left is not right
    first.total_calls["primary"] += 1
    first.fail_calls["primary"] += 1
    first.success_calls["backup"] += 1
    first.deployment_stats["primary"] = {"num_failures": 1}
    assert not second.total_calls
    assert not second.fail_calls
    assert not second.success_calls
    assert not second.deployment_stats


def test_build_shared_cache() -> None:
    Router()
    disabled = betterlite.cache
    Router(cache_responses=True)
    match betterlite.cache:
        case Cache(type=LiteLLMCacheType.LOCAL) if disabled is None:
            pass
        case object():
            pytest.fail("expected the local cache to be created when response caching is enabled")
    configured = Cache(namespace="existing")
    betterlite.cache = configured
    Router(cache_responses=True)
    assert betterlite.cache is configured


@pytest.mark.parametrize("configured", [23.5, DEFAULT_TIMEOUT])
def test_build_package_timeout(
    monkeypatch: pytest.MonkeyPatch, recorded: list[dict[str, JsonValue]], configured: float
) -> None:
    monkeypatch.delenv("REQUEST_TIMEOUT", raising=False)
    betterlite.request_timeout = configured
    betterlite.request_timeout_explicitly_set = configured == DEFAULT_TIMEOUT
    default = Router()
    explicit = Router(timeout=5)
    assert (default.timeout, default.request_timeout) == (configured, None)
    assert (explicit.timeout, explicit.request_timeout) == (5, configured)
    monkeypatch.setenv("REQUEST_TIMEOUT", "90")
    for timeout in (None, 5):
        with pytest.raises(ValueError, match=r"request_timeout.*REQUEST_TIMEOUT"):
            Router(timeout=timeout)
    inherited, separate = recorded
    assert inherited["timeout"] == configured
    assert separate["timeout"] == explicit.request_timeout
    assert "default_litellm_params" not in inherited
    assert separate["default_litellm_params"] == {"stream_timeout": configured}
    monkeypatch.setenv("REQUEST_TIMEOUT", str(configured))
    assert Router(timeout=5).request_timeout == configured
    assert recorded[-1] == {"timeout": 5, "default_litellm_params": {"stream_timeout": configured}}


@pytest.mark.parametrize(
    ("raw", "expected"), [(None, "6000.0 False"), ("6000", "6000.0 True"), ("23.5", "23.5 True")]
)
def test_build_timeout_import(
    monkeypatch: pytest.MonkeyPatch, raw: str | None, expected: str,
) -> None:
    if raw is None:
        monkeypatch.delenv("REQUEST_TIMEOUT", raising=False)
    else:
        monkeypatch.setenv("REQUEST_TIMEOUT", raw)
    probe = (
        "import betterlite as sdk\n"
        "print(sdk.request_timeout, sdk.request_timeout_explicitly_set)"
    )
    done = subprocess.run(
        [sys.executable, "-c", probe], capture_output=True, text=True, timeout=30, check=True,
    )
    assert done.stdout.strip() == expected


def test_build_timeouts(
    monkeypatch: pytest.MonkeyPatch, recorded: list[dict[str, JsonValue]],
) -> None:
    names = ("REQUEST_TIMEOUT", "DEFAULT_COOLDOWN_TIME_SECONDS", "ROUTER_MAX_FALLBACKS")
    for name in names:
        monkeypatch.delenv(name, raising=False)
    defaults = Router()
    assert (defaults.timeout, defaults.request_timeout) == (6000, None)
    assert (defaults.cooldown_time, defaults.max_fallbacks) == (5, 5)
    assert Router(timeout=12).request_timeout is None
    assert "timeout" not in recorded[0]
    assert recorded[1] == {"timeout": 12}
    for name in names:
        monkeypatch.setenv(name, "")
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
    assert "timeout" not in recorded[-2]


def test_build_direct_deadlines(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("REQUEST_TIMEOUT", str(DEADLINE))
    betterlite.request_timeout = DEFAULT_TIMEOUT
    betterlite.request_timeout_explicitly_set = False
    expected = (DEADLINE, DEADLINE, 10, 2)
    assert asyncio.run(stream_deadlines("chat")) == pytest.approx(expected, abs=1)


def test_build_package_deadlines(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("REQUEST_TIMEOUT", raising=False)
    betterlite.request_timeout = DEADLINE
    assert asyncio.run(stream_deadlines("generic")) == pytest.approx((7, DEADLINE), abs=1)


def test_build_explicit_settings() -> None:
    params: dict[str, JsonValue] = {"temperature": 0, "timeout": 8.0}
    router = Router(
        cache_responses=True, default_priority=1, default_litellm_params=params,
        context_window_fallbacks=[{"small": ["large"]}],
        content_policy_fallbacks=[{"first": ["second"]}],
        allowed_fails_policy=AllowedFailsPolicy(TimeoutErrorAllowedFails=1), disable_cooldowns=True,
    )
    params.clear()
    assert router.cache_responses is True
    assert router.default_priority == 1
    assert router.default_litellm_params == {
        "temperature": 0, "timeout": 8.0, "max_retries": 0, "metadata": {"caching_groups": None},
    }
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


@pytest.mark.parametrize(
    ("name", "construct"),
    [
        ("enable_weighted_failover", partial(Router, enable_weighted_failover=True)),
        ("tag_filtering_match_any", partial(Router, tag_filtering_match_any=False)),
        ("default_fallbacks", partial(Router, default_fallbacks=EMPTY_FALLBACKS)),
        ("redis_host", partial(Router, redis_host="cache")),
        ("model_group_alias", partial(Router, model_group_alias=MODEL_ALIASES)),
        (
            "router_general_settings",
            partial(Router, router_general_settings=RouterGeneralSettings(async_only_mode=True)),
        ),
        ("plugins", partial(Router, plugins=EMPTY_PLUGINS)),
        ("auto_router_capability_limit", partial(Router, auto_router_capability_limit=int)),
    ],
)
def test_settings_unsupported(name: str, construct: Callable[[], Router]) -> None:
    with pytest.raises(ValueError, match=name) as refused:
        construct()
    assert type(refused.value.__cause__).__name__ == NativeError.__name__


def test_settings_validation() -> None:
    with pytest.raises(ValueError, match="model_name") as invalid:
        Router([{"litellm_params": {"api_key": GOOD_KEY}}])
    assert GOOD_KEY not in str(invalid.value)
    with pytest.raises(ValueError, match="retry_policy"):
        Router(retry_policy={"UnknownRetries": 0})
    with pytest.raises(ValueError, match="exactly one key"):
        Router(fallbacks=[{"first": ["fallback"], "second": ["fallback"]}])
    with pytest.raises(ValueError, match="dictionary"):
        Router(content_policy_fallbacks=["invalid"])


def test_build_mock_defaults(provider: CompletionServer) -> None:
    mock = ContextWindowExceededError("too long", "gpt-4o", "openai")
    entry = deployment("chat", f"openai/{GOOD_MODEL}", provider.url, GOOD_KEY)
    router = Router([entry], num_retries=0, default_litellm_params={"mock_response": mock})
    assert router.default_litellm_params["mock_response"] is mock
    checks.check_stream_mock(entry)
    with pytest.raises(BadRequestError, match="too long"):
        asyncio.run(router.acompletion("chat", PROMPT))
    assert not provider.calls


def test_settings_deployment_mock() -> None:
    failure = ValueError("failed mock")
    params: router_types.LiteLLMParamsTypedDict = {"model": "openai/gpt-4o"}
    params["mock_response"] = failure
    item: router_types.DeploymentTypedDict = {"model_name": "demo", "litellm_params": params}
    with pytest.raises(ValueError, match="mock_response") as error:
        Router([item])
    assert error.value.__cause__ is failure
    mock = ModelResponse(model="gpt-4o")
    params["mock_response"] = mock
    text = settings_text(SIGNATURE, model_list=[item])
    expected = {"model": "openai/gpt-4o", "mock_response": mock.model_dump(exclude_none=True)}
    rows = JSON_OBJECT.validate_json(text)["model_list"]
    assert rows == [{"model_name": "demo", "litellm_params": expected}]


def test_settings_unknown_values() -> None:
    params: dict[str, CallValue] = {"model": "openai/gpt-4o"}
    with pytest.raises(ValueError, match="model_list"):
        Router([{"model_name": "demo", "litellm_params": params, "extra": object()}])
    for invalid in (httpx.Timeout(10), Answer):
        params["timeout"] = invalid
        with pytest.raises(ValueError, match="timeout"):
            Router([{"model_name": "demo", "litellm_params": params}])
    with pytest.raises(ValueError, match="unsupported"):
        Router(default_litellm_params={"unsupported": object()})
    with pytest.raises(ValueError, match="timeout"):
        Router(default_litellm_params={"timeout": Answer})


def test_settings_call_defaults(recorded: list[dict[str, JsonValue]]) -> None:
    mock = ModelResponse(model="gpt-4o")
    Router(default_litellm_params={
        "mock_response": mock, "timeout": httpx.Timeout(8, connect=1),
        "request_timeout": "12.5", "response_format": None,
    })
    (settings,) = recorded
    assert settings["default_litellm_params"] == {
        "mock_response": mock.model_dump(exclude_none=True),
        "timeout": {"connect": 1, "read": 8, "write": 8, "pool": 8},
        "request_timeout": 12.5, "response_format": None,
    }


def test_build_response_format(recorded: list[dict[str, JsonValue]]) -> None:
    options: dict[str, CallValue] = {"response_format": Answer, "logit_bias": {12: -3}}
    params: dict[str, CallValue] = {"model": "openai/gpt-4o", **options}
    model: dict[str, CallValue] = {"model_name": "structured", "litellm_params": params}
    with discarding(REFERENCE.Router([deepcopy(model)])) as reference:
        expected_id = reference.model_list[0]["model_info"]["id"]
    router = Router([model], default_litellm_params=options)
    (settings,) = recorded
    expected: dict[str, JsonValue] = {
        "response_format": response_format_value(Answer), "logit_bias": {"12": -3},
    }
    assert settings["default_litellm_params"] == expected
    assert settings["model_list"] == [{
        "model_name": "structured", "litellm_params": {"model": "openai/gpt-4o", **expected},
    }]
    assert settings["generated_ids"] == [expected_id]
    assert router.model_list[0]["model_info"]["id"] == expected_id
    assert params["response_format"] is Answer
    assert params["logit_bias"] == {12: -3}
    assert router.default_litellm_params["response_format"] is Answer
    assert router.default_litellm_params["logit_bias"] is not options["logit_bias"]


def test_build_access_windows(recorded: list[dict[str, JsonValue]]) -> None:
    fields: dict[str, dt.time | str | tuple[str, ...]] = {
        "start": dt.time(9), "end": dt.time(17, 30), "team_ids": ("trial",), "timezone": "UTC",
    }
    window = router_types.ModelAccessWindow.model_validate(fields)
    updated = dt.datetime(2025, 6, 1, tzinfo=dt.UTC)
    entry: dict[str, CallValue] = {
        "model_name": "team", "litellm_params": {"model": "openai/gpt-4o"},
        "model_info": {"updated_at": updated, "access_windows": (window,)},
    }
    router = Router([entry])
    (settings,) = recorded
    expected: dict[str, JsonValue] = {
        "updated_at": "2025-06-01T00:00:00Z",
        "access_windows": [{
            "start": "09:00:00", "end": "17:30:00", "timezone": "UTC", "team_ids": ["trial"],
        }],
    }
    normalized: dict[str, CallValue] = {**entry, "model_info": expected}
    assert settings["model_list"] == [JSON_OBJECT.validate_python(normalized)]
    info = router.model_list[0]["model_info"]
    assert info["id"]
    assert info["access_windows"] == expected["access_windows"]
    assert info["updated_at"] == expected["updated_at"]


def check_deployment_prices(
    before: dict[str, JsonValue], per_second: int, *, zero_custom: bool,
) -> None:
    for key, price in (("custom", 0.007), ("other-price", 0.003)):
        entry = JSON_OBJECT.validate_python(betterlite.model_cost[key])
        assert entry == REFERENCE_COST.model_cost[key]
        rates = entry["input_cost_per_token"], entry["cost_per_second"]
        if zero_custom and key == "custom":
            assert rates == (0, 0)
            assert entry["tiered_pricing"] == []
            assert "input_cost_per_token_priority" not in entry
        else:
            assert rates == (price, per_second)
            assert entry["cache_read_input_token_cost"] == before["cache_read_input_token_cost"]


def check_backend_price(before: dict[str, JsonValue]) -> None:
    shared = JSON_OBJECT.validate_python(betterlite.model_cost["gpt-4o"])
    theirs = JSON_OBJECT.validate_python(REFERENCE_COST.model_cost["gpt-4o"])
    assert shared["input_cost_per_token"] == before["input_cost_per_token"]
    assert shared["input_cost_per_token"] == theirs["input_cost_per_token"]
    assert shared["mode"] == theirs["mode"] == "responses"
    assert {"tenant", "id"}.isdisjoint(shared)


@pytest.mark.parametrize(("enabled", "database"), [(False, False), (True, False), (True, True)])
def test_build_pricing(monkeypatch: pytest.MonkeyPatch, *, enabled: bool, database: bool) -> None:
    monkeypatch.setenv("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", str(enabled))
    per_second = 3
    entries = checks.pricing_rows(per_second, database=database)
    before = JSON_OBJECT.validate_python(betterlite.model_cost["gpt-4o"])
    with discarding(REFERENCE.Router(entries)) as reference:
        router = Router(entries)
        assert router.model_list[0]["litellm_params"] == reference.model_list[0]["litellm_params"]
        check_deployment_prices(before, per_second, zero_custom=enabled and not database)
        check_backend_price(before)


def test_build_registration() -> None:
    sets: ReferenceSets = importlib.import_module("litellm")
    backend, alias, key = "openai/responses/tenant-llm", "openai/tenant-llm", "deployment-tenant"
    ours, theirs = betterlite.open_ai_chat_completion_models, sets.open_ai_chat_completion_models
    for costs in (betterlite.model_cost, REFERENCE_COST.model_cost):
        costs[backend] = {"mode": "responses", "litellm_provider": "openai"}
        costs[alias] = {"mode": "chat", "litellm_provider": "openai"}
    table = "search_context_cost_per_query"
    rates: dict[str, JsonValue] = {"search_context_size_low": 1, "search_context_size_high": 2}
    try:
        for size, rate in rates.items():
            entry: dict[str, JsonValue] = {
                "model_name": "tenant", "litellm_params": {"model": backend, table: {size: rate}},
                "model_info": {"id": key, "litellm_provider": "openai"},
            }
            Router([entry])
            REFERENCE.Router([entry]).discard()
        assert {backend, alias, key} <= ours.intersection(theirs)
        for catalog in (betterlite.model_cost, REFERENCE_COST.model_cost):
            assert JSON_OBJECT.validate_python(catalog[key])[table] == rates
            assert JSON_OBJECT.validate_python(catalog[alias])["mode"] == "responses"
    finally:
        for models in (ours, theirs):
            models.difference_update((backend, alias, key))


def test_build_rate_inheritance() -> None:
    before = JSON_OBJECT.validate_python(betterlite.model_cost["gpt-4o"])
    Router([
        {
            "model_name": "metered", "litellm_params": {"model": "gpt-4o"},
            "model_info": {"id": "tiered", "tiered_pricing": [{"input_cost_per_token": 0.01}]},
        },
        {
            "model_name": "night", "litellm_params": {"model": "gpt-4o"},
            "model_info": {"id": "discount", "off_peak_pricing": {"window": "night"}},
        },
    ])
    tiers = JSON_OBJECT.validate_python(betterlite.model_cost["tiered"])
    discount = JSON_OBJECT.validate_python(betterlite.model_cost["discount"])
    assert tiers["output_cost_per_token"] == before["output_cost_per_token"]
    assert "input_cost_per_token_priority" not in tiers
    assert discount["input_cost_per_token"] == before["input_cost_per_token"]
    shared = JSON_OBJECT.validate_python(betterlite.model_cost["gpt-4o"])
    assert shared.get("off_peak_pricing") is None


@pytest.mark.parametrize("key", ["priced-organizations", None])
def test_build_priced_orgs(key: str | None) -> None:
    entry: dict[str, JsonValue] = {
        "model_name": "priced",
        "litellm_params": {
            "model": GOOD_MODEL, "organization": ["x", "y"], "input_cost_per_token": 0.007,
        },
        "model_info": {"id": key},
    }
    with discarding(REFERENCE.Router([entry])) as reference:
        router = Router([entry])
        first, second = router.model_list
        assert "cache_read_input_token_cost" not in first["model_info"]
        assert second["model_info"]["cache_read_input_token_cost"] is not None
        assert second["model_info"]["input_cost_per_token_priority"] is not None
        for actual, expected in zip(router.model_list, reference.model_list, strict=True):
            expected["model_info"]["id"] = key if key is not None else actual["model_info"]["id"]
        assert router.model_list == reference.model_list


def test_build_openrouter() -> None:
    sets: ReferenceSets = importlib.import_module("litellm")
    backend, stripped = "openrouter/tenant/llm-test", "tenant/llm-test"
    entry: dict[str, JsonValue] = {
        "model_name": "tenant", "litellm_params": {"model": backend},
        "model_info": {"id": "openrouter/tenant/replica-test", "litellm_provider": "openrouter"},
    }
    try:
        with discarding(REFERENCE.Router([entry])):
            Router([entry])
            assert stripped in betterlite.openrouter_models & sets.openrouter_models
    finally:
        for models in (betterlite.openrouter_models, sets.openrouter_models):
            models.difference_update((backend, stripped, "tenant/replica-test"))


def test_settings_models() -> None:
    assert normalize_strategy(None) is None
    assert normalize_strategy("simple-shuffle") == "simple-shuffle"
    assert normalize_strategy(router_types.RoutingStrategy.COST_BASED) == "cost-based-routing"
    text = settings_text(
        SIGNATURE,
        retry_policy=router_types.RetryPolicy(DefaultRetries=0),
        allowed_fails_policy=AllowedFailsPolicy(TimeoutErrorAllowedFails=1),
        alerting_config=AlertingConfig(webhook_url="https://example.org", alerting_threshold=None),
        routing_strategy=router_types.RoutingStrategy.LEAST_BUSY,
    )
    assert JSON_OBJECT.validate_json(text) == {
        "retry_policy": {"DefaultRetries": 0},
        "allowed_fails_policy": {"TimeoutErrorAllowedFails": 1},
        "alerting_config": {"webhook_url": "https://example.org"},
        "routing_strategy": "least-busy",
    }
    with pytest.raises(ValueError, match="least-busy"):
        Router(routing_strategy=router_types.RoutingStrategy.LEAST_BUSY)
    with pytest.raises(ValueError, match="unknown-strategy"):
        Router(routing_strategy="unknown-strategy")


@pytest.mark.parametrize(
    ("allowed_fails", "num_retries", "expected"),
    [
        (None, None, (GLOBAL_FAILS, 0)), (1, None, (1, 0)),
        (None, RETRIES, (GLOBAL_FAILS, RETRIES)), (1, RETRIES, (1, RETRIES)),
    ],
)
def test_settings_globals(
    allowed_fails: int | None, num_retries: int | None, expected: tuple[int, int],
    recorded: list[dict[str, JsonValue]],
) -> None:
    betterlite.allowed_fails = GLOBAL_FAILS
    betterlite.num_retries = 0
    betterlite.suppress_debug_info = False
    router = Router(allowed_fails=allowed_fails, num_retries=num_retries)
    assert betterlite.suppress_debug_info
    assert (router.allowed_fails, router.num_retries) == expected
    (settings,) = recorded
    assert settings["num_retries"] == expected[1]
    assert settings["litellm_allowed_fails"] == GLOBAL_FAILS
    assert settings.get("allowed_fails") == allowed_fails


def test_build_global_fallbacks(recorded: list[dict[str, JsonValue]]) -> None:
    betterlite.fallbacks = [{"primary": ["backup"]}]
    betterlite.context_window_fallbacks = [{"small": ["large"]}]
    betterlite.content_policy_fallbacks = [{"first": ["second"]}]
    betterlite.default_fallbacks = ["last"]
    router = Router()
    inherited = recorded[0]
    assert inherited["fallbacks"] == router.fallbacks == [{"primary": ["backup"]}, {"*": ["last"]}]
    assert router.context_window_fallbacks == betterlite.context_window_fallbacks
    assert router.content_policy_fallbacks == betterlite.content_policy_fallbacks
    assert betterlite.fallbacks == [{"primary": ["backup"]}]
    betterlite.default_fallbacks = None
    explicit = Router(fallbacks=[], context_window_fallbacks=[], content_policy_fallbacks=[])
    assert explicit.fallbacks == explicit.context_window_fallbacks == []
    assert explicit.content_policy_fallbacks == []
    assert inherited["context_window_fallbacks"] == router.context_window_fallbacks
    assert inherited["content_policy_fallbacks"] == router.content_policy_fallbacks
    assert recorded[1] == {}


class RecordingRouter(Router):
    events: list[str]

    @override
    def apply_default_settings(self) -> None:
        assert self.retry_policy == router_types.RetryPolicy(DefaultRetries=1)
        assert self.native_endpoints.__class__ is NativeRouterEndpoints
        assert self.model_names == set()
        self.events = ["initialized"]
        super().apply_default_settings()

    @override
    def flush_cache(self) -> None:
        assert self.retry_policy is None
        self.events.append("flushed")
        super().flush_cache()


def test_methods_lifecycle() -> None:
    router = RecordingRouter(retry_policy={"DefaultRetries": 1})
    expected = router_types.RetryPolicy(DefaultRetries=1)
    router.discard()
    assert (router.retry_policy, router.events) == (expected, ["initialized"])
    router.reset()
    assert (router.retry_policy, router.events) == (None, ["initialized", "flushed"])


def test_methods_flush() -> None:
    other = Router(retry_policy=router_types.RetryPolicy(DefaultRetries=0))
    other.flush_cache()
    assert other.retry_policy == router_types.RetryPolicy(DefaultRetries=0)


@pytest.mark.parametrize(
    ("key", "masked", "redact"),
    [
        (None, None, False), ("", "**********", False), ("a", "a**********", False),
        ("abcd", "ab**********", False), (GOOD_KEY, "sk**********", True),
    ],
)
def test_methods_mask(key: str | None, masked: str | None, *, redact: bool) -> None:
    betterlite.redact_user_api_key_info = redact
    params: router_types.LiteLLMParamsTypedDict = {"model": "openai/gpt-4o"}
    if key is not None:
        params["api_key"], params["aws_secret_access_key"] = key, GOOD_KEY
    item: router_types.DeploymentTypedDict = {
        "model_name": "primary", "litellm_params": params, "model_info": {"id": "test"},
    }
    expected = params.copy()
    if masked is not None:
        expected["api_key"] = masked
    printed = Router().print_deployment(item)
    assert printed["litellm_params"] == expected
    assert params.get("api_key") == key
    assert printed["litellm_params"] is not params
    assert printed.get("model_info") is not item.get("model_info")
