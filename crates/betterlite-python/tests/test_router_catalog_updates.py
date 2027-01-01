import asyncio
import time
from collections.abc import Iterator
from contextlib import ExitStack
from copy import deepcopy
from typing import Final, TypedDict

import litellm
import pytest
import test_router_catalog as cases
from litellm.exceptions import BadRequestError as ReferenceBadRequest
from litellm.types import router as spec
from opentelemetry.trace import INVALID_SPAN_CONTEXT, NonRecordingSpan
from pydantic import BaseModel, Field, JsonValue, TypeAdapter
from test_model_info import REFERENCE_COST
from test_router_calls import PROMPT, Answer, hidden
from test_router_catalog import LATENCY, MODELS, PARAMS, POOL, REFERENCE, AuthBucket, Peer

import betterlite
from betterlite import Router
from betterlite._completion.arguments import JSON_OBJECT, CallValue, response_format_value
from betterlite._router.settings import CallbackLists
from betterlite.exceptions import BadRequestError
from betterlite.types import router as catalog
from betterlite.types.router import Deployment, RetryPolicy, RouterRateLimitError, RoutingStrategy

Pair = tuple[Router, Peer]
Aliases = dict[str, str | catalog.RouterModelGroupAliasItem]
Row = dict[str, JsonValue]
Snapshot = tuple[list[JsonValue], set[str], Row]
routers, red_pair, provider = cases.routers, cases.red_pair, cases.provider
SPAN: Final = "litellm_parent_otel_span"
REFERENCE_BAD_REQUEST: Final[type[ReferenceBadRequest]] = ReferenceBadRequest
REFERENCE_DEPLOYMENT: Final[type[spec.Deployment]] = spec.Deployment
BAD_ARGS: Final[dict[str, JsonValue]] = {"confidence_threshold_low": 0.8}
LISTS: Final = ("fallbacks", "context_window_fallbacks")
CHAIN: Final[list[JsonValue]] = [{"red": ["blue"]}]
PUBLIC, WRONG = Row(model_group="public"), Row(model_group="wrong")

@pytest.fixture(autouse=False)
def weighted(red_pair: Router, routers: Pair) -> None:
    second = cases.deployment("red", "two", {"access_groups": ["other"]}, model=cases.MINI)
    green = cases.deployment("green", "green-1", {})
    red_pair.add_deployment(green)
    for row in (second, green):
        routers[1].add_deployment(MODELS.Deployment(**row.model_dump(exclude_none=True)))

@pytest.mark.parametrize("package", ["betterlite", "litellm"])
class TestCatalog:
    @pytest.fixture(name="router", autouse=True)
    def configure(self, routers: Pair, package: str) -> Iterator[Router | Peer]:
        ours = package == "betterlite"
        self.router = routers[0] if ours else routers[1]
        self.select = self.router.async_get_available_deployment
        self.pick, self.update = self.router.get_available_deployment, self.router.update_settings
        self.error = RouterRateLimitError if ours else cases.ERRORS.RouterRateLimitError
        self.bad_request = BadRequestError if ours else REFERENCE_BAD_REQUEST
        yield self.router
        del self.router, self.select, self.pick, self.update

    @pytest.mark.parametrize(("params", "metadata", "allowed"), [
        ({}, {}, False), ({"model": "public"}, {}, True), ({}, PUBLIC, True),
        ({"litellm_metadata": PUBLIC}, {}, True), ({"litellm_metadata": PUBLIC}, WRONG, False),
        ({"model": "blue", "litellm_metadata": WRONG}, WRONG, True),
        ({"model": "wrong", "litellm_metadata": PUBLIC}, PUBLIC, False)])
    def test_select_team(self, params: Row, metadata: Row, *, allowed: bool) -> None:
        admin = cases.PROXY_TYPES.UserAPIKeyAuth(user_role="proxy_admin")
        bucket: AuthBucket = {**metadata, "user_api_key_auth": admin}
        options: dict[str, JsonValue | AuthBucket] = {**deepcopy(params), "metadata": bucket}
        assert self.pick("public", request_kwargs=deepcopy(options))["model_info"]["id"] == "blue-2"
        if allowed:
            assert asyncio.run(self.select("public", options))["model_info"]["id"] == "blue-2"
        else:
            with pytest.RaisesExc[ValueError](self.error):
                asyncio.run(self.select("public", options))

    def test_select_team_ambiguity(self) -> None:
        self.router.set_model_list([
            Row(model_name=team, litellm_params=PARAMS.copy(),
                model_info={"id": team, "team_id": team, "team_public_model_name": "public"})
            for team in ("east", "west")])
        admin = cases.PROXY_TYPES.UserAPIKeyAuth(user_role="proxy_admin")
        options: dict[str, JsonValue | AuthBucket] = {"metadata": {"user_api_key_auth": admin}}
        options["model"] = "public"
        # Looking up "public" directly would reject the shared name before the team filter.
        with pytest.RaisesExc[BadRequestError | ReferenceBadRequest](
            self.bad_request, match="'public' matches deployments from multiple teams"):
            asyncio.run(self.select(cases.GPT, deepcopy(options), specific_deployment=True))
        del options["model"]
        with pytest.RaisesExc[ValueError](self.error):
            asyncio.run(self.select(cases.GPT, deepcopy(options), specific_deployment=True))
        options["metadata"] = {"user_api_key_auth": admin, "user_api_key_team_id": "west"}
        options["model"] = "east"
        assert asyncio.run(self.select("public", options))["model_info"]["id"] == "west"

    @pytest.mark.usefixtures("weighted")
    @pytest.mark.parametrize(("models", "team_models", "expected"), [
        (["staff", 7], [], "red-1"), ([], ["staff", 7], "red-1"), ([], [], "two"),
        ([7, "staff"], ["unrelated"], "red-1"), (["staff", 7], ["other", 8], "two"),
        (["staff", 7], ["red"], "two"), (["*", 7], ["staff"], "two"),
        (["staff"], ["all-proxy-models", 7], "two"), (["unrelated", 7], [], "two")])
    def test_select_mixed_grants(self, models: list[str | int], team_models: list[str | int],
                                 expected: str) -> None:
        grants = cases.PROXY_TYPES.UserAPIKeyAuth(models=models, team_models=team_models)
        options: dict[str, AuthBucket] = {"metadata": {"user_api_key_auth": grants},
                                          "_router_weights": {"red": {"two": 1}}}
        sync = self.pick("red", request_kwargs=deepcopy(options))
        result = asyncio.run(self.select("red", options))
        assert sync["model_info"]["id"] == result["model_info"]["id"] == expected

    @pytest.mark.usefixtures("weighted")
    @pytest.mark.parametrize("location", ["root", "metadata", "litellm_metadata", "litellm_params"])
    @pytest.mark.parametrize("asynchronous", [False, True])
    def test_select_parent_span(self, package: str, location: str, *, asynchronous: bool) -> None:
        bucket = {SPAN: (span := NonRecordingSpan(INVALID_SPAN_CONTEXT))}
        options: dict[str, cases.RequestValue] = {**cases.EXCLUDED}
        if location == "root":
            options[SPAN] = span
        else:
            options[location] = {"metadata": bucket} if location == "litellm_params" else bucket
        memo: dict[int, NonRecordingSpan] = {id(span): span}
        original = deepcopy(options, memo)
        requests: tuple[cases.Request, ...] = (cases.EXCLUDED.copy(), options)
        if asynchronous:
            expected, selected = (asyncio.run(self.select("red", data)) for data in requests)
        else:
            expected, selected = (self.pick("red", request_kwargs=data) for data in requests)
        assert (selected, selected["model_info"]["id"]) == (expected, "two")
        if package == "betterlite":
            assert options == original
            assert bucket[SPAN] is span

    def test_select_parent_span_agent(self) -> None:
        self.router.update_settings(enable_tag_filtering=True)
        client = cases.deployment("pool", "client", {}, model=cases.MINI, order=2,
                                  tag_regex=["^User-Agent: catalog/"])
        rows = [deepcopy(cases.RANKED_ROWS[0]), client.model_dump(exclude_none=True)]
        self.router.set_model_list(rows)
        span = NonRecordingSpan(INVALID_SPAN_CONTEXT)
        options: dict[str, AuthBucket] = {"metadata": {SPAN: span, "user_agent": "catalog/1"}}
        assert asyncio.run(self.select("pool", options))["model_info"]["id"] == "client"

    @pytest.mark.parametrize("prefix", ["route:", "os.environ/BLUE:"])
    def test_select_literal_prefix(self, monkeypatch: pytest.MonkeyPatch, prefix: str) -> None:
        monkeypatch.delenv("BLUE", raising=False)
        changes: Row = {} if prefix == "route:" else {"tag_routing_prefix": prefix}
        (router := self.router).update_settings(enable_tag_filtering=True, **changes)
        if not changes:
            router.tag_routing_prefix = prefix
        assert router.tag_routing_prefix == router.get_settings()["tag_routing_prefix"] == prefix
        router.set_model_list(deepcopy(cases.RANKED_ROWS))
        options: dict[str, JsonValue] = {"metadata": {"tags": [f"{prefix}deep"]}}
        assert asyncio.run(self.select("pool", options))["model_info"]["id"] == "deep"

    @pytest.mark.usefixtures("weighted")
    def test_select_alias_weights(self, monkeypatch: pytest.MonkeyPatch) -> None:
        self.update(model_group_alias={"nick": "red"})
        monkeypatch.setitem(betterlite.model_alias_map, "red", "green")
        monkeypatch.setitem(litellm.model_alias_map, "red", "green")
        mapped: Row = {"_router_weights": {"green": {"two": 1}, "red": {"red-1": 1}}}
        assert self.pick("nick", request_kwargs=deepcopy(mapped))["model_info"]["id"] == "two"
        assert asyncio.run(self.select("nick", deepcopy(mapped)))["model_info"]["id"] == "red-1"
        mapped["_excluded_deployment_ids"] = ["red-1", "two"]
        with pytest.RaisesExc[ValueError](self.error) as caught:
            self.pick("nick", request_kwargs=mapped)
        details = cases.LimitDetails.model_validate(caught.value, from_attributes=True)
        assert details.model == "green"

    def test_settings_order(self, router: Router | Peer) -> None:
        router.update_settings(timeout=5)
        router.timeout = direct = 13.5
        with pytest.raises(ValueError, match="bogus"):
            router.update_settings(routing_strategy="bogus", timeout=20)
        assert router.get_settings()["timeout"] == router.timeout == direct
        with pytest.raises(ValueError, match="bogus"):
            router.update_settings(timeout=5, routing_strategy="bogus")
        assert (router.get_settings()["timeout"], router.timeout) == (5, 5)
        router.update_settings(timeout=-0.5)
        assert router.timeout == router.get_settings()["timeout"] == 0

    def reject_lar1(self) -> None:
        before = (router := self.router).get_settings()
        with pytest.raises(ValueError, match="threshold"):
            self.update(routing_strategy="lar1", routing_strategy_args=BAD_ARGS, timeout=20)
        assert router.get_settings() == before
        assert before["routing_strategy"] == router.routing_strategy == "simple-shuffle"
        assert before["routing_strategy_args"] == router.routing_strategy_args == {}
        assert (router.timeout, before["timeout"]) == (5, 5)

    def test_settings_init_order(self, router: Router | Peer) -> None:
        router.update_settings(timeout=5)
        self.reject_lar1()
        with pytest.raises(ValueError, match=r"bad|timeout"):
            self.update(routing_strategy=LATENCY, timeout="bad", routing_strategy_args={"ttl": 17})
        assert router.routing_strategy_args == {}
        assert (router.timeout, router.get_settings()["timeout"]) == (5, 5)
        self.assert_latency(17)

    def test_settings_live_strategy(self) -> None:
        self.router.update_settings(timeout=5, routing_strategy="lar1")
        self.router.routing_strategy = "simple-shuffle"
        self.reject_lar1()

    @pytest.mark.parametrize("direct", [True, False])
    def test_settings_leave_lar1(self, router: Router | Peer, *, direct: bool) -> None:
        if direct:
            router.update_settings(routing_strategy="lar1")
            router.routing_strategy = "simple-shuffle"
            router.update_settings(routing_strategy_args=BAD_ARGS)
        else:
            router.routing_strategy, router.routing_strategy_args = "lar1", BAD_ARGS.copy()
            router.update_settings(routing_strategy="simple-shuffle")
        view = router.get_settings()
        assert view["routing_strategy"] == router.routing_strategy == "simple-shuffle"
        assert view["routing_strategy_args"] == router.routing_strategy_args == BAD_ARGS

    def test_settings_missing_timeout(self) -> None:
        del self.router.timeout
        assert "timeout" not in self.router.get_settings()
        self.router.update_settings(num_retries=(retries := 5))
        assert "timeout" not in self.router.get_settings()
        assert self.router.get_settings()["num_retries"] == retries
        with pytest.raises(AttributeError):
            _ = self.router.timeout

    def test_settings_cooldown_error(self, router: Router | Peer, package: str) -> None:
        router.update_settings(timeout=5)
        router.timeout = 13.5
        before = router.get_settings()
        with (pytest.raises(ValueError, match="cooldown_time")
              if package == "betterlite" else pytest.raises(TypeError)):
            self.update(routing_strategy=LATENCY, cooldown_time=None, timeout=20, max_retries=2)
        self.assert_latency(3600)
        after = router.get_settings()
        assert after["cooldown_time"] == router.cooldown_time == before["cooldown_time"]
        assert (after["timeout"], router.timeout) == (13.5, 13.5)
        with pytest.raises(AttributeError):
            _ = router.max_retries
        assert "max_retries" not in after

    def assert_latency(self, ttl: int, percentile: float | None = None,
                       *, supplied: float | None = None) -> None:
        if supplied is not None:
            assert self.router.routing_strategy_args == {"ttl": supplied}
        view = self.router.get_settings()
        assert self.router.routing_strategy == view["routing_strategy"] == LATENCY
        assert view["routing_strategy_args"] == Row(
            ttl=ttl, lowest_latency_buffer=0, max_latency_list_size=10, ttft_percentile=percentile)

    @pytest.fixture(autouse=False)
    def latency(self) -> Router | Peer:
        self.router.update_settings(routing_strategy=LATENCY, routing_strategy_args={"ttl": 10})
        self.assert_latency(10)
        return self.router

    def test_settings_restore_args(self, latency: Router | Peer) -> None:
        with pytest.raises(ValueError, match=r"Invalid routing_strategy: 'bogus'\. Valid options"):
            latency.update_settings(routing_strategy_args={"ttl": 42}, routing_strategy="bogus")
        self.assert_latency(10, supplied=42)

    @pytest.mark.parametrize("direct", [True, False])
    def test_settings_reapply_args(self, router: Router | Peer, *, direct: bool) -> None:
        if direct:
            router.routing_strategy = "lar1"
        else:
            router.update_settings(routing_strategy="lar1")
        with pytest.raises(ValueError, match="threshold"):
            router.update_settings(routing_strategy_args=BAD_ARGS, timeout=20)
        view = router.get_settings()
        assert view["routing_strategy_args"] == router.routing_strategy_args == BAD_ARGS
        assert (router.timeout, view["timeout"]) == (20, 20)

    @pytest.mark.parametrize("args", [None, {"ttl": 42, "ttft_percentile": 1.5}])
    def test_settings_bad_percentile(self, latency: Router | Peer, args: Row | None) -> None:
        latency.update_settings(routing_strategy_args=args)
        assert latency.routing_strategy_args == args
        self.assert_latency(10)

    @pytest.mark.parametrize("size", [-1, 0, 1, 2**32 - 1, 2**32, 2**32 + 1])
    def test_settings_latency_size(self, latency: Router | Peer, size: int) -> None:
        args: dict[str, JsonValue] = {"ttl": 20, "max_latency_list_size": size}
        latency.update_settings(routing_strategy_args=args)
        assert latency.routing_strategy_args == args
        expected = {**args, "lowest_latency_buffer": 0, "ttft_percentile": None}
        assert latency.get_settings()["routing_strategy_args"] == expected
        latency.update_settings(routing_strategy="simple-shuffle")
        fresh: dict[str, JsonValue] = {**args, "ttl": 30}
        latency.update_settings(routing_strategy=LATENCY, routing_strategy_args=fresh)
        assert latency.routing_strategy_args == fresh
        assert latency.get_settings()["routing_strategy_args"] == {**expected, "ttl": 30}

    def test_settings_no_selector(self, router: Router | Peer) -> None:
        router.routing_strategy = LATENCY
        router.update_settings(routing_strategy_args={"ttl": 10})
        view = router.get_settings()
        assert view["routing_strategy"] == LATENCY
        assert view["routing_strategy_args"] == router.routing_strategy_args == {"ttl": 10}

    @pytest.mark.parametrize("shadow", [False, True])
    def test_settings_lar1_selector(self, latency: Router | Peer, *, shadow: bool) -> None:
        groups: list[JsonValue] = [cases.PRIORITY.model_dump()]
        if shadow:
            latency.update_settings(routing_groups=groups)
        latency.update_settings(routing_strategy="lar1")
        assert latency.get_settings()["routing_strategy_args"] == {"ttl": 10}
        if shadow:
            latency.update_settings(model_group_alias={"pool": "red"})
        latency.routing_strategy = LATENCY
        self.assert_latency(10)
        if not shadow:
            latency.update_settings(routing_strategy_args={"ttft_percentile": 1.5})
            self.assert_latency(10)
        latency.update_settings(routing_strategy_args={"ttl": 20})
        self.assert_latency(20, supplied=20)
        if shadow:
            view = latency.get_settings()
            assert (view["model_group_alias"], view["routing_groups"]) == ({"pool": "red"}, groups)
            with pytest.raises(ValueError, match="Priority"):
                latency.update_settings(routing_groups=groups)
            self.assert_latency(20)

    @pytest.mark.parametrize("strategy", ["simple-shuffle", "least-busy", "cost-based-routing",
        "provider-budget-routing", cases.USAGE, "usage-based-routing-v2"])
    def test_settings_switch_selector(self, latency: Router | Peer, strategy: str) -> None:
        if strategy in (cases.USAGE, "usage-based-routing-v2"):
            with pytest.raises(TypeError, match="mapping"):
                latency.update_settings(routing_strategy=strategy, routing_strategy_args=None)
            view = latency.get_settings()
            assert latency.routing_strategy == LATENCY
            assert view["routing_strategy_args"] == latency.routing_strategy_args == {"ttl": 10}
        else:
            latency.update_settings(routing_strategy=strategy, routing_strategy_args=None)
            assert latency.get_settings()["routing_strategy"] == strategy
            latency.routing_strategy = LATENCY
        latency.update_settings(routing_strategy_args={"ttl": 20})
        assert latency.get_settings()["routing_strategy_args"] == {"ttl": 20}

    @pytest.mark.parametrize("percentile", [0.0, 1.5])
    def test_settings_reinit_latency(self, latency: Router | Peer, percentile: float) -> None:
        latency.update_settings(timeout=5)
        latency.routing_strategy = "simple-shuffle"
        before = latency.get_settings()
        cfg: Row = {"ttft_percentile": percentile}
        with pytest.raises(ValueError, match="ttft_percentile"):
            latency.update_settings(routing_strategy=LATENCY, routing_strategy_args=cfg, timeout=20)
        assert latency.get_settings() == before
        assert latency.routing_strategy == "simple-shuffle"
        assert latency.routing_strategy_args == {"ttl": 10}
        assert (latency.timeout, before["timeout"]) == (5, 5)
        self.update(routing_strategy=LATENCY, routing_strategy_args={"ttft_percentile": 1})
        self.assert_latency(3600, 1)

    @pytest.mark.parametrize("kind", [LATENCY, cases.USAGE, "usage-based-routing-v2"])
    def test_settings_null_init(self, router: Router | Peer, kind: str) -> None:
        router.update_settings(timeout=5)
        before = router.get_settings()
        with pytest.raises(TypeError, match="mapping"):
            router.update_settings(routing_strategy=kind, routing_strategy_args=None, timeout=20)
        assert (router.get_settings(), router.routing_strategy_args) == (before, {})
        assert (router.routing_strategy, router.timeout) == ("simple-shuffle", 5)
        router.update_settings(routing_strategy=kind, timeout=20)
        assert (router.routing_strategy, router.timeout) == (kind, 20)
        if kind == LATENCY:
            self.assert_latency(3600)

    def test_settings_direct_enum(self, latency: Router | Peer, routers: Pair) -> None:
        routers[0].routing_strategy = RoutingStrategy.LATENCY_BASED
        routers[1].routing_strategy = spec.RoutingStrategy.LATENCY_BASED
        assert latency.get_settings()["routing_strategy_args"] == {"ttl": 10}
        latency.update_settings(routing_strategy=LATENCY)
        self.assert_latency(3600, supplied=10)

    def test_settings_latency_args(self, latency: Router | Peer) -> None:
        latency.routing_strategy_args = Row(ttl=42)
        self.assert_latency(10, supplied=42)
        for ttl, effective in ((42.0, 10), (60, 60)):
            latency.update_settings(routing_strategy_args={"ttl": ttl})
            self.assert_latency(effective, supplied=ttl)

    def test_settings_args_baseline(self, router: Router | Peer) -> None:
        router.update_settings(routing_strategy_args={"ttl": 10})
        router.update_settings(routing_strategy=LATENCY)
        self.assert_latency(3600)
        router.routing_strategy_args = Row(ttl=42)
        router.update_settings(routing_strategy_args={"ttl": 10})
        self.assert_latency(10, supplied=10)

    def test_settings_enum_strategy(self, latency: Router | Peer, routers: Pair) -> None:
        args: Row = {"routing_strategy_args": {"ttl": 42}}
        latency.routing_strategy_args = Row(ttl=42)
        routers[0].update_settings(routing_strategy=RoutingStrategy.LATENCY_BASED, **args)
        routers[1].update_settings(routing_strategy=spec.RoutingStrategy.LATENCY_BASED, **args)
        self.assert_latency(10, supplied=42)

    @pytest.mark.parametrize("replacement", [None, list[JsonValue]()])
    def test_settings_replace_priority(self, replacement: list[JsonValue] | None) -> None:
        groups: list[JsonValue] = [cases.PRIORITY.model_dump(exclude_none=True)]
        self.router.update_settings(routing_groups=groups)
        self.router.update_settings(model_group_alias={"pool": "red"}, routing_strategy=LATENCY,
                                    routing_groups=replacement)
        view = self.router.get_settings()
        assert view["model_group_alias"] == self.router.model_group_alias == {"pool": "red"}
        assert view["routing_groups"] == []

    @pytest.mark.parametrize(("field", "other"), [LISTS, (LISTS[1], LISTS[0])])
    def test_settings_clear_fallbacks(self, field: str, other: str) -> None:
        self.router.update_settings(fallbacks=CHAIN, context_window_fallbacks=CHAIN)
        for value in (None, list[JsonValue]()):
            self.router.update_settings(**{field: value})
            assert [self.router.get_settings()[key] for key in (field, other)] == [value, CHAIN]

    @pytest.mark.parametrize("field", LISTS)
    def test_settings_direct_lists(self, router: Router | Peer, field: str) -> None:
        router.update_settings(**{field: None})
        assert router.get_settings()[field] is None
        for value in (list[JsonValue](), CHAIN):
            if field == LISTS[0]:
                router.fallbacks = value
            else:
                router.context_window_fallbacks = value
            router.reset()
            router.update_settings(timeout=5)
            current = router.fallbacks if field == LISTS[0] else router.context_window_fallbacks
            view = router.get_settings()
            assert view[field] == current == value
            assert view[LISTS[1] if field == LISTS[0] else LISTS[0]] is None

@pytest.fixture(autouse=False)
def prefixed(monkeypatch: pytest.MonkeyPatch, routers: Pair) -> Pair:
    monkeypatch.delenv("OPENAI_BASE_URL", raising=False)
    router = Router(deepcopy(cases.RANKED_ROWS), num_retries=0)
    (reference := routers[1]).set_model_list(deepcopy(cases.RANKED_ROWS))
    for target in (router, reference):
        target.update_settings(enable_tag_filtering=True, tag_routing_prefix="previous:")
        target.tag_routing_prefix = "route:"
    call = router.acompletion("pool", PROMPT, metadata={"tags": ["route:deep"]})
    assert hidden(asyncio.run(call), "model_id") == "deep"
    return router, reference

@pytest.mark.usefixtures("provider")
def test_select_completion_prefix(prefixed: Pair) -> None:
    options: Row = {"metadata": {"tags": ["route:deep"]}}
    expected = asyncio.run(prefixed[1].async_get_available_deployment("pool", options))
    assert expected["model_info"]["id"] == "deep"

def test_settings_defaults(monkeypatch: pytest.MonkeyPatch) -> None:
    cooldown_seconds, fails = 17, 8
    monkeypatch.setenv("DEFAULT_COOLDOWN_TIME_SECONDS", str(cooldown_seconds))
    monkeypatch.delenv("REQUEST_TIMEOUT", raising=False)
    with cases.router_defaults(fails):
        router = Router()
    assert router.get_settings()["allowed_fails"] == router.allowed_fails == fails
    assert router.get_settings()["cooldown_time"] == router.cooldown_time == cooldown_seconds
    router.set_model_list([])
    assert (router.allowed_fails, router.cooldown_time) == (fails, cooldown_seconds)

@pytest.mark.parametrize("direct", [13.5, None])
def test_settings_reset(routers: Pair, direct: float | None) -> None:
    router = cases.EarlyReader(timeout=5, retry_policy=RetryPolicy(DefaultRetries=1))
    (reference := routers[1]).update_settings(timeout=5, retry_policy={"DefaultRetries": 1})
    assert router.early["retry_policy"] is not None
    betterlite.update_cache(type="local")
    router.cache.set_cache("saved", "value")
    assert router.cache.get_cache("saved") == "value"
    betterlite.success_callback, betterlite.failure_callback = ["sentry"], ["sentry"]
    for target in (router, reference):
        target.timeout, target.routing_strategy_args = direct, Row(ttl=42)
        target.reset()
    assert betterlite.success_callback == betterlite.failure_callback == []
    assert betterlite.cache is None
    assert JSON_OBJECT.validate_json(router.reader.get_settings())["retry_policy"] is None
    assert router.cache.get_cache("saved") is None
    for edit in (False, True):
        if edit:
            router.set_model_list([])
            reference.set_model_list([])
        cases.compare_settings(router, reference)
        view = router.get_settings()
        assert view["retry_policy"] is router.retry_policy is None
        assert view["routing_strategy_args"] == router.routing_strategy_args == {"ttl": 42}
        assert (view["timeout"], router.timeout) == (direct, direct)

def test_settings_async_callbacks() -> None:
    router = Router()
    before = CallbackLists.model_validate(betterlite, from_attributes=True)
    with ExitStack() as cleanup:
        for callbacks in (before.success, before.failure):
            cleanup.callback(callbacks.extend, callbacks.copy())
            cleanup.callback(callbacks.clear)
            callbacks[:] = ["sentry"]
        router.reset()
        after = CallbackLists.model_validate(betterlite, from_attributes=True)
        assert after.success == after.failure == []

def test_settings_models(routers: Pair) -> None:
    router, peer = routers
    policy = RetryPolicy(DefaultRetries=2)
    router.update_settings(routing_groups=[POOL], model_group_retry_policy={"red": policy})
    peer.update_settings(routing_groups=[MODELS.RoutingGroup(**POOL.model_dump())],
                         model_group_retry_policy={"red": MODELS.RetryPolicy(DefaultRetries=2)})
    cases.compare_settings(router, peer)
    assert router.model_group_retry_policy == {"red": policy}
    assert policy.model_dump() == peer.model_group_retry_policy["red"].model_dump()
    router.model_group_retry_policy = {"red": RetryPolicy(DefaultRetries=1)}
    peer.model_group_retry_policy = {"red": MODELS.RetryPolicy(DefaultRetries=1)}
    assert router.get_settings()["model_group_retry_policy"] == router.model_group_retry_policy
    changes: Row = {"model_group_alias": {"nick": "red"}, "routing_strategy_args": {"ttl": 80},
                    "enable_tag_filtering": True, "enable_weighted_failover": True,
                    "tag_routing_prefix": "route:"}
    router.update_settings(**changes)
    peer.update_settings(**changes)
    cases.compare_settings(router, peer)
    assert router.model_group_alias == peer.model_group_alias
    assert router.routing_strategy_args == peer.routing_strategy_args
    assert router.enable_tag_filtering == peer.enable_tag_filtering
    assert router.enable_weighted_failover == peer.enable_weighted_failover
    assert router.tag_routing_prefix == peer.tag_routing_prefix
    router.reset()
    peer.reset()
    cases.compare_settings(router, peer)
    assert (router.enable_tag_filtering, router.enable_weighted_failover) == (True, True)
    assert router.model_group_retry_policy == {"red": RetryPolicy(DefaultRetries=1)}

def listings(pair: Pair, **changes: JsonValue) -> list[str]:
    for target in pair if changes else ():
        target.update_settings(**deepcopy(changes))
    cases.compare_catalog(*pair)
    return pair[0].get_model_names()

def test_settings_alias_order(routers: Pair) -> None:
    aliases: Row = {"zeta": "red", "alpha": "red"}
    assert listings(routers, model_group_alias=aliases)[:3] == [*aliases, "red"]
    assert listings(routers, routing_groups=cases.SHUFFLE)[:4] == [*aliases, "pool", "red"]

def test_settings_alias_collision(routers: Pair) -> None:
    assert listings(routers, model_group_alias={"blue": "red"}) == ["blue", "red", "blue"]
    assert routers[0].get_model_list("blue") == routers[1].get_model_list("blue")

def test_settings_direct_alias(routers: Pair) -> None:
    listings(routers, model_group_alias={"old": "red"})
    aliases = Aliases(green="red")
    routers[0].model_group_alias, routers[1].model_group_alias = aliases, {"green": "red"}
    assert listings(routers, timeout=5) == ["green", "red", "blue"]
    aliases["yellow"] = routers[1].model_group_alias["yellow"] = "red"
    assert listings(routers) == ["green", "yellow", "red", "blue"]
    routers[0].model_group_alias, routers[1].model_group_alias = {}, {}
    assert listings(routers, timeout=8) == ["red", "blue"]

@pytest.mark.parametrize("initial", [5, 13.5])
def test_settings_rejected_timeout(initial: float) -> None:
    router = cases.EarlyReader(timeout=initial, retry_policy=RetryPolicy(DefaultRetries=1))
    with pytest.raises(ValueError, match="timeout is a negative number of seconds: -1"):
        router.update_settings(timeout=-1)
    assert router.writes == []
    assert JSON_OBJECT.validate_json(router.reader.get_settings()) == router.early
    router.update_settings(num_retries=5)
    router.reset()
    assert (router.timeout, router.num_retries, router.retry_policy) == (initial, 5, None)
    expected = {**router.early, "num_retries": 5, "retry_policy": None}
    assert JSON_OBJECT.validate_json(router.reader.get_settings()) == expected

def test_settings_prefix_write() -> None:
    (router := cases.EarlyReader(timeout=5)).timeout = 13.5
    router.tag_routing_prefix = "route:"
    assert router.writes == [[["tag_routing_prefix", "route:"]]]
    expected = {**router.early, "tag_routing_prefix": "route:"}
    assert JSON_OBJECT.validate_json(router.reader.get_settings()) == expected
    assert (router.timeout, router.get_settings()["tag_routing_prefix"]) == (13.5, "route:")

def test_settings_invalid_alias(routers: Pair) -> None:
    (router := routers[0]).update_settings(model_group_alias={"old": "red"})
    with pytest.raises(ValueError, match="model_group_alias"):
        router.update_settings(model_group_alias={"bad": 7})
    router.update_settings(timeout=5)
    router.set_model_list([])
    assert router.model_group_alias == router.get_settings()["model_group_alias"] == {"old": "red"}
    assert (router.timeout, router.model_list) == (5, [])

def test_settings_pre_checks(routers: Pair) -> None:
    router, reference = cases.EarlyReader(), routers[1]
    key = "optional_pre_call_checks"
    enabled: list[JsonValue] = ["prompt_caching"]
    reader: TypeAdapter[Snapshot] = TypeAdapter(Snapshot)
    for value in (enabled, None, list[JsonValue]()):
        router.update_settings(optional_pre_call_checks=value)
        reference.update_settings(optional_pre_call_checks=value)
        assert router.writes.pop() == [[key, value]]
        stored = reader.validate_json(router.reader.attributes())[2]
        assert stored[key] == (enabled if value is None else value)
        assert bool(reference.optional_callbacks) == bool(stored[key])
        assert key not in router.get_settings()
        cases.compare_settings(router, reference)

ENV, PROD = "supported_environments", "production"
NICK: Final[Row] = {"nick": "red"}
EXPANDED: Final[Row] = {**PARAMS, "organization": ["east", "west"], "aws_session_tags": []}

def entry(name: str, *extra: str, model: str = cases.GPT, restricted: bool = True,
          **info: JsonValue) -> Row:
    return {"model_name": name, "litellm_params": {**PARAMS, "model": model},
            "model_info": {ENV: ["development", *extra], **info} if restricted else info}

class ModelId(TypedDict):
    id: str

class Patterns(BaseModel):
    patterns: dict[str, list[Row]]

class Indexes(BaseModel):
    ids: dict[str, int] = Field(alias="model_id_to_deployment_index_map")
    names: dict[str, list[int]] = Field(alias="model_name_to_deployment_indices")
    teams: dict[tuple[str, str], list[int]] = Field(alias="team_model_to_deployment_indices")
    team_public_model_names: frozenset[str]
    team_pattern_routers: dict[str, Patterns]

def submit(pair: Pair, row: Row, *, action: str = "upsert", changed: bool = True) -> None:
    ours = pair[0].add_deployment if action == "add" else pair[0].upsert_deployment
    theirs = pair[1].add_deployment if action == "add" else pair[1].upsert_deployment
    result = ours(Deployment.model_validate(deepcopy(row)))
    expected = theirs(MODELS.Deployment(**deepcopy(row)))
    assert (result is not None) == changed == (expected is not None)
    if result is not None and expected is not None:
        assert result.model_dump() == expected.model_dump()

class TestMetadata:
    @pytest.fixture(autouse=True)
    def prepare(self, monkeypatch: pytest.MonkeyPatch) -> Iterator[None]:
        monkeypatch.setenv("LITELLM_ENVIRONMENT", "development")
        self.red, self.blue = deepcopy(cases.DEVELOPMENT_ROWS)
        self.shared = entry("blue", PROD, id="dev")
        with ExitStack() as self.cleanup:
            self.cleanup.callback((costs := REFERENCE_COST.model_cost).update, deepcopy(costs))
            self.cleanup.callback(costs.clear)
            yield
        del self.router, self.peer, self.pair

    def load(self, *rows: Row, **settings: JsonValue) -> Pair:
        self.pair = Router(deepcopy(rows)), REFERENCE.Router(deepcopy(list(rows)))
        self.router, self.peer = self.pair
        self.cleanup.callback(self.peer.discard)
        for target in self.pair:
            target.update_settings(**deepcopy(settings))
        assert self.router.model_list == self.peer.model_list
        return self.pair

    def listed(self, name: str | None = None, team: str | None = None) -> list[Row]:
        rows = self.router.get_model_list(name, team)
        assert rows == self.peer.get_model_list(name, team)
        indexes = Indexes.model_validate(self.router, from_attributes=True)
        assert indexes == Indexes.model_validate(self.peer, from_attributes=True)
        return [JSON_OBJECT.validate_python(row["model_info"]) for row in rows]

    @pytest.mark.parametrize("include_inactive", [False, True])
    def test_settings_metadata(self, *, include_inactive: bool) -> None:
        red = entry("red", id="dev", team_id=None, blocked=False)
        self.blue["model_info"] = {"id": "prod", ENV: [PROD]}
        pair = self.load(*([red, self.blue] if include_inactive else [red]), model_group_alias=NICK)
        for action in ("initial", "update", "reset"):
            for target in pair:
                if action == "update":
                    target.update_settings(timeout=5)
                elif action == "reset":
                    target.reset()
                assert target.model_names == ({"red", "blue"} if include_inactive else {"red"})
            assert self.router.model_list == self.peer.model_list
            info = self.router.model_list[0]["model_info"]
            assert self.listed() == self.listed("red") * 2 == self.listed("nick") * 2 == [info] * 2
            assert (info["id"], info[ENV], "team_id" in info) == ("dev", ["development"], False)
            assert info["blocked"] is False
        for target in pair:
            target.set_model_list([])
            assert (target.model_list, target.model_names) == ([], set())

    def test_settings_duplicate_ids(self) -> None:
        pair = self.load(entry("red"), self.blue, entry("red", PROD), model_group_alias=NICK)
        first, last = self.listed("red")
        assert first["id"] == last["id"]
        assert (first[ENV], last[ENV]) == (["development"], ["development", PROD])
        for remove in (False, True):
            if remove:
                assert all(target.delete_deployment("other") is not None for target in pair)
            assert self.listed()[:2] == self.listed("nick") == [first, last]
            assert self.indexed(str(last["id"]))[0].model_info.model_dump(exclude_none=True) == last
        for target in pair:
            target.set_model_list([Row(model_name="red", model_info={"id": "dev", ENV: [env]},
                litellm_params={**PARAMS, "aws_session_tags": [{"Key": "env", "Value": env}]})
                for env in (PROD, "development")])
        tags = self.indexed("dev")[0].litellm_params.aws_session_tags
        assert (len(self.listed("nick")), tags) == (1, [{"Key": "env", "Value": "development"}])

    def test_settings_tag_ids(self, monkeypatch: pytest.MonkeyPatch) -> None:
        monkeypatch.setenv("ROUTER_MODEL", cases.MINI)
        params = catalog.LiteLLM_Params.model_validate(PARAMS)
        params.aws_session_tags = ({"Key": "env", "Value": "dev"},)
        rows = (("json", cases.MINI), ("python", cases.MINI), ("python", "os.environ/ROUTER_MODEL"))
        for target in (pair := self.load(self.blue)):
            target.set_model_list([Row(model_name="blue", litellm_params={**params.model_dump(
                mode=mode, exclude_unset=True), "model": model}) for mode, model in rows])
        as_list, direct, indirect = self.listed()
        assert as_list["id"] != direct["id"] == indirect["id"]
        self.indexed(str(as_list["id"]))
        self.indexed(str(direct["id"]))
        for target in pair:
            target.set_model_list([Row(model_name="blue", litellm_params=params.model_copy(
                update=dict[str, CallValue](response_format=fmt)).model_dump(exclude_unset=True))
                for fmt in (Answer, response_format_value(Answer))])
        first, second = ids = self.peer.get_model_ids()
        assert self.router.get_model_ids() == ids != [second, first]
        typed, schema = (self.indexed(key)[0].model_dump(exclude_none=True) for key in ids)
        assert [typed, schema] == self.router.get_model_list() == self.peer.get_model_list()
        for source in (schema, typed):
            edit: Row = {**typed, "litellm_params": source["litellm_params"]}
            submit(pair, edit)
            assert [item["id"] for item in self.listed()] == [second, first]
            submit(pair, edit, changed=False)

    def test_settings_formats(self, monkeypatch: pytest.MonkeyPatch) -> None:
        monkeypatch.setenv("SPEECH_FMT", "mp3")
        monkeypatch.delenv("MISSING_FMT", raising=False)
        formats = ("os.environ/SPEECH_FMT", "os.environ/MISSING_FMT", "wav")
        for target in (pair := self.load(self.red)):
            target.set_model_list([Row(model_name="red", litellm_params={
                **PARAMS, "response_format": value}) for value in formats])
        assert len(self.listed()) == len(formats)
        for row in self.router.get_model_list():
            submit(pair, row, changed=False)
        params = dict[str, CallValue](PARAMS, response_format=Answer)
        typed = catalog.LiteLLM_Params.model_validate(params).model_dump(exclude_none=True)
        submit(pair, {**self.blue, "litellm_params": typed}, action="add")
        assert self.indexed("other")[0].model_info.id == self.listed()[-1]["id"]
        for target in pair:
            target.set_model_list(target.get_model_list())
        typed["response_format"] = response_format_value(Answer)
        submit(pair, {**self.blue, "litellm_params": typed})

    @pytest.mark.parametrize("lookup", ["nick", "team", "group"])
    def test_settings_shared_id(self, lookup: str) -> None:
        if lookup == "team":
            self.load(entry("blue", team_id="east"), entry("blue", PROD, team_id="west"))
            first, last = self.listed()
            assert (first["id"], self.listed("blue", "west")) == (last["id"], [last])
        else:
            alias = Row(model="pool", hidden=False) if (group := lookup == "group") else "blue"
            groups: JsonValue = [{**POOL.model_dump(), "models": ["blue"]}] if group else []
            aliases: Row = {"nick": alias, "hide": {"model": "blue", "hidden": True}}
            self.load(self.red, self.shared, routing_groups=groups, model_group_alias=aliases)
            assert self.listed()[:1] == self.listed("nick") == self.listed("hide")

    def test_team_alias_collision(self) -> None:
        local = entry("private", "staging", id="dev", team_id="team", team_public_model_name="red")
        self.load(self.red, self.shared, local, model_group_alias={"red": "blue"})
        assert self.listed("red", "team") == self.listed("private") + self.listed("blue")

    @pytest.mark.parametrize(("pattern", "model", "result"), [
        ("blue-*", "openai/*", "openai/chat"), ("*-*", "openai/*/*", "openai/blue/chat"),
        ("*-*", "openai/*", "blue-chat"), ("blue-*", cases.GPT, cases.GPT)])
    def test_pattern_source(self, pattern: str, model: str, result: str) -> None:
        self.load(entry("red-*", id="dev"), entry(pattern, PROD, id="dev", model=model))
        before = deepcopy(self.router.model_list)
        assert self.listed("blue-chat") == [before[1]["model_info"]]
        (row,) = self.router.get_model_list("blue-chat")
        assert (row["model_name"], self.router.model_list) == ("blue-chat", before)
        assert JSON_OBJECT.validate_python(row["litellm_params"])["model"] == result

    @pytest.mark.parametrize("early", ["*", "*-chat", "*at*at"])
    @pytest.mark.parametrize("late", ["blue-*", "bl**"])
    def test_pattern_specificity(self, early: str, late: str) -> None:
        self.load(entry(early, id="x"), entry(late, PROD, id="x"), entry(late, "staging", id="x"))
        tied, rows = (early, late) == ("*-chat", "blue-*"), self.listed()
        assert self.listed("blue-chat") == (rows[:1] if tied else rows[1:])
        assert self.listed("blue-\n-chat") == rows[1:]

    def test_pattern_long_name(self) -> None:
        router, _ = self.load(entry("*a*a*b", id="x"), entry("a*aa", PROD, id="x"))
        start, limit = time.monotonic(), 2
        (row,) = router.get_model_list("a" * 2048 + "!")
        assert time.monotonic() - start < limit
        assert row["model_info"] == router.model_list[1]["model_info"]

    def test_team_pattern_source(self) -> None:
        self.load(entry("blue-*", id="x"),
                  entry("all", PROD, id="x", team_id="team", team_public_model_name="*"),
                  entry("hit", "staging", id="x", team_id="team", team_public_model_name="blue-c*"),
                  entry("other", PROD, id="x", team_id="else", team_public_model_name="blue-chat*"))
        row, _, hit, _ = self.listed()
        assert (self.listed("blue-chat"), self.listed("blue-chat", "team")) == ([row], [row, hit])

    @pytest.mark.parametrize(("base", "best"), [("**", "gpt-*"), ("gpt-*", "g**")])
    def test_pattern_edits(self, base: str, best: str) -> None:
        broad = entry(f"openai/{base}", id="b", team_id="west", team_public_model_name="public")
        router, _ = self.load(self.red, broad)
        for team in ("east", "west"):
            row = entry(f"openai/{best}", PROD, id="dev", team_id=team, team_public_model_name="h*")
            submit(self.pair, row)
            assert self.listed("gpt-4o") == self.listed("hit", team) == self.listed()[1:]
        assert all(target.delete_deployment("dev") is not None for target in self.pair)
        assert router.provider_default_deployment_ids == ["b"]
        assert self.listed("gpt-4o") == self.listed() == self.listed(f"openai/{base}")
        submit(self.pair, entry("internal", PROD, id="local", team_id="west",
                                team_public_model_name="openai/gpt-*"))
        assert self.listed("gpt-4o", "west") == self.listed("gpt-4o") + self.listed("internal")
        router.set_model_list([entry("*", id="dev")])
        assert router.provider_default_deployment_ids == ["dev"]
        for revision in range(10):
            assert router.upsert_deployment(cases.deployment(f"{revision}*", "dev", {})) is not None
        assert router.provider_default_deployment_ids == ["dev"]
        assert router.delete_deployment("dev") is not None
        assert router.provider_default_deployment_ids == []

    @pytest.mark.parametrize("reverse", [False, True])
    @pytest.mark.parametrize("group", [POOL, cases.PRIORITY])
    def test_group_member_order(self, group: catalog.RoutingGroup, *, reverse: bool) -> None:
        outer: Row = {**POOL.model_dump(), "group_name": "outer", "models": ["pool"]}
        groups: list[JsonValue] = [outer, group.model_dump()]
        self.load(entry("red", id="dev", access_groups=["staff"]), routing_groups=(
            groups[::-1] if reverse else groups), model_group_alias={"nick": "pool"})
        nick, pool, red = self.listed()
        assert (self.listed("outer"), red.pop("access_groups")) == ([], ["staff"])
        assert self.listed("pool") == self.listed("nick") == [nick] == [pool] == [red]

    def cache_group(self, *, replace: bool) -> tuple[Pair, list[Row]]:
        rows = [self.red, entry("blue", PROD, id="other")]
        ours, peer = self.load(*(rows[::-1] if replace else rows), routing_groups=cases.SHUFFLE)
        for target in self.pair:
            if replace:
                target.set_model_list(deepcopy(rows))
            else:
                assert target.get_model_names() == ["pool", "red", "blue"]
        ours.model_group_alias, peer.model_group_alias = Aliases(pool="blue"), {"pool": "blue"}
        assert ours.get_model_names() == peer.get_model_names() == ["pool", "pool", "red", "blue"]
        alias, pool, red, blue = before = self.listed()
        assert (alias, pool) == (blue, red)
        return self.pair, before

    @pytest.mark.parametrize("invalidate", ["edit", "rebuild"])
    def test_settings_cached_group(self, invalidate: str) -> None:
        pair, before = self.cache_group(replace=False)
        for target in pair:
            assert target.delete_deployment("missing") is None
            assert target.get_model_names() == ["pool", "pool", "red", "blue"]
        assert self.listed() == before
        for target in pair:
            target.reset()
        assert (self.listed("pool"), self.listed()) == (before[:1], before)
        for target in pair:
            if invalidate == "edit":
                target.delete_deployment("dev")
            else:
                target.update_settings(routing_groups=[])
            assert target.get_model_names().count("pool") == 1
        self.listed()

    def test_settings_group_on_replace(self) -> None:
        self.cache_group(replace=True)
        assert self.listed("pool") == self.listed("blue")

    def test_shared_id_reinsert(self) -> None:
        pair = self.load(self.red, self.shared, model_group_alias=NICK)
        assert self.indexed("dev")[0].model_name == "blue"
        for target in pair:
            assert target.delete_deployment("dev") is not None
            assert target.get_deployment("dev") is None
        (red,) = self.listed("red")
        submit(pair, self.red)
        assert self.indexed("dev")[0].model_name == "red"
        assert self.listed() == self.listed("red") * 2 == self.listed("nick") * 2 == [red] * 4
        assert self.router.get_model_names() == ["nick", "nick", "red", "red"]

    def indexed(self, key: str) -> tuple[Deployment, cases.Dumpable]:
        ours, peer = self.router.get_deployment(key), self.peer.get_deployment(key)
        assert ours is not None
        assert peer is not None
        info = REFERENCE_DEPLOYMENT.model_validate(peer).model_info.model_dump_json()
        assert ours.model_info.id == TypeAdapter[ModelId](ModelId).validate_json(info)["id"] == key
        assert ours.model_dump() == peer.model_dump()
        return ours, peer

    @pytest.fixture(autouse=False)
    def shadowed(self) -> list[Row]:
        ours, peer = self.load(entry("red", id="r"), routing_groups=cases.SHUFFLE)
        assert self.listed()
        ours.model_group_alias, peer.model_group_alias = Aliases(pool="red"), {"pool": "red"}
        return self.listed()

    def test_deployment_round_trip(self, shadowed: list[Row]) -> None:
        ours, theirs = self.indexed("r")
        assert self.router.upsert_deployment(ours) is self.peer.upsert_deployment(theirs) is None
        assert self.listed() == shadowed == [self.listed("red")[0]] * 3

    @pytest.mark.parametrize("tags", [{}, {"aws_session_tags": ({"Key": "env", "Value": "dev"},)}])
    @pytest.mark.parametrize("price", [0.001, 0.002])
    def test_settings_price_upsert(self, tags: dict[str, tuple[Row]], price: float) -> None:
        key, original = "input_cost_per_token", 0.001
        fields: dict[str, JsonValue | tuple[Row]] = {**PARAMS, key: original, **tags}
        params = catalog.LiteLLM_Params.model_validate(fields)
        self.blue["litellm_params"] = params.model_dump(mode="json", exclude_none=True)
        pair = self.load(deepcopy(self.blue), self.blue, model_group_alias={"nick": "blue"})
        self.blue["litellm_params"] = params.model_dump(exclude_none=True)
        self.blue["model_info"] = {"id": "other", key: price}
        submit(pair, self.blue, changed=price != original or bool(tags))
        assert self.indexed("other")[0].model_info.model_dump()[key] == price
        assert self.listed("nick")[-1][key] == self.listed()[-1][key] == price
        submit(pair, self.blue, changed=False)
        if price == original:
            for target in pair:
                target.set_model_list(target.get_model_list())
            self.listed()
            submit(pair, self.blue, changed=False)

    @pytest.mark.parametrize("remove", [False, True])
    def test_settings_env_upsert(self, shadowed: list[Row], *, remove: bool) -> None:
        submit(self.pair, entry("red", id="r", restricted=not remove), changed=remove)
        (alias,) = self.listed("pool")
        assert (ENV in self.indexed("r")[0].model_info.model_dump()) == (ENV in alias) != remove
        assert self.listed() == ([alias, alias] if remove else shadowed)

    @pytest.mark.parametrize("name", ["red", "red-*"])
    def test_settings_delete_metadata(self, name: str) -> None:
        stored = self.load(row := entry(name, id="dev"), self.blue)[0].model_list[0]
        for target in self.pair:
            before = deepcopy(public := target.model_list)
            assert target.delete_deployment("missing") is None
            assert target.model_list is public == before
            assert target.delete_deployment("other") is not None
            assert target.model_list == before[:1]
        submit(self.pair, row, changed=False)
        assert self.router.model_list[0] is stored
        assert self.listed(name) == self.listed() == [stored["model_info"]]

    @pytest.mark.parametrize("params", [None, PARAMS, EXPANDED])
    def test_settings_reuse_id(self, params: Row | None) -> None:
        router, reference = self.load(self.red, self.blue)
        data = cases.deployment("red", "dev", {}, **PARAMS).model_dump(exclude_none=True)
        if params is not None:
            for target in (router, reference):
                target.set_model_list([deepcopy({**data, "litellm_params": params})])
        else:
            removed = router.delete_deployment("dev")
            assert removed is not None
            assert removed.model_dump(exclude_none=True) == reference.delete_deployment("dev")
            submit(self.pair, data, action="add")
        cases.compare_catalog(router, reference)
        assert ENV not in router.model_list[-1]["model_info"].keys() | self.listed()[-1].keys()

    @pytest.mark.parametrize("field", ["restriction", "name", "params"])
    def test_settings_upsert_metadata(self, field: str) -> None:
        router, reference = self.load(self.red, self.blue)
        public, before = router.model_list, deepcopy(reference.model_list)
        submit(self.pair, self.red, changed=False)
        assert router.model_list is public == reference.model_list == before
        assert router.get_model_names() == reference.get_model_names() == ["red", "blue"]
        name = "green" if field == "name" else "red"
        submit(self.pair, entry(name, id="dev", restricted=field != "restriction",
                                model=cases.MINI if field == "params" else cases.GPT))
        cases.compare_catalog(router, reference)
        assert router.get_model_names() == ["blue", name]
        assert (ENV in router.model_list[-1]["model_info"]) == (field != "restriction")
        self.listed(name)

@pytest.mark.parametrize("edit", ["add", "upsert", "delete"])
def test_settings_catalog_edits(routers: Pair, edit: str) -> None:
    router, reference = routers
    for target in routers:
        target.update_settings(timeout=5, routing_strategy_args={"ttl": 10}, fallbacks=CHAIN)
        target.timeout, target.routing_strategy_args, target.fallbacks = 13.5, Row(ttl=42), []
        if edit == "delete":
            assert target.delete_deployment("red-1") is not None
    if edit != "delete":
        submit(routers, entry("green", id="green-1" if edit == "add" else "red-1",
                              restricted=False), action=edit)
    cases.compare_catalog(router, reference)
    cases.compare_settings(router, reference)
    view = router.get_settings()
    assert (view["timeout"], router.timeout) == (13.5, 13.5)
    assert view["routing_strategy_args"] == router.routing_strategy_args == {"ttl": 42}
    assert view["fallbacks"] == router.fallbacks == []

def test_settings_omitted_lists(routers: Pair) -> None:
    assert betterlite.fallbacks is betterlite.context_window_fallbacks is None
    assert betterlite.default_fallbacks is None
    for target in (Router(), routers[1]):
        initial = target.get_settings()
        assert all(initial[name] is None for name in LISTS)
        target.update_settings(timeout=5)
        assert target.get_settings() == {**initial, "timeout": 5}
        target.reset()
        assert target.get_settings() == {**initial, "timeout": 5}
    regular, context = Router(fallbacks=[]), Router(context_window_fallbacks=[])
    assert [regular.get_settings()[key] for key in LISTS] == [[], None]
    assert [context.get_settings()[key] for key in LISTS] == [None, []]

@pytest.mark.usefixtures("provider")
def test_settings_direct_prefix(prefixed: Pair) -> None:
    for target in prefixed:
        target.reset()
        target.set_model_list(deepcopy(cases.RANKED_ROWS))
        assert target.get_settings()["tag_routing_prefix"] == "route:"
        options: Row = {"metadata": {"tags": ["route:deep"]}}
        result = asyncio.run(target.async_get_available_deployment("pool", options))
        assert result["model_info"]["id"] == "deep"
