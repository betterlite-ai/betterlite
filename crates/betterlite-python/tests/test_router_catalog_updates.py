import asyncio
from copy import deepcopy
from typing import Final

import litellm
import pytest
import test_router_catalog as cases
from litellm.exceptions import BadRequestError as ReferenceBadRequest
from litellm.types.router import RouterRateLimitError as ReferenceLimitError
from litellm.types.router import RoutingStrategy as ReferenceStrategy
from opentelemetry.trace import INVALID_SPAN_CONTEXT, NonRecordingSpan
from pydantic import JsonValue, TypeAdapter
from test_router_calls import PROMPT, hidden
from test_router_catalog import LATENCY, MODELS, POOL, AuthBucket, Peer, compare_settings, snapshot

import betterlite
from betterlite import Router
from betterlite.exceptions import BadRequestError
from betterlite.types.router import RetryPolicy, RouterRateLimitError, RoutingStrategy

routers = cases.routers
red_pair = cases.red_pair
provider = cases.provider
SPAN: Final = "litellm_parent_otel_span"
REFERENCE_BAD_REQUEST: Final[type[ReferenceBadRequest]] = ReferenceBadRequest
BAD_ARGS: Final[dict[str, JsonValue]] = {"confidence_threshold_low": 0.8}
LISTS: Final = ("fallbacks", "context_window_fallbacks")
CHAIN: Final[list[JsonValue]] = [{"red": ["blue"]}]


@pytest.fixture(autouse=False)
def weighted(red_pair: Router, routers: tuple[Router, Peer]) -> None:
    _, reference = routers
    second = cases.deployment("red", "two", {"access_groups": ["other"]}, model=cases.MINI)
    reference.add_deployment(cases.MODELS.Deployment(**second.model_dump(exclude_none=True)))
    green = cases.deployment("green", "green-1", {})
    red_pair.add_deployment(green)
    reference.add_deployment(cases.MODELS.Deployment(**green.model_dump(exclude_none=True)))


@pytest.mark.parametrize("package", ["betterlite", "litellm"])
class TestCatalog:
    router: Router | Peer
    error: type[RouterRateLimitError | ReferenceLimitError]
    bad_request: type[BadRequestError | ReferenceBadRequest]

    @pytest.fixture(autouse=True)
    def configure(self, routers: tuple[Router, Peer], package: str) -> None:
        ours = package == "betterlite"
        self.router = routers[0] if ours else routers[1]
        self.error = RouterRateLimitError if ours else cases.REFERENCE_LIMIT
        self.bad_request = BadRequestError if ours else REFERENCE_BAD_REQUEST

    @pytest.mark.parametrize(("model", "group", "sdk", "allowed"), [
        (None, None, None, False),
        ("public", None, None, True),
        (None, "public", None, True),
        (None, None, "public", True),
        ("blue", "wrong", "wrong", True),
        ("wrong", "public", "public", False),
        (None, "wrong", "public", False),
    ])
    def test_select_team(
        self, model: str | None, group: str | None, sdk: str | None, *, allowed: bool,
    ) -> None:
        admin = cases.PROXY_TYPES.UserAPIKeyAuth(user_role="proxy_admin")
        options: dict[str, JsonValue | AuthBucket] = {"metadata": {"user_api_key_auth": admin}}
        if model is not None:
            options["model"] = model
        if group is not None:
            options["metadata"] = {"user_api_key_auth": admin, "model_group": group}
        if sdk is not None:
            options["litellm_metadata"] = {"model_group": sdk}
        direct = self.router.get_available_deployment("public", request_kwargs=deepcopy(options))
        assert direct["model_info"]["id"] == "blue-2"
        select = self.router.async_get_available_deployment
        if allowed:
            assert asyncio.run(select("public", options))["model_info"]["id"] == "blue-2"
        else:
            with pytest.RaisesExc[RouterRateLimitError | ReferenceLimitError](self.error):
                asyncio.run(select("public", options))

    def test_select_team_ambiguity(self) -> None:
        rows: list[dict[str, JsonValue]] = [
            {
                "model_name": team, "litellm_params": cases.PARAMS.copy(),
                "model_info": {"id": team, "team_id": team, "team_public_model_name": "public"},
            }
            for team in ("east", "west")
        ]
        self.router.set_model_list(rows)
        admin = cases.PROXY_TYPES.UserAPIKeyAuth(user_role="proxy_admin")
        options: dict[str, JsonValue | AuthBucket] = {
            "metadata": {"user_api_key_auth": admin}, "model": "public",
        }
        select = self.router.async_get_available_deployment
        # Looking up "public" directly would reject the shared name before the team filter.
        with pytest.RaisesExc[BadRequestError | ReferenceBadRequest](
            self.bad_request, match="'public' matches deployments from multiple teams",
        ):
            asyncio.run(select(cases.GPT, deepcopy(options), specific_deployment=True))
        del options["model"]
        with pytest.RaisesExc[RouterRateLimitError | ReferenceLimitError](self.error):
            asyncio.run(select(cases.GPT, deepcopy(options), specific_deployment=True))
        options["metadata"] = {"user_api_key_auth": admin, "user_api_key_team_id": "west"}
        options["model"] = "east"
        assert asyncio.run(select("public", options))["model_info"]["id"] == "west"

    @pytest.mark.usefixtures("weighted")
    @pytest.mark.parametrize(("models", "team_models", "expected"), [
        (["staff", 7], [], "red-1"),
        ([], ["staff", 7], "red-1"),
        ([7, "staff"], ["unrelated"], "red-1"),
        (["staff", 7], ["other", 8], "two"),
        (["staff", 7], ["red"], "two"),
        (["*", 7], ["staff"], "two"),
        (["staff"], ["all-proxy-models", 7], "two"),
        (["unrelated", 7], [], "two"),
        ([], [], "two"),
    ])
    def test_select_mixed_grants(
        self, models: list[str | int], team_models: list[str | int], expected: str,
    ) -> None:
        grants = cases.PROXY_TYPES.UserAPIKeyAuth(models=models, team_models=team_models)
        options: dict[str, AuthBucket] = {
            "metadata": {"user_api_key_auth": grants}, "_router_weights": {"red": {"two": 1}},
        }
        direct = self.router.get_available_deployment("red", request_kwargs=deepcopy(options))
        assert direct["model_info"]["id"] == expected
        result = asyncio.run(self.router.async_get_available_deployment("red", options))
        assert result["model_info"]["id"] == expected

    @pytest.mark.usefixtures("weighted")
    @pytest.mark.parametrize("location", ["root", "metadata", "litellm_metadata", "litellm_params"])
    @pytest.mark.parametrize("asynchronous", [False, True])
    def test_select_parent_span(self, package: str, location: str, *, asynchronous: bool) -> None:
        span = NonRecordingSpan(INVALID_SPAN_CONTEXT)
        bucket: dict[str, NonRecordingSpan] = {SPAN: span}
        options: dict[str, cases.RequestValue] = {**cases.EXCLUDED}
        if location == "root":
            options[SPAN] = span
        elif location == "litellm_params":
            options[location] = {"metadata": bucket}
        else:
            options[location] = bucket
        memo: dict[int, NonRecordingSpan] = {id(span): span}
        original = deepcopy(options, memo)
        if asynchronous:
            select = self.router.async_get_available_deployment
            expected = asyncio.run(select("red", cases.EXCLUDED.copy()))
            selected = asyncio.run(select("red", options))
        else:
            pick = self.router.get_available_deployment
            expected = pick("red", request_kwargs=cases.EXCLUDED.copy())
            selected = pick("red", request_kwargs=options)
        assert selected == expected
        assert selected["model_info"]["id"] == "two"
        if package == "betterlite":
            assert options == original
            assert bucket[SPAN] is span

    def test_select_parent_span_agent(self) -> None:
        self.router.update_settings(enable_tag_filtering=True)
        client: dict[str, JsonValue] = {
            "model_name": "pool", "model_info": {"id": "client"},
            "litellm_params": {
                "model": cases.MINI, "order": 2, "tag_regex": ["^User-Agent: catalog/"],
            },
        }
        self.router.set_model_list([deepcopy(cases.RANKED_ROWS[0]), client])
        span = NonRecordingSpan(INVALID_SPAN_CONTEXT)
        options: dict[str, AuthBucket] = {"metadata": {SPAN: span, "user_agent": "catalog/1"}}
        selected = asyncio.run(self.router.async_get_available_deployment("pool", options))
        assert selected["model_info"]["id"] == "client"

    @pytest.mark.parametrize("prefix", ["route:", "os.environ/BLUE:"])
    def test_select_literal_prefix(self, monkeypatch: pytest.MonkeyPatch, prefix: str) -> None:
        monkeypatch.delenv("BLUE", raising=False)
        if prefix == "route:":
            self.router.update_settings(enable_tag_filtering=True)
            self.router.tag_routing_prefix = prefix
        else:
            self.router.update_settings(enable_tag_filtering=True, tag_routing_prefix=prefix)
        assert self.router.tag_routing_prefix == prefix
        assert snapshot(self.router)["tag_routing_prefix"] == prefix
        self.router.set_model_list(deepcopy(cases.RANKED_ROWS))
        options: dict[str, JsonValue] = {"metadata": {"tags": [f"{prefix}deep"]}}
        result = asyncio.run(self.router.async_get_available_deployment("pool", options))
        assert result["model_info"]["id"] == "deep"

    @pytest.mark.usefixtures("weighted")
    def test_select_alias_weights(self, monkeypatch: pytest.MonkeyPatch) -> None:
        router = self.router
        router.update_settings(model_group_alias={"nick": "red"})
        monkeypatch.setitem(betterlite.model_alias_map, "red", "green")
        monkeypatch.setitem(litellm.model_alias_map, "red", "green")
        mapped: dict[str, JsonValue] = {
            "_router_weights": {"green": {"two": 1}, "red": {"red-1": 1}},
        }
        sync = router.get_available_deployment("nick", request_kwargs=deepcopy(mapped))
        assert sync["model_info"]["id"] == "two"
        result = asyncio.run(router.async_get_available_deployment("nick", deepcopy(mapped)))
        assert result["model_info"]["id"] == "red-1"
        mapped["_excluded_deployment_ids"] = ["red-1", "two"]
        with pytest.RaisesExc[RouterRateLimitError | ReferenceLimitError](self.error) as caught:
            router.get_available_deployment("nick", request_kwargs=mapped)
        assert caught.value.model == "green"

    def test_settings_order(self) -> None:
        router = self.router
        router.update_settings(timeout=5)
        router.timeout = direct = 13.5
        with pytest.raises(ValueError, match="bogus"):
            router.update_settings(routing_strategy="bogus", timeout=20)
        assert snapshot(router)["timeout"] == router.timeout == direct
        with pytest.raises(ValueError, match="bogus"):
            router.update_settings(timeout=5, routing_strategy="bogus")
        assert (snapshot(router)["timeout"], router.timeout) == (5, 5)

    def test_settings_init_order(self) -> None:
        router = self.router
        router.update_settings(timeout=5)
        original = snapshot(router)
        with pytest.raises(ValueError, match="threshold"):
            router.update_settings(routing_strategy="lar1", routing_strategy_args=BAD_ARGS,
                                   timeout=20)
        assert snapshot(router) == original
        assert (router.routing_strategy_args, router.timeout) == ({}, 5)
        with pytest.raises(ValueError, match="bad|timeout"):
            router.update_settings(routing_strategy=LATENCY, timeout="bad",
                                   routing_strategy_args={"ttl": 17})
        assert (router.routing_strategy_args, router.timeout) == ({}, 5)
        assert snapshot(router)["timeout"] == original["timeout"]
        self.assert_latency(17)

    def test_settings_live_strategy(self) -> None:
        router = self.router
        router.update_settings(timeout=5, routing_strategy="lar1")
        router.routing_strategy = "simple-shuffle"
        previous = snapshot(router)
        with pytest.raises(ValueError, match="threshold"):
            router.update_settings(routing_strategy="lar1", routing_strategy_args=BAD_ARGS,
                                   timeout=20)
        assert snapshot(router) == previous
        assert previous["routing_strategy"] == router.routing_strategy == "simple-shuffle"
        assert router.routing_strategy_args == previous["routing_strategy_args"]
        assert (router.timeout, previous["timeout"]) == (5, 5)

    def test_settings_cooldown_error(self, package: str) -> None:
        router = self.router
        router.update_settings(timeout=5)
        router.timeout = 13.5
        before = snapshot(router)
        expected = (pytest.raises(ValueError, match="cooldown_time")
                    if package == "betterlite" else pytest.raises(TypeError))
        with expected:
            router.update_settings(routing_strategy=LATENCY, cooldown_time=None,
                                   timeout=20, max_retries=2)
        self.assert_latency(3600)
        after = snapshot(router)
        assert after["cooldown_time"] == router.cooldown_time == before["cooldown_time"]
        assert (after["timeout"], router.timeout) == (13.5, 13.5)
        with pytest.raises(AttributeError):
            _ = router.max_retries
        assert "max_retries" not in after

    def assert_latency(self, ttl: int) -> None:
        view = snapshot(self.router)
        assert self.router.routing_strategy == view["routing_strategy"] == LATENCY
        assert view["routing_strategy_args"] == {
            "ttl": ttl, "lowest_latency_buffer": 0, "max_latency_list_size": 10,
            "ttft_percentile": None,
        }

    @pytest.fixture(autouse=False)
    def latency(self) -> Router | Peer:
        self.router.update_settings(routing_strategy=LATENCY, routing_strategy_args={"ttl": 10})
        self.assert_latency(10)
        return self.router

    def test_settings_restore_args(self, latency: Router | Peer) -> None:
        with pytest.raises(ValueError, match="bogus"):
            latency.update_settings(routing_strategy_args={"ttl": 42}, routing_strategy="bogus")
        assert latency.routing_strategy_args == {"ttl": 42}
        self.assert_latency(10)

    def test_settings_reapply_args(self) -> None:
        router = self.router
        router.update_settings(routing_strategy="lar1")
        with pytest.raises(ValueError, match="threshold"):
            router.update_settings(routing_strategy_args=BAD_ARGS, timeout=20)
        view = snapshot(router)
        assert view["routing_strategy_args"] == router.routing_strategy_args == BAD_ARGS
        assert (router.timeout, view["timeout"]) == (20, 20)

    def test_settings_bad_percentile(self, latency: Router | Peer) -> None:
        args: dict[str, JsonValue] = {"ttl": 42, "ttft_percentile": 1.5}
        latency.update_settings(routing_strategy_args=args)
        assert latency.routing_strategy_args == args
        self.assert_latency(10)

    def test_settings_latency_args(self, latency: Router | Peer) -> None:
        latency.routing_strategy_args = {"ttl": 42}
        assert latency.routing_strategy_args == {"ttl": 42}
        self.assert_latency(10)
        latency.update_settings(routing_strategy_args={"ttl": 42.0})
        self.assert_latency(10)
        latency.update_settings(routing_strategy_args={"ttl": 60})
        assert latency.routing_strategy_args == {"ttl": 60}
        self.assert_latency(60)

    def test_settings_args_baseline(self) -> None:
        router = self.router
        router.update_settings(routing_strategy_args={"ttl": 10})
        router.update_settings(routing_strategy=LATENCY)
        self.assert_latency(3600)
        router.routing_strategy_args = {"ttl": 42}
        router.update_settings(routing_strategy_args={"ttl": 10})
        assert router.routing_strategy_args == {"ttl": 10}
        self.assert_latency(10)

    def test_settings_enum_strategy(
        self, routers: tuple[Router, Peer], latency: Router | Peer,
    ) -> None:
        latency.routing_strategy_args = {"ttl": 42}
        if latency is routers[0]:
            routers[0].update_settings(routing_strategy=RoutingStrategy.LATENCY_BASED,
                                       routing_strategy_args={"ttl": 42})
        else:
            routers[1].update_settings(routing_strategy=ReferenceStrategy.LATENCY_BASED,
                                       routing_strategy_args={"ttl": 42})
        assert latency.routing_strategy_args == {"ttl": 42}
        self.assert_latency(10)

    def test_settings_replace_priority(self) -> None:
        router = self.router
        router.update_settings(routing_groups=[cases.PRIORITY.model_dump(exclude_none=True)])
        router.update_settings(model_group_alias={"pool": "red"}, routing_strategy=LATENCY,
                               routing_groups=[])
        view = snapshot(router)
        assert view["model_group_alias"] == router.model_group_alias == {"pool": "red"}
        assert view["routing_groups"] == []

    @pytest.mark.parametrize("field", LISTS)
    def test_settings_clear_fallbacks(self, field: str) -> None:
        other = LISTS[1] if field == LISTS[0] else LISTS[0]
        self.router.update_settings(fallbacks=CHAIN, context_window_fallbacks=CHAIN)
        for value in (None, list[JsonValue]()):
            self.router.update_settings(**{field: value})
            view = snapshot(self.router)
            assert view[field] == value
            assert view[other] == CHAIN

    @pytest.mark.parametrize("field", LISTS)
    def test_settings_direct_lists(self, field: str) -> None:
        router = self.router
        router.update_settings(**{field: None})
        assert snapshot(router)[field] is None
        for value in (list[JsonValue](), CHAIN):
            if field == LISTS[0]:
                router.fallbacks = value
            else:
                router.context_window_fallbacks = value
            router.reset()
            router.update_settings(timeout=5)
            current = router.fallbacks if field == LISTS[0] else router.context_window_fallbacks
            view = snapshot(router)
            assert view[field] == current == value
            assert view[LISTS[1] if field == LISTS[0] else LISTS[0]] is None


@pytest.mark.usefixtures("provider")
def test_select_completion_prefix(
    monkeypatch: pytest.MonkeyPatch, routers: tuple[Router, Peer],
) -> None:
    monkeypatch.delenv("OPENAI_BASE_URL", raising=False)
    router = Router(deepcopy(cases.RANKED_ROWS), num_retries=0)
    _, reference = routers
    reference.set_model_list(deepcopy(cases.RANKED_ROWS))
    targets: tuple[Router | Peer, ...] = (router, reference)
    for target in targets:
        target.update_settings(enable_tag_filtering=True, tag_routing_prefix="previous:")
        target.tag_routing_prefix = "route:"
    call = router.acompletion("pool", PROMPT, metadata={"tags": ["route:deep"]})
    selected = hidden(asyncio.run(call), "model_id")
    options: dict[str, JsonValue] = {"metadata": {"tags": ["route:deep"]}}
    expected = asyncio.run(reference.async_get_available_deployment("pool", options))
    assert selected == expected["model_info"]["id"] == "deep"


def test_settings_reset(routers: tuple[Router, Peer]) -> None:
    router = Router(timeout=5, retry_policy=RetryPolicy(DefaultRetries=1))
    _, reference = routers
    reference.update_settings(timeout=5, retry_policy={"DefaultRetries": 1})
    router.cache.set_cache("saved", "value")
    assert router.cache.get_cache("saved") == "value"
    router.timeout = reference.timeout = 13.5
    router.routing_strategy_args = {"ttl": 42}
    reference.routing_strategy_args = {"ttl": 42}
    router.reset()
    reference.reset()
    assert router.cache.get_cache("saved") is None
    for edit in (False, True):
        if edit:
            router.set_model_list([])
            reference.set_model_list([])
        compare_settings(router, reference)
        view = router.get_settings()
        assert view["retry_policy"] is router.retry_policy is None
        assert view["routing_strategy_args"] == router.routing_strategy_args == {"ttl": 42}
        assert (view["timeout"], router.timeout) == (13.5, 13.5)


def test_settings_models(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    policy = RetryPolicy(DefaultRetries=2)
    router.update_settings(routing_groups=[POOL], model_group_retry_policy={"red": policy})
    reference.update_settings(
        routing_groups=[MODELS.RoutingGroup(**POOL.model_dump())],
        model_group_retry_policy={"red": MODELS.RetryPolicy(DefaultRetries=2)},
    )
    compare_settings(router, reference)
    assert router.model_group_retry_policy == {"red": policy}
    assert policy.model_dump() == reference.model_group_retry_policy["red"].model_dump()
    router.model_group_retry_policy = {"red": RetryPolicy(DefaultRetries=1)}
    reference.model_group_retry_policy = {"red": MODELS.RetryPolicy(DefaultRetries=1)}
    changes: dict[str, JsonValue] = {
        "model_group_alias": {"nick": "red"}, "routing_strategy_args": {"ttl": 80},
        "enable_tag_filtering": True, "enable_weighted_failover": True,
        "tag_routing_prefix": "route:",
    }
    router.update_settings(**changes)
    reference.update_settings(**changes)
    compare_settings(router, reference)
    assert router.model_group_alias == reference.model_group_alias
    assert router.routing_strategy_args == reference.routing_strategy_args
    assert router.enable_tag_filtering == reference.enable_tag_filtering
    assert router.enable_weighted_failover == reference.enable_weighted_failover
    assert router.tag_routing_prefix == reference.tag_routing_prefix
    router.reset()
    reference.reset()
    compare_settings(router, reference)
    assert router.enable_tag_filtering and router.enable_weighted_failover
    assert router.model_group_retry_policy == {"red": RetryPolicy(DefaultRetries=1)}


def test_settings_alias_order(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    for target in routers:
        target.update_settings(model_group_alias={"zeta": "red", "alpha": "red"})
    assert router.get_model_names() == reference.get_model_names()
    assert router.get_model_list() == reference.get_model_list()
    assert router.get_model_names()[:3] == ["zeta", "alpha", "red"]
    assert [row["model_name"] for row in router.get_model_list()[:3]] == ["zeta", "alpha", "red"]


def test_settings_invalid_alias(routers: tuple[Router, Peer]) -> None:
    router, _ = routers
    router.update_settings(model_group_alias={"old": "red"})
    with pytest.raises(ValueError, match="model_group_alias"):
        router.update_settings(model_group_alias={"bad": 7})
    router.update_settings(timeout=5)
    router.set_model_list([])
    assert (router.timeout, router.model_group_alias) == (5, {"old": "red"})
    assert router.get_settings()["model_group_alias"] == {"old": "red"}
    assert router.model_list == []


def test_settings_pre_checks(routers: tuple[Router, Peer]) -> None:
    router, reference = cases.EarlyReader(), routers[1]
    key = "optional_pre_call_checks"
    enabled: list[JsonValue] = ["prompt_caching"]
    reader: TypeAdapter[tuple[list[JsonValue], set[str], dict[str, JsonValue]]] = TypeAdapter(
        tuple[list[JsonValue], set[str], dict[str, JsonValue]],
    )
    for value in (enabled, None, list[JsonValue]()):
        router.update_settings(optional_pre_call_checks=value)
        reference.update_settings(optional_pre_call_checks=value)
        stored = reader.validate_json(router.reader.attributes())[2]
        assert stored[key] == (enabled if value is None else value)
        assert bool(reference.optional_callbacks) == bool(stored[key])
        assert key not in router.get_settings()
        compare_settings(router, reference)


def test_settings_metadata(monkeypatch: pytest.MonkeyPatch, routers: tuple[Router, Peer]) -> None:
    monkeypatch.setenv("LITELLM_ENVIRONMENT", "development")
    info: dict[str, JsonValue] = {"id": "dev", "supported_environments": ["development"]}
    row: dict[str, JsonValue] = {"model_name": "red", "litellm_params": cases.PARAMS,
                                "model_info": info}
    router, reference = Router([deepcopy(row)]), routers[1]
    reference.set_model_list([row])
    for target in (router, reference):
        for action in ("initial", "update", "reset"):
            if action == "update":
                target.update_settings(timeout=5)
            elif action == "reset":
                target.reset()
            assert target.model_names == {"red"}
            assert info.items() <= target.model_list[0]["model_info"].items()
        target.set_model_list([])
        assert (target.model_list, target.model_names) == ([], set())


def test_settings_omitted_lists() -> None:
    assert betterlite.fallbacks is betterlite.context_window_fallbacks is None
    assert betterlite.default_fallbacks is None
    router, reference = Router(), cases.REFERENCE.Router()
    try:
        for target in (router, reference):
            assert all(snapshot(target)[name] is None for name in LISTS)
            target.update_settings(timeout=5)
            assert all(snapshot(target)[name] is None for name in LISTS)
            target.reset()
            assert all(snapshot(target)[name] is None for name in LISTS)
        compare_settings(router, reference)
    finally:
        reference.discard()
    regular = snapshot(Router(fallbacks=[]))
    context = snapshot(Router(context_window_fallbacks=[]))
    assert [regular[key] for key in LISTS] == [[], None]
    assert [context[key] for key in LISTS] == [None, []]


@pytest.mark.usefixtures("provider")
def test_settings_direct_prefix(
    monkeypatch: pytest.MonkeyPatch, routers: tuple[Router, Peer],
) -> None:
    monkeypatch.delenv("OPENAI_BASE_URL", raising=False)
    router, reference = routers
    for target in routers:
        target.set_model_list(deepcopy(cases.RANKED_ROWS))
        target.update_settings(enable_tag_filtering=True)
        target.tag_routing_prefix = "route:"
    call = router.acompletion("pool", PROMPT, metadata={"tags": ["route:deep"]})
    assert hidden(asyncio.run(call), "model_id") == "deep"
    for target in (router, reference):
        target.reset()
        target.set_model_list(deepcopy(cases.RANKED_ROWS))
        assert snapshot(target)["tag_routing_prefix"] == "route:"
        options: dict[str, JsonValue] = {"metadata": {"tags": ["route:deep"]}}
        result = asyncio.run(target.async_get_available_deployment("pool", options))
        assert result["model_info"]["id"] == "deep"
