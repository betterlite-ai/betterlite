import asyncio
import importlib
import inspect
import logging
from collections.abc import Generator, Iterator, Mapping
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager, nullcontext
from copy import deepcopy
from http import HTTPStatus
from threading import Event, get_ident
from types import FunctionType
from typing import Final, Protocol, TypeAlias, TypeVar

import pytest
import test_native_router_cooldown as cooldown
from batch_server import parameter_rows
from completion_server import GOOD_KEY, GOOD_MODEL, CompletionRequest, CompletionServer
from fastapi.encoders import jsonable_encoder
from litellm.types.router import RouterRateLimitError as ReferenceLimitError
from litellm.types.router import RoutingStrategy as ReferenceStrategy
from opentelemetry.trace import INVALID_SPAN_CONTEXT, NonRecordingSpan
from pydantic import BaseModel, JsonValue
from test_model_info import REFERENCE_COST
from test_router_calls import reply
from typing_extensions import override

import betterlite
from betterlite import Router
from betterlite._completion.arguments import JSON, JSON_OBJECT
from betterlite._native import NativeRouterCatalog
from betterlite.exceptions import BadRequestError, ServiceUnavailableError
from betterlite.types import router as catalog
from betterlite.types.router import Deployment, RetryPolicy, RouterRateLimitError, RoutingGroup

AuthBucket: TypeAlias = Mapping[str, BaseModel | JsonValue | NonRecordingSpan]
RequestValue: TypeAlias = JsonValue | AuthBucket | Mapping[str, AuthBucket] | NonRecordingSpan
Request: TypeAlias = Mapping[str, RequestValue]
T_co = TypeVar("T_co", covariant=True)
PREFIXED: Final = {"enable_tag_filtering": True, "tag_routing_prefix": "route:"}
DEEP: Final[dict[str, JsonValue]] = {"metadata": {"tags": ["deep"]}, "enable_tag_filtering": True}
provider = cooldown.provider
METHODS: Final = (
    "set_model_list", "add_deployment", "upsert_deployment", "delete_deployment",
    "get_deployment", "get_model_info", "get_model_group_info", "get_model_ids", "has_model_id",
    "get_model_names", "get_model_list", "get_model_access_groups", "get_settings",
    "update_settings", "get_available_deployment", "async_get_available_deployment",
    "set_custom_routing_strategy",
)
RANKED_ROWS: Final[list[dict[str, JsonValue]]] = [
    {
        "model_name": "pool", "model_info": {"id": tier, "type": tier},
        "litellm_params": {"model": "openai/gpt-4o", "tags": [tier], "order": order},
    }
    for order, tier in enumerate(("cloud-smart", "deep"), 1)
]
MINI: Final = "openai/gpt-4o-mini"
GPT: Final = "openai/gpt-4o"
PARAMS: Final[dict[str, JsonValue]] = {"model": GPT, "api_key": GOOD_KEY}
POOL: Final = RoutingGroup(group_name="pool", models=["red"], routing_strategy="simple-shuffle")
PRIORITY: Final = RoutingGroup(
    group_name="pool", models=["red"], routing_strategy="priority", model_priorities={"red": 1},
)
SHUFFLE: Final[list[JsonValue]] = [POOL.model_dump(exclude_none=True)]
LAR1: Final[list[JsonValue]] = [{**POOL.model_dump(exclude_none=True), "routing_strategy": "lar1"}]
EXCLUDED: Final[dict[str, JsonValue]] = {"_excluded_deployment_ids": ["red-1"]}
LATENCY: Final = "latency-based-routing"
USAGE: Final = "usage-based-routing"
LEGACY: Final = [USAGE, "provider-budget-routing"]
REFERENCE_LIMIT: Final[type[ReferenceLimitError]] = ReferenceLimitError


def deployment(name: str, key: str, info: dict[str, JsonValue], **params: JsonValue) -> Deployment:
    return Deployment(
        model_name=name, model_info={"id": key, **info},
        litellm_params={"model": GPT, **params},
    )


class Dumpable(Protocol):
    def __init__(self, **fields: JsonValue) -> None: ...
    def model_dump(self) -> dict[str, JsonValue]: ...

class Probe(Router):
    unrelated: bool

class Peer(Protocol):
    timeout: float | None
    cooldown_time: float
    routing_strategy: str | ReferenceStrategy
    fallbacks: list[JsonValue] | None
    context_window_fallbacks: list[JsonValue] | None
    optional_callbacks: list[BaseModel] | None
    max_retries: int | None
    model_names: set[str]
    model_list: list[catalog.CatalogRow]
    model_group_alias: dict[str, str]
    model_group_retry_policy: dict[str, Dumpable]
    routing_strategy_args: dict[str, JsonValue] | None
    enable_tag_filtering: bool
    enable_weighted_failover: bool
    tag_routing_prefix: str

    def __init__(self, model_list: list[dict[str, JsonValue]]) -> None: ...
    def reset(self) -> None: ...
    def discard(self) -> None: ...
    def get_model_names(self, team_id: str | None = None) -> list[str]: ...
    def get_model_ids(self, model_name: str | None = None, **options: bool) -> list[str]: ...
    def has_model_id(self, candidate_id: str) -> bool: ...
    def get_model_list(
        self, model_name: str | None = None, team_id: str | None = None,
    ) -> list[dict[str, JsonValue]]: ...
    def get_model_info(self, key: str) -> dict[str, JsonValue] | None: ...
    def get_deployment(self, model_id: str) -> Dumpable | None: ...
    def get_model_group_info(self, model_group: str) -> Dumpable | None: ...
    def get_model_access_groups(self, **filters: str) -> dict[str, list[str]]: ...
    def set_model_list(self, model_list: list[dict[str, JsonValue]]) -> None: ...
    def add_deployment(self, deployment: Dumpable) -> Dumpable | None: ...
    def upsert_deployment(self, deployment: Dumpable) -> Dumpable | None: ...
    def delete_deployment(self, key: str) -> dict[str, JsonValue] | None: ...
    def get_settings(self) -> dict[str, JsonValue | Dumpable]: ...
    def update_settings(
        self, **settings: JsonValue | Dumpable | ReferenceStrategy | list[Dumpable]
        | Mapping[str, JsonValue | Dumpable],
    ) -> None: ...
    def get_available_deployment(self, model: str,
                                 **kwargs: JsonValue | Request) -> catalog.CatalogRow: ...
    async def async_get_available_deployment(
        self, model: str, request_kwargs: Request, **options: JsonValue,
    ) -> catalog.CatalogRow: ...


class Module(Protocol[T_co]):
    def __getattr__(self, name: str) -> type[T_co]: ...


REFERENCE: Final[Module[Peer]] = importlib.import_module("litellm")
MODELS: Final[Module[Dumpable]] = importlib.import_module("litellm.types.router")
PROXY_TYPES: Final[Module[BaseModel]] = importlib.import_module("litellm.proxy._types")

@pytest.fixture(autouse=False)
def routers() -> Iterator[tuple[Probe, Peer]]:
    red: dict[str, JsonValue] = {"id": "red-1", "access_groups": ["staff", "free"]}
    blue: dict[str, JsonValue] = {"id": "blue-1", "access_groups": ["staff"]}
    team: JsonValue = {"id": "blue-2", "team_id": "team", "team_public_model_name": "public"}
    entries: list[dict[str, JsonValue]] = [
        {"model_name": "red", "litellm_params": PARAMS.copy(), "model_info": red},
        {"model_name": "blue", "litellm_params": {**PARAMS, "model": MINI}, "model_info": blue},
        {"model_name": "blue", "litellm_params": PARAMS.copy(), "model_info": team},
    ]
    prices = deepcopy(REFERENCE_COST.model_cost)
    reference = REFERENCE.Router(deepcopy(entries))
    try:
        yield Probe(entries), reference
    finally:
        reference.discard()
        REFERENCE_COST.model_cost.clear()
        REFERENCE_COST.model_cost.update(prices)


@pytest.mark.parametrize("name", METHODS)
def test_signature(name: str) -> None:
    ours: dict[str, FunctionType] = dict(inspect.getmembers(Router, inspect.isfunction))
    theirs: dict[str, FunctionType] = dict(inspect.getmembers(REFERENCE.Router, inspect.isfunction))
    assert parameter_rows(inspect.signature(ours[name])) == parameter_rows(
        inspect.signature(theirs[name])
    )
    assert inspect.iscoroutinefunction(ours[name]) == inspect.iscoroutinefunction(theirs[name])


def test_read_lists(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    compare_catalog(router, reference)
    assert router.get_model_names(team_id="team") == reference.get_model_names("team")
    assert router.get_model_ids("blue") == reference.get_model_ids("blue")
    ids = router.get_model_ids(exclude_team_models=True)
    assert ids == reference.get_model_ids(exclude_team_models=True)
    assert router.get_model_ids("blue", exclude_team_models=True) == ["blue-1"]
    assert router.get_model_list("blue") == reference.get_model_list("blue")
    assert router.get_model_list("public", "team") == reference.get_model_list("public", "team")
    assert router.get_model_list("missing") == []


def test_read_lookup(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    assert router.has_model_id(candidate_id="red-1") == reference.has_model_id("red-1")
    assert router.get_model_info(id="red-1") == reference.get_model_info("red-1")
    row, other = router.get_deployment("blue-2"), reference.get_deployment("blue-2")
    assert row is not None
    assert other is not None
    assert row.__class__ is Deployment
    assert row.model_dump() == other.model_dump()
    group, expected = router.get_model_group_info("red"), reference.get_model_group_info("red")
    assert group is not None
    assert expected is not None
    assert group.__class__ is catalog.ModelGroupInfo
    assert group.model_dump() == expected.model_dump()
    assert not router.has_model_id("red")
    assert router.get_deployment("missing") is None
    assert router.get_model_info("missing") is None
    assert router.get_model_group_info("missing") is None


def test_read_access_groups(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    assert router.get_model_access_groups("red", "staff") == reference.get_model_access_groups(
        model_name="red", model_access_group="staff"
    )
    assert router.get_model_access_groups(model_access_group="free") == {"free": ["red"]}


class WaitingProvider(CompletionServer):
    def __init__(self) -> None:
        self.started = Event()
        self.release = Event()
        super().__init__()

    @override
    def record(self, path: str, headers: dict[str, str], body: CompletionRequest) -> None:
        super().record(path, headers, body)
        self.started.set()
        self.release.wait(timeout=10)


def test_read_during_completion() -> None:
    with WaitingProvider() as server, ThreadPoolExecutor(max_workers=1) as pool:
        params: dict[str, JsonValue] = {
            "model": f"openai/{GOOD_MODEL}", "api_base": server.url, "api_key": GOOD_KEY,
        }
        router = Router([{"model_name": "red", "litellm_params": params}])
        messages: list[dict[str, JsonValue]] = [{"role": "user", "content": "hi"}]
        future = pool.submit(router.completion, "red", messages)
        try:
            assert server.started.wait(timeout=10)
            assert router.get_model_names() == ["red"]
        finally:
            server.release.set()
        assert reply(future.result()).model == GOOD_MODEL


def compare_catalog(router: Router, reference: Peer) -> None:
    assert router.model_list == reference.model_list
    assert router.model_names == reference.model_names
    assert router.get_model_list() == reference.get_model_list()
    assert router.get_model_names() == reference.get_model_names()
    assert router.get_model_ids() == reference.get_model_ids()
    assert router.get_model_access_groups() == reference.get_model_access_groups()


def test_write_deployments(routers: tuple[Router, Peer], provider: CompletionServer) -> None:
    router, reference = routers
    params = {"model": f"openai/{GOOD_MODEL}", "api_base": provider.url, "api_key": GOOD_KEY}
    new = deployment("green", "live", {"access_groups": ["x"]}, **params)
    peer = MODELS.Deployment(**new.model_dump(exclude_none=True))
    added, expected = router.add_deployment(new), reference.add_deployment(peer)
    assert added is not None
    assert expected is not None
    assert added.model_dump() == expected.model_dump()
    assert router.add_deployment(new) is reference.add_deployment(peer) is None
    assert router.upsert_deployment(new) is reference.upsert_deployment(peer) is None
    compare_catalog(router, reference)
    answer = asyncio.run(router.acompletion("green", [{"role": "user", "content": "hi"}]))
    assert reply(answer).model == GOOD_MODEL
    assert [call["body"].get("model") for call in provider.calls] == [GOOD_MODEL]
    new.model_name = "moved"
    updated = router.upsert_deployment(new)
    changed = reference.upsert_deployment(MODELS.Deployment(**new.model_dump(exclude_none=True)))
    assert updated is not None
    assert changed is not None
    assert updated.model_dump() == changed.model_dump()
    compare_catalog(router, reference)
    removed = router.delete_deployment(id="live")
    assert removed is not None
    assert removed.model_dump(exclude_none=True) == reference.delete_deployment("live")
    assert (router.delete_deployment("live"), reference.delete_deployment("live")) == (None, None)
    compare_catalog(router, reference)


def test_write_replace(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    rows: list[dict[str, JsonValue]] = [{"model_name": "new", "litellm_params": PARAMS.copy()}]
    router.set_model_list(rows)
    reference.set_model_list(rows)
    compare_catalog(router, reference)
    assert not router.has_model_id("red-1")
    router.set_model_list([])
    reference.set_model_list([])
    compare_catalog(router, reference)


def compare_settings(router: Router, reference: Peer) -> None:
    actual: dict[str, JsonValue] = jsonable_encoder(router.get_settings())
    expected: dict[str, JsonValue] = jsonable_encoder(reference.get_settings())
    assert actual == expected


def test_settings(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    compare_settings(router, reference)
    policy: dict[str, JsonValue] = {"RateLimitErrorRetries": 2}
    router.update_settings(num_retries="3", timeout=30.5, retry_policy=policy)
    reference.update_settings(num_retries="3", timeout=30.5, retry_policy=policy)
    compare_settings(router, reference)
    assert router.get_settings()["retry_policy"] == RetryPolicy(RateLimitErrorRetries=2)
    assert router.retry_policy == router.get_settings()["retry_policy"]
    assert (router.timeout, router.num_retries) == (30, 3)
    router.update_settings(
        retry_policy=RetryPolicy(DefaultRetries=1), fallbacks=[{"blue": ["red"]}],
        context_window_fallbacks=[{"red": ["blue"]}],
    )
    reference.update_settings(retry_policy=MODELS.RetryPolicy(DefaultRetries=1),
                              fallbacks=router.fallbacks,
                              context_window_fallbacks=router.context_window_fallbacks)
    compare_settings(router, reference)
    assert router.retry_policy == RetryPolicy(DefaultRetries=1)
    assert router.fallbacks == [{"blue": ["red"]}]
    assert router.context_window_fallbacks == [{"red": ["blue"]}]
    router.update_settings(retry_policy=None)
    reference.update_settings(retry_policy=None)
    compare_settings(router, reference)
    assert router.retry_policy is None

def test_settings_numeric(routers: tuple[Probe, Peer]) -> None:
    router, reference = routers
    maximum = 5
    assert "max_retries" not in router.get_settings()
    changes: dict[str, JsonValue] = {
        "retry_after": "2", "cooldown_time": 12.8, "allowed_fails": "4",
        "max_retries": maximum, "unrelated": True,
    }
    router.update_settings(**changes)
    reference.update_settings(**changes)
    compare_settings(router, reference)
    assert (router.retry_after, router.cooldown_time, router.allowed_fails) == (2, 12, 4)
    assert "unrelated" not in router.get_settings()
    with pytest.raises(AttributeError):
        _ = router.unrelated
    router.delete_deployment("red-1")
    assert router.max_retries == reference.max_retries == maximum
    assert router.get_settings()["max_retries"] == maximum
    for target in routers:
        target.update_settings(max_retries=None)
        assert target.get_settings()["max_retries"] is target.max_retries is None
    compare_settings(router, reference)


class EarlyReader(Router):
    @override
    def apply_default_settings(self) -> None:
        self.reader = NativeRouterCatalog(self._native_router)
        self.early = JSON_OBJECT.validate_json(self.reader.get_settings())
        self.writes: list[JsonValue] = []
        self._publish = self.record

    def record(self, pairs: str) -> str:
        self.writes.append(JSON.validate_json(pairs))
        return self.reader.update_settings(pairs)


@contextmanager
def router_defaults(limit: int) -> Generator[None, None, None]:
    saved = betterlite.allowed_fails, betterlite.request_timeout
    try:
        betterlite.allowed_fails, betterlite.request_timeout = limit, 23.5
        yield
    finally:
        betterlite.allowed_fails, betterlite.request_timeout = saved


def test_settings_early_reader(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("DEFAULT_COOLDOWN_TIME_SECONDS", "42")
    monkeypatch.delenv("REQUEST_TIMEOUT", raising=False)
    with router_defaults(11):
        router = EarlyReader(
            timeout=5, fallbacks=[{"*": ["red"]}], retry_policy=RetryPolicy(DefaultRetries=2),
        )
    early = router.early
    assert (early["allowed_fails"], early["timeout"], early["cooldown_time"]) == (11, 5, 42)
    settings = router.get_settings()
    assert settings["fallbacks"] == [{"*": ["red"]}]
    assert settings["retry_policy"] == RetryPolicy(DefaultRetries=2)
    router.update_settings(num_retries=7)
    assert (router.timeout, router.allowed_fails) == (5, 11)
    assert router.retry_policy == settings["retry_policy"]
    assert router.fallbacks == settings["fallbacks"]
    assert (router.num_retries, router.cooldown_time) == (7, 42)
    assert router.get_settings() == {**settings, "num_retries": 7}
    assert JSON_OBJECT.validate_json(router.reader.get_settings()) == {**early, "num_retries": 7}


def test_settings_order(routers: tuple[Router, Peer]) -> None:
    router, _ = routers
    with pytest.raises(ValueError, match="timeout"):
        router.update_settings(num_retries=0, timeout="bad", retry_after=1)
    assert router.num_retries == 0
    assert router.get_settings()["retry_after"] == 0
    with pytest.raises(ValueError, match="retry_policy"):
        router.update_settings(retry_policy={"RateLimitErrorRetries": "bad"})
    router.tag_routing_prefix = "route:"
    with pytest.raises(ValueError, match="tag_routing_prefix"):
        router.update_settings(tag_routing_prefix=7)
    router.update_settings(timeout=5)
    assert router.tag_routing_prefix == router.get_settings()["tag_routing_prefix"] == "route:"


def test_settings_groups(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    router.update_settings(routing_groups=SHUFFLE, model_group_alias={"alias": "red"})
    reference.update_settings(routing_groups=SHUFFLE, model_group_alias={"alias": "red"})
    compare_catalog(router, reference)
    assert router.get_available_deployment("pool")["model_info"]["id"] == "red-1"
    assert router.get_available_deployment("alias")["model_info"]["id"] == "red-1"
    router.update_settings(routing_strategy=catalog.RoutingStrategy.LATENCY_BASED)
    reference.update_settings(routing_strategy="latency-based-routing")
    assert router.routing_strategy == "latency-based-routing"
    compare_settings(router, reference)


def test_select(routers: tuple[Router, Peer]) -> None:
    router, _ = routers
    direct = router.get_available_deployment("red", input="hello")
    assert (direct["model_name"], direct["model_info"]["id"]) == ("red", "red-1")
    result = asyncio.run(router.async_get_available_deployment(
        "blue", {"_router_weights": {"blue": {"blue-2": 1}}},
        messages=[{"role": "user", "content": "hi"}],
    ))
    assert (result["model_name"], result["model_info"]["id"]) == ("blue", "blue-1")
    router.add_deployment(deployment(MINI, "shadow", {}))
    assert router.get_available_deployment(MINI)["model_info"]["id"] == "shadow"
    chosen = router.get_available_deployment(MINI, specific_deployment=True, request_kwargs={})
    assert chosen["model_info"]["id"] == "blue-1"


def test_select_custom(routers: tuple[Router, Peer]) -> None:
    router, _ = routers
    with pytest.raises(NotImplementedError) as error:
        router.set_custom_routing_strategy(catalog.CustomRoutingStrategyBase())
    assert str(error.value) == (
        "set_custom_routing_strategy is not supported by betterlite: "
        "custom routing strategies written in Python cannot run inside the native router"
    )


def test_read_proxy_helpers() -> None:
    helpers = {
        "get_model_group_usage", "arefresh_model_info", "get_deployment_credentials",
        "async_get_fully_unhealthy_model_names", "validate_fallbacks",
    }
    assert helpers.isdisjoint(dir(Router))


@pytest.fixture(autouse=False)
def reserved() -> Deployment:
    windows: list[JsonValue] = [
        {"start": "00:00", "end": "12:00", "timezone": "UTC", "team_ids": ["team"]},
        {"start": "12:00", "end": "00:00", "timezone": "UTC", "team_ids": ["team"]},
    ]
    info: dict[str, JsonValue] = {"created_at": "2026-01-02T03:04:05Z", "access_windows": windows}
    return deployment("private", "private-1", info)


def test_write_timestamps(routers: tuple[Router, Peer], reserved: Deployment) -> None:
    router, _ = routers
    added = router.add_deployment(reserved)
    assert added is not None
    assert added.model_info.created_at == reserved.model_info.created_at
    assert added.model_info.access_windows == reserved.model_info.access_windows
    reserved.model_name = "rescheduled"
    updated = router.upsert_deployment(reserved)
    assert updated is not None
    assert updated.model_info.created_at == reserved.model_info.created_at
    assert updated.model_info.access_windows == reserved.model_info.access_windows


def test_settings_defaults(monkeypatch: pytest.MonkeyPatch) -> None:
    cooldown_seconds, fails = 17, 8
    monkeypatch.setenv("DEFAULT_COOLDOWN_TIME_SECONDS", str(cooldown_seconds))
    monkeypatch.delenv("REQUEST_TIMEOUT", raising=False)
    with router_defaults(fails):
        router = Router()
    assert router.get_settings()["allowed_fails"] == router.allowed_fails == fails
    assert router.get_settings()["cooldown_time"] == router.cooldown_time == cooldown_seconds
    router.set_model_list([])
    assert (router.allowed_fails, router.cooldown_time) == (fails, cooldown_seconds)


def test_settings_group_validation(routers: tuple[Router, Peer]) -> None:
    router, _ = routers
    router.update_settings(routing_groups=[POOL])
    before = router.get_settings()["routing_groups"]
    invalid = RoutingGroup(
        group_name="bad", models=["blue"], routing_strategy=LATENCY,
        routing_strategy_args={"ttft_percentile": 1.5},
    )
    with pytest.raises(ValueError, match="ttft_percentile"):
        router.update_settings(routing_groups=[invalid])
    assert router.get_settings()["routing_groups"] == before
    assert_selection(router, "pool", {}, "red-1")


def test_write_shadowing(routers: tuple[Router, Peer]) -> None:
    router, _ = routers
    router.update_settings(routing_groups=[POOL])
    router.add_deployment(deployment("pool", "real", {}))
    assert router.get_model_list("pool") == [router.get_model_info("real")]
    assert router.get_available_deployment("pool")["model_info"]["id"] == "real"
    router.delete_deployment("real")
    assert router.get_available_deployment("pool")["model_info"]["id"] == "red-1"
    router.update_settings(model_group_alias={"pool": "blue"})
    assert router.get_model_names().count("pool") == 1
    assert router.get_available_deployment("pool")["model_info"]["id"] == "blue-1"


def test_select_team(routers: tuple[Router, Peer]) -> None:
    router, _ = routers
    team: dict[str, JsonValue] = {"user_api_key_team_id": "team"}
    other: dict[str, JsonValue] = {"user_api_key_team_id": "other"}
    assert_selection(router, "public", {"metadata": team, "litellm_metadata": other}, "blue-2")
    assert_selection(router, "public", {"litellm_metadata": team}, "blue-2")
    admin = {"user_api_key_auth": PROXY_TYPES.UserAPIKeyAuth(user_role="proxy_admin")}
    member = {"user_api_key_auth": PROXY_TYPES.UserAPIKeyAuth()}
    options: Request = {"metadata": admin, "litellm_metadata": member, "model": "public"}
    assert_selection(router, "public", options, "blue-2")
    assert_selection(router, "public", {"litellm_metadata": admin, "model": "public"}, "blue-2")
    denied = {"metadata": member, "litellm_metadata": admin}
    with pytest.raises(BadRequestError):
        router.get_available_deployment("public", request_kwargs=denied)
    with pytest.raises(BadRequestError):
        router.get_available_deployment("public", request_kwargs={"metadata": other})
    router.update_settings(routing_groups=[RoutingGroup(
        group_name="pool", models=["public", "red"], routing_strategy="priority",
        model_priorities={"public": 1, "red": 2},
    )])
    preferred = router.get_available_deployment("pool", request_kwargs={"metadata": team})
    assert (preferred["model_name"], preferred["model_info"]["id"]) == ("blue", "blue-2")


def assert_selection(
    router: Router, model: str, options: Request, expected: str,
) -> None:
    selected = router.get_available_deployment(model, request_kwargs=options)
    assert selected["model_info"]["id"] == expected
    assert asyncio.run(router.async_get_available_deployment(model, options)) == selected


def test_select_environment(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("LITELLM_ENVIRONMENT", "production")
    router = Router()
    router.add_deployment(deployment("prod", "prod-1", {"supported_environments": ["production"]}))
    assert_selection(router, "prod", {}, "prod-1")
    router.set_model_list([{
        "model_name": "pool", "litellm_params": {"model": "openai/gpt-4o"},
        "model_info": {"id": "staging", "supported_environments": ["staging"]},
    }, {"model_name": "red", "litellm_params": {"model": "openai/gpt-4o"}}])
    router.update_settings(routing_groups=[PRIORITY])
    assert router.get_available_deployment("pool")["model_name"] == "red"


@pytest.mark.parametrize(("name", "target"), [
    ("private", "private"), ("nick", "private"), ("missing", "private"), ("private-1", GPT),
])
def test_select_reservation(
    routers: tuple[Router, Peer], reserved: Deployment, name: str, target: str,
) -> None:
    router, _ = routers
    router.add_deployment(reserved)
    router.update_settings(model_group_alias={"nick": "private"}, fallbacks=[{"*": ["private"]}])
    fields: dict[str, JsonValue] = {"user_api_key_team_id": "team"}
    options: dict[str, JsonValue] = {"metadata": fields}
    assert_selection(router, name, options, "private-1")
    fields["user_api_key_team_id"] = "other"
    with pytest.raises(BadRequestError, match="reserved") as direct:
        router.get_available_deployment(name, request_kwargs=options)
    with pytest.raises(BadRequestError, match="reserved") as awaited:
        asyncio.run(router.async_get_available_deployment(name, options))
    assert direct.value.model == awaited.value.model == target
    assert direct.value.status_code == awaited.value.status_code == HTTPStatus.BAD_REQUEST


@pytest.fixture(autouse=False)
def red_pair(routers: tuple[Router, Peer]) -> Router:
    router, _ = routers
    router.add_deployment(deployment("red", "two", {"access_groups": ["other"]}, model=MINI))
    return router


@pytest.mark.parametrize(("bucket", "models", "team", "expected"), [
    ("metadata", ["staff"], [], "red-1"), ("litellm_metadata", [], ["free"], "red-1"),
    ("metadata", ["staff"], ["red"], "two"),
])
def test_select_grants(
    red_pair: Router, bucket: str, models: list[str], team: list[str], expected: str,
) -> None:
    span = NonRecordingSpan(INVALID_SPAN_CONTEXT)
    grants = PROXY_TYPES.UserAPIKeyAuth(models=models, team_models=team, parent_otel_span=span)
    options: dict[str, AuthBucket] = {
        bucket: {"user_api_key_auth": grants, "litellm_parent_otel_span": span},
        "_router_weights": {"red": {"two": 1}},
    }
    assert_selection(red_pair, "red", options, expected)


@pytest.mark.parametrize(("key", "ids", "expected"), [
    ("_excluded_deployment_ids", None, "red-1"),
    ("_retry_skipped_deployment_ids", None, "red-1"),
    ("_excluded_deployment_ids", ["red-1"], "two"),
    ("_excluded_deployment_ids", ["red-1", "two"], None),
    ("_retry_skipped_deployment_ids", ["red-1"], "two"),
    ("_retry_skipped_deployment_ids", ["red-1", "two"], "red-1"),
])
def test_select_exclusions(
    red_pair: Router, key: str, ids: list[JsonValue] | None, expected: str | None,
) -> None:
    options: dict[str, JsonValue] = {"_router_weights": {"red": {"red-1": 1}}, key: ids}
    if expected is None:
        with pytest.raises(RouterRateLimitError):
            red_pair.get_available_deployment("red", request_kwargs=options)
    else:
        assert_selection(red_pair, "red", options, expected)


def test_select_override(red_pair: Router) -> None:
    group = RoutingGroup(group_name="pool", models=["red"], routing_strategy=USAGE)
    red_pair.update_settings(routing_groups=[group])
    pick = red_pair.get_available_deployment
    args: dict[str, JsonValue | catalog.RoutingStrategy] = {"_router_weights": {"pool": {"two": 1}}}
    assert pick("pool", request_kwargs=args.copy())["model_info"]["id"] == "red-1"
    args["routing_strategy"] = "simple-shuffle"
    assert pick("pool", request_kwargs=args.copy())["model_info"]["id"] == "two"
    red_pair.update_settings(routing_groups=[], routing_strategy=USAGE)
    args["_router_weights"] = {"red": {"two": 1}}
    assert pick("red", request_kwargs=args.copy())["model_info"]["id"] == "two"
    red_pair.update_settings(routing_strategy="simple-shuffle")
    args["routing_strategy"] = catalog.RoutingStrategy.USAGE_BASED_ROUTING
    result = asyncio.run(red_pair.async_get_available_deployment("red", args))
    assert result["model_info"]["id"] == "red-1"


@pytest.mark.parametrize("model", ["lost", "nick"])
def test_select_fallback_weights(red_pair: Router, model: str) -> None:
    red_pair.update_settings(fallbacks=[{"*": ["red"]}], model_group_alias={"nick": "lost"})
    weights: dict[str, JsonValue] = {"nick": {"red-1": 1}, "lost": {"two": 1}, "red": {"red-1": 1}}
    options: dict[str, JsonValue] = {"_router_weights": weights}
    direct = red_pair.get_available_deployment(model, request_kwargs=options)
    awaited = asyncio.run(red_pair.async_get_available_deployment(model, options))
    assert (direct["model_info"]["id"], awaited["model_info"]["id"]) == ("red-1", "two")
    weights["purple"] = {"two": 1}
    red_pair.update_settings(model_group_alias={"nick": "lost", "red": "purple"})
    aliased = red_pair.get_available_deployment(model, request_kwargs=options)
    assert aliased["model_info"]["id"] == "two"
    red_pair.update_settings(fallbacks=[], model_group_alias={"nick": "red", "red": "purple"})
    chained = red_pair.get_available_deployment("nick", request_kwargs=options)
    single = asyncio.run(red_pair.async_get_available_deployment("nick", options))
    assert (chained["model_info"]["id"], single["model_info"]["id"]) == ("two", "red-1")


def test_write_provider_warning(router_log: pytest.LogCaptureFixture) -> None:
    Router().add_deployment(Deployment(model_name="cloud", litellm_params={
        "model": "azure/mistral-large-latest", "custom_llm_provider": "bedrock",
        "aws_region_name": "us-east-1",
    }))
    assert "aws_region_name" in router_log.text
    assert "resolves to provider 'openai'" in router_log.text


@pytest.mark.parametrize("package", ["betterlite", "litellm"])
class TestSelection:
    router: Router | Peer
    error: type[RouterRateLimitError | ReferenceLimitError]

    @pytest.fixture(autouse=True)
    def configure(self, routers: tuple[Router, Peer], package: str) -> None:
        ours = package == "betterlite"
        self.router = routers[0] if ours else routers[1]
        self.error = RouterRateLimitError if ours else REFERENCE_LIMIT
        row = deployment("red", "red-1", {}, api_key=GOOD_KEY, tpm=1)
        self.router.set_model_list([row.model_dump(exclude_none=True)])
        fallbacks: list[JsonValue] = [{"*": ["red"]}]
        self.router.update_settings(fallbacks=fallbacks)

    @contextmanager
    def rejects(self, expected: str) -> Generator[Router | Peer, None, None]:
        with pytest.RaisesExc[RouterRateLimitError | ReferenceLimitError](self.error) as caught:
            yield self.router
        assert caught.value.model == expected
        assert f"Passed model={expected}." in str(caught.value)

    @pytest.mark.parametrize("name", ["missing", "nick", "pool", GPT])
    def test_select_sync_empty(self, name: str) -> None:
        aliases: dict[str, JsonValue] = {"nick": "red", GPT: "red"}
        self.router.update_settings(model_group_alias=aliases, routing_groups=SHUFFLE)
        if name == "nick":
            self.router.update_settings(fallbacks=[])
        pick = self.router.get_available_deployment
        with self.rejects("red" if name in {"missing", "nick"} else name):
            pick(name, specific_deployment=name == GPT, request_kwargs=EXCLUDED.copy())

    @pytest.mark.parametrize(("name", "settings"), [
        ("missing", {"routing_groups": LAR1}), ("missing", {"routing_strategy": LATENCY}),
        ("missing", {"routing_strategy": LATENCY, "model_group_alias": {"red": "purple"}}),
        ("missing", {"routing_strategy": "cost-based-routing"}),
        (GPT, {"routing_strategy": "cost-based-routing", "model_group_alias": {GPT: "red"}}),
    ], ids=["lar1", "latency", "aliased-fallback", "cost", "specific-cost"])
    def test_select_sync_rejection(self, name: str, settings: dict[str, JsonValue]) -> None:
        self.router.update_settings(**settings)
        text = "hello" if name == GPT else "many words"
        with self.rejects("red" if name == "missing" else name) as router:
            router.get_available_deployment(
                name, specific_deployment=name == GPT, input=text, request_kwargs={},
            )

    @pytest.mark.parametrize("name", ["missing", "nick"])
    def test_select_empty_fallback(self, name: str) -> None:
        self.router.update_settings(model_group_alias={"nick": "missing"})
        with self.rejects("red") as router:
            asyncio.run(router.async_get_available_deployment(name, EXCLUDED.copy()))

    @pytest.mark.parametrize("target", [None, "missing", "red"])
    def test_select_async_rejection(self, target: str | None) -> None:
        router = self.router
        name = "missing" if target is None else "nick"
        router.update_settings(model_group_alias={} if target is None else {"nick": target})
        if target == "red":
            router.update_settings(routing_groups=LAR1)
        else:
            router.update_settings(routing_strategy=LATENCY)
            healthy = asyncio.run(router.async_get_available_deployment(name, {}, input="hello"))
            assert healthy["model_info"]["id"] == "red-1"
        with self.rejects(name):
            asyncio.run(router.async_get_available_deployment(name, {}, input="many words"))

    @pytest.mark.parametrize("strategy", LEGACY)
    def test_select_delegated_empty(self, strategy: str) -> None:
        self.router.update_settings(routing_strategy=strategy, routing_groups=SHUFFLE)
        healthy = asyncio.run(self.router.async_get_available_deployment("missing", {}))
        assert healthy["model_info"]["id"] == "red-1"
        with self.rejects("red") as router:
            asyncio.run(router.async_get_available_deployment("missing", EXCLUDED.copy()))

    @pytest.mark.parametrize("strategy", LEGACY)
    def test_select_delegated_none(self, strategy: str) -> None:
        self.router.update_settings(routing_strategy=strategy, routing_groups=LAR1)
        with self.rejects("red") as router:
            asyncio.run(router.async_get_available_deployment("missing", {}))


@pytest.fixture(autouse=False)
def router_log(caplog: pytest.LogCaptureFixture) -> Iterator[pytest.LogCaptureFixture]:
    logger = logging.getLogger("LiteLLM Router")
    with ExitStack() as cleanup, caplog.at_level(logging.WARNING, logger=logger.name):
        logger.addHandler(caplog.handler)
        cleanup.callback(logger.removeHandler, caplog.handler)
        yield caplog


@pytest.mark.parametrize("model", ["red", "missing"])
@pytest.mark.parametrize("asynchronous", [False, True])
def test_select_warning(
    red_pair: Router, router_log: pytest.LogCaptureFixture, model: str, *, asynchronous: bool,
) -> None:
    options: dict[str, JsonValue] = {"routing_strategy": "lar1"}
    caller = get_ident()
    outcome = pytest.raises(BadRequestError) if model == "missing" else nullcontext()
    with outcome:
        if asynchronous:
            asyncio.run(red_pair.async_get_available_deployment(model, options))
        else:
            red_pair.get_available_deployment(model, request_kwargs=options)
    warnings = [
        record for record in router_log.records
        if record.name == "LiteLLM Router" and "lar1" in record.getMessage()
    ]
    if model == "missing" and not asynchronous:
        assert not warnings
        return
    assert warnings
    warning = warnings[0]
    assert warning.levelno == logging.WARNING
    assert warning.thread == caller
    assert "simple-shuffle" in warning.getMessage()
    assert "latency-based-routing" in warning.getMessage()


@pytest.fixture(autouse=False)
def ranked_router() -> Router:
    router = Router()
    router.set_model_list(deepcopy(RANKED_ROWS))
    return router


@pytest.mark.parametrize(("settings", "options", "expected"), [
    ({"enable_tag_filtering": False}, {"metadata": {"tags": ["deep"]}}, "cloud-smart"),
    ({"routing_strategy": "usage-based-routing"}, DEEP, "cloud-smart"),
    ({"enable_tag_filtering": False}, DEEP, "deep"),
    ({"enable_tag_filtering": True}, {"metadata": {"tags": ["deep"]}}, "deep"),
    ({"enable_tag_filtering": True}, {"metadata": {"tags": ["other", "deep"]}}, "deep"),
    (PREFIXED, {"metadata": {"tags": ["route:deep"]}}, "deep"),
])
def test_select_tags(
    ranked_router: Router, settings: dict[str, JsonValue], options: dict[str, JsonValue],
    expected: str,
) -> None:
    ranked_router.update_settings(**settings)
    result = asyncio.run(ranked_router.async_get_available_deployment("pool", options))
    assert result["model_info"]["id"] == expected


def test_select_usage() -> None:
    router = Router()
    for name, limit in (("a", 1), ("b", 1000)):
        router.add_deployment(deployment("pool", name, {}, tpm=limit))
    router.update_settings(routing_strategy="usage-based-routing")
    assert router.get_available_deployment("pool", input="hello")["model_info"]["id"] == "a"
    kwargs_only = router.get_available_deployment("pool", request_kwargs={"input": "many words"})
    assert kwargs_only["model_info"]["id"] == "a"
    answer = router.get_available_deployment("pool", input="several words in this request")
    assert answer["model_info"]["id"] == "b"
    saved = betterlite.disable_token_counter
    try:
        betterlite.disable_token_counter = True
        chosen = router.get_available_deployment("pool", input="several words in this request")
        assert chosen["model_info"]["id"] == "a"
        awaited = router.async_get_available_deployment("pool", {}, input="many words")
        assert asyncio.run(awaited) == chosen
    finally:
        betterlite.disable_token_counter = saved
    router.delete_deployment("b")
    router.update_settings(routing_strategy=LATENCY, fallbacks=[{"*": ["pool"]}])
    with pytest.raises(RouterRateLimitError):
        router.get_available_deployment("pool", input="many words")
    healthy = asyncio.run(router.async_get_available_deployment("missing", {}, input="hello"))
    assert healthy["model_info"]["id"] == "a"
    with pytest.raises(RouterRateLimitError) as rejected:
        asyncio.run(router.async_get_available_deployment("missing", {}, input="many words"))
    assert rejected.value.model == "missing"
    pinned = asyncio.run(router.async_get_available_deployment(
        "pool", {"_encrypted_content_affinity_pinned": True}, input="many words",
    ))
    assert pinned == healthy
    slow = RoutingGroup(group_name="slow", models=["pool"], routing_strategy=LATENCY)
    router.update_settings(routing_strategy="simple-shuffle", routing_groups=[slow])
    with pytest.raises(RouterRateLimitError):
        router.get_available_deployment("unknown", input="many words")
    fallback = asyncio.run(router.async_get_available_deployment("unknown", {}, input="many words"))
    assert fallback["model_info"]["id"] == "a"


def test_select_lar1(ranked_router: Router) -> None:
    ranked_router.update_settings(routing_strategy="lar1")
    with pytest.raises(NotImplementedError, match="LAR-1"):
        ranked_router.get_available_deployment("pool")
    options: dict[str, JsonValue] = {"metadata": {"lar1": {"confidence": 0.99}}}
    result = asyncio.run(ranked_router.async_get_available_deployment("pool", options))
    assert result["model_info"]["id"] == "cloud-smart"


def test_select_sync_cost(routers: tuple[Router, Peer]) -> None:
    router, _ = routers
    router.update_settings(routing_strategy="cost-based-routing")
    assert router.get_available_deployment("red-1")["model_info"]["id"] == "red-1"
    with pytest.raises(RouterRateLimitError):
        router.get_available_deployment("red")


def test_select_search() -> None:
    router = Router()
    router.add_deployment(deployment("plain", "a", {"supports_web_search": False}))
    options: dict[str, JsonValue] = {"tools": [{"type": "web_search"}]}
    assert router.get_available_deployment("plain", request_kwargs=options)["model_name"] == "plain"
    with pytest.raises(RouterRateLimitError):
        asyncio.run(router.async_get_available_deployment("plain", options))
    router.update_settings(routing_strategy="usage-based-routing")
    answer = asyncio.run(router.async_get_available_deployment("plain", options))
    assert answer["model_info"]["id"] == "a"


@pytest.mark.parametrize("target", ["alias", "fallback", "nick"])
def test_select_missing_target(routers: tuple[Router, Peer], target: str) -> None:
    router, _ = routers
    if target == "alias":
        router.update_settings(model_group_alias={"nick": target})
    elif target == "fallback":
        router.update_settings(fallbacks=[{"*": [target]}])
    with pytest.raises(BadRequestError) as direct:
        router.get_available_deployment("nick")
    with pytest.raises(BadRequestError) as awaited:
        asyncio.run(router.async_get_available_deployment("nick", {}))
    assert direct.value.model == awaited.value.model == target
    assert direct.value.status_code == awaited.value.status_code == HTTPStatus.BAD_REQUEST


def test_select_errors(routers: tuple[Router, Peer]) -> None:
    router, _ = routers
    router.add_deployment(deployment("paused", "paused-1", {"blocked": True}))
    with pytest.raises(ServiceUnavailableError) as blocked:
        router.get_available_deployment("paused-1")
    with pytest.raises(ServiceUnavailableError) as awaited:
        asyncio.run(router.async_get_available_deployment("paused-1", {}))
    assert awaited.value.status_code == blocked.value.status_code == HTTPStatus.SERVICE_UNAVAILABLE
    assert awaited.value.model == blocked.value.model == "openai/gpt-4o"
    with pytest.raises(RouterRateLimitError) as exhausted:
        router.get_available_deployment("paused")
    assert exhausted.value.cooldown_list == []
    assert exhausted.value.model == "paused"
    assert exhausted.value.enable_pre_call_checks is False
    with pytest.raises(RouterRateLimitError) as empty:
        asyncio.run(router.async_get_available_deployment("paused", {}))
    assert empty.value.type == exhausted.value.type == "rate_limit_error"
    assert empty.value.cooldown_time == exhausted.value.cooldown_time
    router.update_settings(routing_strategy="lar1")
    with pytest.raises(ServiceUnavailableError):
        asyncio.run(router.async_get_available_deployment("paused-1", {}))


def test_settings_clear(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    router.update_settings(max_retries=5)
    reference.update_settings(max_retries=5)
    cleared: dict[str, JsonValue] = {
        "max_retries": None, "model_group_alias": None, "model_group_retry_policy": None,
        "routing_strategy_args": None, "enable_tag_filtering": None, "tag_routing_prefix": None,
    }
    router.update_settings(**cleared)
    reference.update_settings(**cleared)
    compare_settings(router, reference)
    router.delete_deployment("red-1")
    assert router.get_settings()["max_retries"] is router.max_retries is None
    assert router.model_group_alias is None
    assert router.model_group_retry_policy is None
    assert router.routing_strategy_args is None
    assert router.enable_tag_filtering is None
    assert router.tag_routing_prefix is None


def test_settings_priority_alias(routers: tuple[Router, Peer]) -> None:
    router, _ = routers
    old = RoutingGroup(group_name="old", models=["red"], routing_strategy="simple-shuffle")
    router.update_settings(routing_groups=[old])
    with pytest.raises(ValueError, match="Priority"):
        router.update_settings(routing_groups=[PRIORITY], model_group_alias={"pool": "blue"})
    assert router.get_available_deployment("old")["model_info"]["id"] == "red-1"
    assert router.get_available_deployment("pool")["model_info"]["id"] == "blue-1"
    router.update_settings(model_group_alias=None, routing_groups=[PRIORITY])
    assert router.get_available_deployment("pool")["model_info"]["id"] == "red-1"
    router.add_deployment(deployment("pool", "real", {}))
    assert router.get_available_deployment("pool")["model_info"]["id"] == "real"
    with pytest.raises(ValueError, match="Priority"):
        router.update_settings(routing_strategy="usage-based-routing")
    assert router.routing_strategy == router.get_settings()["routing_strategy"] == USAGE
    router.delete_deployment("real")
    assert router.get_available_deployment("pool")["model_info"]["id"] == "red-1"


def test_select_lar1_override(red_pair: Router) -> None:
    for key, tier in (("red-1", "cloud-smart"), ("two", "deep")):
        red_pair.upsert_deployment(deployment("red", key, {"type": tier}))
    red_pair.update_settings(routing_strategy="lar1", routing_groups=[POOL])
    options: dict[str, JsonValue] = {
        "metadata": {"lar1": {"confidence": 0.99}}, "routing_strategy": "simple-shuffle",
        "_router_weights": {"pool": {"red-1": 1}},
    }
    with pytest.raises(NotImplementedError, match="LAR-1"):
        red_pair.get_available_deployment("pool", request_kwargs=options)
    answer = asyncio.run(red_pair.async_get_available_deployment("pool", options))
    assert answer["model_info"]["id"] == "two"


@pytest.mark.parametrize(("policy", "default_enabled", "expected"), [
    ({"enable_tag_filtering": False}, True, "cloud-smart"),
    ({"enable_tag_filtering": True, "blocked": True}, False, "deep"),
])
def test_select_group_tags(
    ranked_router: Router, policy: dict[str, JsonValue], expected: str, *, default_enabled: bool,
) -> None:
    ranked_router.add_deployment(deployment("pool", "policy", policy, order=3))
    virtual = RoutingGroup(group_name="virtual", models=["pool"], routing_strategy="simple-shuffle")
    ranked_router.update_settings(enable_tag_filtering=default_enabled, routing_groups=[virtual])
    options: dict[str, JsonValue] = {"metadata": {"tags": ["deep"]}}
    select = ranked_router.async_get_available_deployment
    answer = asyncio.run(select("pool", options))
    assert answer["model_info"]["id"] == expected
    expanded = asyncio.run(select("virtual", options))
    assert expanded["model_info"]["id"] == ("deep" if default_enabled else "cloud-smart")
    ranked_router.update_settings(model_group_alias={GPT: "pool"})
    specific = asyncio.run(select(GPT, options, specific_deployment=True))
    assert specific["model_info"]["id"] == expanded["model_info"]["id"]


@pytest.mark.parametrize(("tags", "metadata", "allow"), [
    (["other"], {"tags": ["deep"]}, False),
    (["default"], {"tags": ["route:deep"]}, False),
    (["default"], {"tags": ["route:!default"], "inherited_tags": ["route:!default"]}, True),
])
def test_select_tag_errors(
    tags: list[JsonValue], metadata: dict[str, JsonValue], *, allow: bool,
) -> None:
    router = Router()
    router.add_deployment(deployment("pool", "only", {"allow_fail_open": allow}, tags=tags))
    router.update_settings(enable_tag_filtering=True, tag_routing_prefix="route:")
    with pytest.raises(ValueError, match="tags configuration"):
        asyncio.run(router.async_get_available_deployment("pool", {"metadata": metadata}))
