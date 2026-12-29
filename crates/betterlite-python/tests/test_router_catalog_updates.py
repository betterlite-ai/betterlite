import asyncio
import importlib
from copy import deepcopy
from enum import Enum
from typing import Final, Protocol

import litellm
import pytest
import test_router_catalog as cases
from litellm.exceptions import BadRequestError as ReferenceBadRequest
from opentelemetry.trace import INVALID_SPAN_CONTEXT, NonRecordingSpan
from pydantic import JsonValue, TypeAdapter
from test_router_calls import PROMPT, hidden
from test_router_catalog import (
    LATENCY,
    MODELS,
    PARAMS,
    POOL,
    AuthBucket,
    LimitDetails,
    Peer,
    compare_settings,
    router_defaults,
)

import betterlite
from betterlite import Router
from betterlite._completion.arguments import JSON_OBJECT
from betterlite._settings.callbacks import Callback
from betterlite.exceptions import BadRequestError
from betterlite.types.router import (
    RetryPolicy,
    RouterModelGroupAliasItem,
    RouterRateLimitError,
    RoutingStrategy,
)

routers = cases.routers
red_pair = cases.red_pair
provider = cases.provider
SPAN: Final = "litellm_parent_otel_span"
REFERENCE_BAD_REQUEST: Final[type[ReferenceBadRequest]] = ReferenceBadRequest
STRATEGIES: Final[cases.Module[Enum]] = importlib.import_module("litellm.types.router")
REFERENCE_LATENCY: Final = STRATEGIES.RoutingStrategy["LATENCY_BASED"]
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
    error: type[ValueError]
    bad_request: type[BadRequestError | ReferenceBadRequest]

    @pytest.fixture(autouse=True)
    def configure(self, routers: tuple[Router, Peer], package: str) -> None:
        ours = package == "betterlite"
        self.router = routers[0] if ours else routers[1]
        self.error = RouterRateLimitError if ours else cases.ERRORS.RouterRateLimitError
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
            with pytest.RaisesExc[ValueError](self.error):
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
        with pytest.RaisesExc[ValueError](self.error):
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
        assert self.router.get_settings()["tag_routing_prefix"] == prefix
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
        with pytest.RaisesExc[ValueError](self.error) as caught:
            router.get_available_deployment("nick", request_kwargs=mapped)
        assert LimitDetails.model_validate(caught.value, from_attributes=True).model == "green"

    def test_settings_order(self) -> None:
        router = self.router
        router.update_settings(timeout=5)
        router.timeout = direct = 13.5
        with pytest.raises(ValueError, match="bogus"):
            router.update_settings(routing_strategy="bogus", timeout=20)
        assert router.get_settings()["timeout"] == router.timeout == direct
        with pytest.raises(ValueError, match="bogus"):
            router.update_settings(timeout=5, routing_strategy="bogus")
        assert (router.get_settings()["timeout"], router.timeout) == (5, 5)

    def reject_lar1(self) -> None:
        router = self.router
        before = router.get_settings()
        with pytest.raises(ValueError, match="threshold"):
            router.update_settings(routing_strategy="lar1", routing_strategy_args=BAD_ARGS,
                                   timeout=20)
        assert router.get_settings() == before
        assert before["routing_strategy"] == router.routing_strategy == "simple-shuffle"
        assert before["routing_strategy_args"] == router.routing_strategy_args == {}
        assert (router.timeout, before["timeout"]) == (5, 5)

    def test_settings_init_order(self) -> None:
        router = self.router
        router.update_settings(timeout=5)
        self.reject_lar1()
        with pytest.raises(ValueError, match=r"bad|timeout"):
            router.update_settings(routing_strategy=LATENCY, timeout="bad",
                                   routing_strategy_args={"ttl": 17})
        assert router.routing_strategy_args == {}
        assert (router.timeout, router.get_settings()["timeout"]) == (5, 5)
        self.assert_latency(17)

    def test_settings_live_strategy(self) -> None:
        self.router.update_settings(timeout=5, routing_strategy="lar1")
        self.router.routing_strategy = "simple-shuffle"
        self.reject_lar1()

    def test_settings_leave_lar1(self) -> None:
        router = self.router
        router.routing_strategy = "lar1"
        router.routing_strategy_args = BAD_ARGS.copy()
        router.update_settings(routing_strategy="simple-shuffle")
        view = router.get_settings()
        assert view["routing_strategy"] == router.routing_strategy == "simple-shuffle"
        assert view["routing_strategy_args"] == router.routing_strategy_args == BAD_ARGS

    def test_settings_direct_shuffle(self) -> None:
        router = self.router
        router.update_settings(routing_strategy="lar1")
        router.routing_strategy = "simple-shuffle"
        router.update_settings(routing_strategy_args=BAD_ARGS)
        view = router.get_settings()
        assert view["routing_strategy"] == router.routing_strategy == "simple-shuffle"
        assert view["routing_strategy_args"] == router.routing_strategy_args == BAD_ARGS

    def test_settings_missing_timeout(self) -> None:
        del self.router.timeout
        assert "timeout" not in self.router.get_settings()
        retries = 5
        self.router.update_settings(num_retries=retries)
        view = self.router.get_settings()
        assert "timeout" not in view
        assert view["num_retries"] == retries
        with pytest.raises(AttributeError):
            _ = self.router.timeout

    def test_settings_cooldown_error(self, package: str) -> None:
        router = self.router
        router.update_settings(timeout=5)
        router.timeout = 13.5
        before = router.get_settings()
        expected = (pytest.raises(ValueError, match="cooldown_time")
                    if package == "betterlite" else pytest.raises(TypeError))
        with expected:
            router.update_settings(routing_strategy=LATENCY, cooldown_time=None,
                                   timeout=20, max_retries=2)
        self.assert_latency(3600)
        after = router.get_settings()
        assert after["cooldown_time"] == router.cooldown_time == before["cooldown_time"]
        assert (after["timeout"], router.timeout) == (13.5, 13.5)
        with pytest.raises(AttributeError):
            _ = router.max_retries
        assert "max_retries" not in after

    def assert_latency(self, ttl: int, percentile: float | None = None) -> None:
        view = self.router.get_settings()
        assert self.router.routing_strategy == view["routing_strategy"] == LATENCY
        assert view["routing_strategy_args"] == {
            "ttl": ttl, "lowest_latency_buffer": 0, "max_latency_list_size": 10,
            "ttft_percentile": percentile,
        }

    @pytest.fixture(autouse=False)
    def latency(self) -> Router | Peer:
        self.router.update_settings(routing_strategy=LATENCY, routing_strategy_args={"ttl": 10})
        self.assert_latency(10)
        return self.router

    def test_settings_restore_args(self, latency: Router | Peer) -> None:
        with pytest.raises(ValueError, match=r"Invalid routing_strategy: 'bogus'\. Valid options"):
            latency.update_settings(routing_strategy_args={"ttl": 42}, routing_strategy="bogus")
        assert latency.routing_strategy_args == {"ttl": 42}
        self.assert_latency(10)

    @pytest.mark.parametrize("direct", [True, False])
    def test_settings_reapply_args(self, *, direct: bool) -> None:
        router = self.router
        if direct:
            router.routing_strategy = "lar1"
        else:
            router.update_settings(routing_strategy="lar1")
        with pytest.raises(ValueError, match="threshold"):
            router.update_settings(routing_strategy_args=BAD_ARGS, timeout=20)
        view = router.get_settings()
        assert view["routing_strategy_args"] == router.routing_strategy_args == BAD_ARGS
        assert (router.timeout, view["timeout"]) == (20, 20)

    def test_settings_bad_percentile(self, latency: Router | Peer) -> None:
        args: dict[str, JsonValue] = {"ttl": 42, "ttft_percentile": 1.5}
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

    def test_settings_clear_latency(self, latency: Router | Peer) -> None:
        latency.update_settings(routing_strategy_args=None)
        assert latency.routing_strategy_args is None
        self.assert_latency(10)

    def test_settings_no_selector(self) -> None:
        router = self.router
        router.routing_strategy = LATENCY
        router.update_settings(routing_strategy_args={"ttl": 10})
        view = router.get_settings()
        assert view["routing_strategy"] == LATENCY
        assert view["routing_strategy_args"] == router.routing_strategy_args == {"ttl": 10}

    @pytest.mark.parametrize("strategy", [cases.USAGE, "usage-based-routing-v2"])
    def test_settings_failed_selector(self, latency: Router | Peer, strategy: str) -> None:
        with pytest.raises(TypeError, match="mapping"):
            latency.update_settings(routing_strategy=strategy, routing_strategy_args=None)
        assert latency.routing_strategy == LATENCY
        assert latency.routing_strategy_args == {"ttl": 10}
        assert latency.get_settings()["routing_strategy_args"] == {"ttl": 10}
        latency.update_settings(routing_strategy_args={"ttl": 20})
        assert latency.get_settings()["routing_strategy_args"] == {"ttl": 20}

    def test_settings_lar1_selector(self, latency: Router | Peer) -> None:
        latency.update_settings(routing_strategy="lar1")
        assert latency.get_settings()["routing_strategy_args"] == {"ttl": 10}
        latency.routing_strategy = LATENCY
        self.assert_latency(10)
        latency.update_settings(routing_strategy_args={"ttft_percentile": 1.5})
        self.assert_latency(10)
        latency.update_settings(routing_strategy_args={"ttl": 20})
        assert latency.routing_strategy_args == {"ttl": 20}
        self.assert_latency(20)

    def test_settings_lar1_shadow(self, latency: Router | Peer) -> None:
        groups: list[JsonValue] = [cases.PRIORITY.model_dump()]
        latency.update_settings(routing_groups=groups)
        latency.update_settings(routing_strategy="lar1")
        latency.update_settings(model_group_alias={"pool": "red"})
        latency.routing_strategy = LATENCY
        self.assert_latency(10)
        latency.update_settings(routing_strategy_args={"ttl": 20})
        assert latency.routing_strategy_args == {"ttl": 20}
        self.assert_latency(20)
        view = latency.get_settings()
        assert view["model_group_alias"] == {"pool": "red"}
        assert view["routing_groups"] == groups
        with pytest.raises(ValueError, match="Priority"):
            latency.update_settings(routing_groups=groups)
        self.assert_latency(20)

    @pytest.mark.parametrize("strategy", [
        "simple-shuffle", "least-busy", "cost-based-routing", "provider-budget-routing",
    ])
    def test_settings_switch_selector(self, latency: Router | Peer, strategy: str) -> None:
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
        with pytest.raises(ValueError, match="ttft_percentile"):
            latency.update_settings(routing_strategy=LATENCY,
                                    routing_strategy_args={"ttft_percentile": percentile},
                                    timeout=20)
        assert latency.get_settings() == before
        assert latency.routing_strategy == "simple-shuffle"
        assert latency.routing_strategy_args == {"ttl": 10}
        assert (latency.timeout, before["timeout"]) == (5, 5)
        latency.update_settings(routing_strategy=LATENCY,
                                routing_strategy_args={"ttft_percentile": 1})
        self.assert_latency(3600, 1)

    @pytest.mark.parametrize("strategy", [LATENCY, cases.USAGE, "usage-based-routing-v2"])
    def test_settings_null_init(self, strategy: str) -> None:
        router = self.router
        router.update_settings(timeout=5)
        before = router.get_settings()
        with pytest.raises(TypeError, match="mapping"):
            router.update_settings(routing_strategy=strategy, routing_strategy_args=None,
                                   timeout=20)
        assert router.get_settings() == before
        assert router.routing_strategy_args == {}
        assert (router.routing_strategy, router.timeout) == ("simple-shuffle", 5)
        router.update_settings(routing_strategy=strategy, timeout=20)
        assert (router.routing_strategy, router.timeout) == (strategy, 20)
        if strategy == LATENCY:
            self.assert_latency(3600)

    def test_settings_direct_enum(self, latency: Router | Peer) -> None:
        match latency:
            case Router():
                latency.routing_strategy = RoutingStrategy.LATENCY_BASED
            case object():
                latency.routing_strategy = REFERENCE_LATENCY
        assert latency.get_settings()["routing_strategy_args"] == {"ttl": 10}
        latency.update_settings(routing_strategy=LATENCY)
        assert latency.routing_strategy_args == {"ttl": 10}
        self.assert_latency(3600)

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

    def test_settings_enum_strategy(self, latency: Router | Peer) -> None:
        args: dict[str, JsonValue] = {"routing_strategy_args": {"ttl": 42}}
        latency.routing_strategy_args = {"ttl": 42}
        match latency:
            case Router():
                latency.update_settings(routing_strategy=RoutingStrategy.LATENCY_BASED, **args)
            case object():
                latency.update_settings(routing_strategy=REFERENCE_LATENCY, **args)
        assert latency.routing_strategy_args == {"ttl": 42}
        self.assert_latency(10)

    @pytest.mark.parametrize("replacement", [None, list[JsonValue]()])
    def test_settings_replace_priority(self, replacement: list[JsonValue] | None) -> None:
        groups: list[JsonValue] = [cases.PRIORITY.model_dump(exclude_none=True)]
        self.router.update_settings(routing_groups=groups)
        self.router.update_settings(model_group_alias={"pool": "red"}, routing_strategy=LATENCY,
                                    routing_groups=replacement)
        view = self.router.get_settings()
        assert view["model_group_alias"] == self.router.model_group_alias == {"pool": "red"}
        assert view["routing_groups"] == []

    @pytest.mark.parametrize("field", LISTS)
    def test_settings_clear_fallbacks(self, field: str) -> None:
        other = LISTS[1] if field == LISTS[0] else LISTS[0]
        self.router.update_settings(fallbacks=CHAIN, context_window_fallbacks=CHAIN)
        for value in (None, list[JsonValue]()):
            self.router.update_settings(**{field: value})
            view = self.router.get_settings()
            assert view[field] == value
            assert view[other] == CHAIN

    @pytest.mark.parametrize("field", LISTS)
    def test_settings_direct_lists(self, field: str) -> None:
        router = self.router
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
def prefixed(
    monkeypatch: pytest.MonkeyPatch, routers: tuple[Router, Peer],
) -> tuple[Router, Peer]:
    monkeypatch.delenv("OPENAI_BASE_URL", raising=False)
    router = Router(deepcopy(cases.RANKED_ROWS), num_retries=0)
    _, reference = routers
    reference.set_model_list(deepcopy(cases.RANKED_ROWS))
    targets: tuple[Router | Peer, ...] = (router, reference)
    for target in targets:
        target.update_settings(enable_tag_filtering=True, tag_routing_prefix="previous:")
        target.tag_routing_prefix = "route:"
    return router, reference


@pytest.mark.usefixtures("provider")
def test_select_completion_prefix(prefixed: tuple[Router, Peer]) -> None:
    router, reference = prefixed
    call = router.acompletion("pool", PROMPT, metadata={"tags": ["route:deep"]})
    selected = hidden(asyncio.run(call), "model_id")
    options: dict[str, JsonValue] = {"metadata": {"tags": ["route:deep"]}}
    expected = asyncio.run(reference.async_get_available_deployment("pool", options))
    assert selected == expected["model_info"]["id"] == "deep"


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


def check_cache_reset(router: cases.EarlyReader) -> None:
    assert betterlite.success_callback == betterlite.failure_callback == []
    assert betterlite.cache is None
    assert JSON_OBJECT.validate_json(router.reader.get_settings())["retry_policy"] is None
    assert router.cache.get_cache("saved") is None


@pytest.mark.parametrize("direct", [13.5, None])
def test_settings_reset(routers: tuple[Router, Peer], direct: float | None) -> None:
    router = cases.EarlyReader(timeout=5, retry_policy=RetryPolicy(DefaultRetries=1))
    reference = routers[1]
    reference.update_settings(timeout=5, retry_policy={"DefaultRetries": 1})
    assert router.early["retry_policy"] is not None
    betterlite.cache = betterlite.Cache(type="local")
    router.cache.set_cache("saved", "value")
    assert router.cache.get_cache("saved") == "value"
    betterlite.success_callback, betterlite.failure_callback = ["sentry"], ["sentry"]
    for target in (router, reference):
        target.timeout, target.routing_strategy_args = direct, {"ttl": 42}
        target.reset()
    check_cache_reset(router)
    for edit in (False, True):
        if edit:
            router.set_model_list([])
            reference.set_model_list([])
        compare_settings(router, reference)
        view = router.get_settings()
        assert view["retry_policy"] is router.retry_policy is None
        assert view["routing_strategy_args"] == router.routing_strategy_args == {"ttl": 42}
        assert (view["timeout"], router.timeout) == (direct, direct)


class CallbackLists(Protocol):
    _async_success_callback: list[Callback]
    _async_failure_callback: list[Callback]


class PackageCallbacks(CallbackLists):
    def after_reset(self: CallbackLists, router: Router) -> tuple[list[Callback], list[Callback]]:
        success, failure = self._async_success_callback, self._async_failure_callback
        try:
            self._async_success_callback = ["sentry"]
            self._async_failure_callback = ["sentry"]
            router.reset()
            return self._async_success_callback, self._async_failure_callback
        finally:
            self._async_success_callback, self._async_failure_callback = success, failure


def test_settings_async_callbacks() -> None:
    success, failure = PackageCallbacks.after_reset(betterlite, Router())
    assert success == failure == []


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
    match router.get_settings()["model_group_retry_policy"]:
        case {"red": RetryPolicy() as saved}:
            assert saved.DefaultRetries == 1
        case object():
            pytest.fail("get_settings lost the retry policy instance")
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
    assert (router.enable_tag_filtering, router.enable_weighted_failover) == (True, True)
    assert router.model_group_retry_policy == {"red": RetryPolicy(DefaultRetries=1)}


def test_settings_alias_order(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    for target in routers:
        target.update_settings(model_group_alias={"zeta": "red", "alpha": "red"})
    assert router.get_model_names() == reference.get_model_names()
    assert router.get_model_list() == reference.get_model_list()
    assert router.get_model_names()[:3] == ["zeta", "alpha", "red"]
    for target in routers:
        target.update_settings(routing_groups=cases.SHUFFLE)
    assert router.get_model_list() == reference.get_model_list()
    assert router.get_model_names() == reference.get_model_names()
    assert router.get_model_names()[:4] == ["zeta", "alpha", "pool", "red"]


def test_settings_alias_collision(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    for target in routers:
        target.update_settings(model_group_alias={"blue": "red"})
    assert router.get_model_names() == reference.get_model_names() == ["blue", "red", "blue"]
    assert router.get_model_list() == reference.get_model_list()
    assert router.get_model_list("blue") == reference.get_model_list("blue")


@pytest.mark.parametrize("invalidate", ["edit", "rebuild"])
def test_settings_cached_group(routers: tuple[Router, Peer], invalidate: str) -> None:
    router, reference = routers
    for target in routers:
        target.update_settings(routing_groups=cases.SHUFFLE)
        assert target.get_model_names() == ["pool", "red", "blue"]
    router.model_group_alias = {"pool": "blue"}
    reference.model_group_alias = {"pool": "blue"}
    expected = ["pool", "pool", "red", "blue"]
    assert router.get_model_names() == reference.get_model_names() == expected
    assert router.get_model_list() == reference.get_model_list()
    for target in routers:
        assert target.delete_deployment("missing") is None
        assert target.get_model_names() == expected
    assert router.get_model_list() == reference.get_model_list()
    router.reset()
    reference.reset()
    assert router.get_model_list("pool") == reference.get_model_list("pool")
    assert router.get_model_names() == reference.get_model_names() == expected
    for target in routers:
        if invalidate == "edit":
            target.delete_deployment("red-1")
        else:
            target.update_settings(routing_groups=[])
    assert router.get_model_list() == reference.get_model_list()
    assert router.get_model_names().count("pool") == reference.get_model_names().count("pool") == 1


def test_settings_group_on_replace(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    rows: list[dict[str, JsonValue]] = [
        {"model_name": name, "litellm_params": PARAMS.copy(), "model_info": {"id": name}}
        for name in ("red", "blue")
    ]
    for target in routers:
        target.update_settings(routing_groups=cases.SHUFFLE)
        target.set_model_list(deepcopy(rows))
    router.model_group_alias = {"pool": "blue"}
    reference.model_group_alias = {"pool": "blue"}
    expected = ["pool", "pool", "red", "blue"]
    assert router.get_model_names() == reference.get_model_names() == expected
    assert router.get_model_list() == reference.get_model_list()


def test_settings_direct_alias(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    for target in routers:
        target.update_settings(model_group_alias={"old": "red"})
    aliases: dict[str, str | RouterModelGroupAliasItem] = {"green": "red"}
    router.model_group_alias = aliases
    reference.model_group_alias = {"green": "red"}
    for target in routers:
        target.update_settings(timeout=5)
    assert router.get_model_names() == reference.get_model_names() == ["green", "red", "blue"]
    assert router.get_model_list() == reference.get_model_list()
    aliases["yellow"] = "red"
    reference.model_group_alias["yellow"] = "red"
    assert router.get_model_names() == reference.get_model_names()
    assert router.get_model_list() == reference.get_model_list()
    router.model_group_alias = {}
    reference.model_group_alias = {}
    for target in routers:
        target.update_settings(timeout=8)
    assert router.get_model_list() == reference.get_model_list()
    assert router.get_model_names() == reference.get_model_names() == ["red", "blue"]


def test_settings_timeout_zero(routers: tuple[Router, Peer]) -> None:
    for router in routers:
        router.update_settings(timeout=-0.5)
        assert router.timeout == router.get_settings()["timeout"] == 0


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
    assert JSON_OBJECT.validate_json(router.reader.get_settings()) == {
        **router.early, "num_retries": 5, "retry_policy": None,
    }


def test_settings_prefix_write() -> None:
    router = cases.EarlyReader(timeout=5)
    router.timeout = 13.5
    router.tag_routing_prefix = "route:"
    assert router.writes == [[["tag_routing_prefix", "route:"]]]
    assert JSON_OBJECT.validate_json(router.reader.get_settings()) == {
        **router.early, "tag_routing_prefix": "route:",
    }
    assert (router.timeout, router.get_settings()["tag_routing_prefix"]) == (13.5, "route:")


def test_settings_invalid_alias(routers: tuple[Router, Peer]) -> None:
    router, _ = routers
    router.update_settings(model_group_alias={"old": "red"})
    with pytest.raises(ValueError, match="model_group_alias"):
        router.update_settings(model_group_alias={"bad": 7})
    router.update_settings(timeout=5)
    router.set_model_list([])
    assert router.model_group_alias == router.get_settings()["model_group_alias"] == {"old": "red"}
    assert (router.timeout, router.model_list) == (5, [])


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
        assert router.writes.pop() == [[key, value]]
        stored = reader.validate_json(router.reader.attributes())[2]
        assert stored[key] == (enabled if value is None else value)
        assert bool(reference.optional_callbacks) == bool(stored[key])
        assert key not in router.get_settings()
        compare_settings(router, reference)


def test_settings_metadata(monkeypatch: pytest.MonkeyPatch, routers: tuple[Router, Peer]) -> None:
    monkeypatch.setenv("LITELLM_ENVIRONMENT", "development")
    info: dict[str, JsonValue] = {
        "id": "dev", "supported_environments": ["development"], "blocked": False,
    }
    row: dict[str, JsonValue] = {
        "model_name": "red", "litellm_params": PARAMS, "model_info": {**info, "team_id": None},
    }
    router, reference = Router([row]), routers[1]
    reference.set_model_list([deepcopy(row)])
    router.model_group_alias = {"nick": "red"}
    reference.model_group_alias = {"nick": "red"}
    for target in (router, reference):
        for action in ("initial", "update", "reset"):
            if action == "update":
                target.update_settings(timeout=5)
            elif action == "reset":
                target.reset()
            assert target.model_names == {"red"}
            assert info.items() <= target.model_list[0]["model_info"].items()
            assert "team_id" not in target.model_list[0]["model_info"]
            for name in (None, "nick"):
                alias = target.get_model_list(name)[0]
                assert alias["model_name"] == "nick"
                assert info.items() <= JSON_OBJECT.validate_python(alias["model_info"]).items()
        target.set_model_list([])
        assert (target.model_list, target.model_names) == ([], set())


def test_settings_duplicate_ids(
    monkeypatch: pytest.MonkeyPatch, routers: tuple[Router, Peer],
) -> None:
    monkeypatch.setenv("LITELLM_ENVIRONMENT", "development")
    key = "supported_environments"
    environments: list[JsonValue] = [["development"], ["development", "production"]]
    rows: list[dict[str, JsonValue]] = [
        {"model_name": "red", "litellm_params": PARAMS.copy(), "model_info": {key: active}}
        for active in environments
    ]
    rows.insert(1, {"model_name": "blue", "litellm_params": PARAMS, "model_info": {"id": "b"}})
    router, reference = Router(deepcopy(rows)), routers[1]
    reference.set_model_list(deepcopy(rows))
    router.model_group_alias = {"nick": "red"}
    reference.model_group_alias = {"nick": "red"}
    for target in (router, reference):
        first, _, last = target.model_list
        assert first["model_info"]["id"] == last["model_info"]["id"]
        for action in ("initial", "delete"):
            if action == "delete":
                assert target.delete_deployment("b") is not None
                assert [row["model_info"][key] for row in target.model_list] == environments
            for name in (None, "nick"):
                listed = target.get_model_list(name)
                aliases = [row for row in listed if row["model_name"] == "nick"]
                metadata = [JSON_OBJECT.validate_python(row["model_info"]) for row in aliases]
                assert [info[key] for info in metadata] == environments


@pytest.mark.parametrize("lookup", ["nick", "team", "group"])
def test_settings_shared_id(
    monkeypatch: pytest.MonkeyPatch, routers: tuple[Router, Peer], lookup: str,
) -> None:
    monkeypatch.setenv("LITELLM_ENVIRONMENT", "development")
    key = "supported_environments"
    first: dict[str, JsonValue] = {key: ["development"]}
    second: dict[str, JsonValue] = {key: ["development", "production"]}
    if lookup == "team":
        first["team_id"], second["team_id"] = "other", "team"
    else:
        first["id"] = second["id"] = "shared"
    rows: list[dict[str, JsonValue]] = [
        {"model_name": "blue" if lookup == "team" else "red", "litellm_params": PARAMS.copy(),
         "model_info": first},
        {"model_name": "blue", "litellm_params": PARAMS.copy(), "model_info": second},
    ]
    router, reference = Router(deepcopy(rows)), routers[1]
    reference.set_model_list(deepcopy(rows))
    router.model_group_alias = {"nick": "blue"}
    reference.model_group_alias = {"nick": "blue"}
    for target in (router, reference):
        left, right = target.model_list
        assert left["model_info"]["id"] == right["model_info"]["id"]
        if lookup == "group":
            groups: list[JsonValue] = [{**POOL.model_dump(exclude_none=True), "models": ["blue"]}]
            target.update_settings(
                routing_groups=groups,
                model_group_alias={"nick": {"model": "pool", "hidden": False}},
            )
        if lookup == "team":
            (selected,) = target.get_model_list("blue", team_id="team")
        else:
            (selected,) = target.get_model_list("nick")
            assert target.get_model_list()[0] == selected
        assert JSON_OBJECT.validate_python(selected["model_info"])[key] == second[key]


@pytest.mark.parametrize("remove", [False, True])
def test_settings_env_upsert(
    monkeypatch: pytest.MonkeyPatch, routers: tuple[Router, Peer], *, remove: bool,
) -> None:
    monkeypatch.setenv("LITELLM_ENVIRONMENT", "development")
    key = "supported_environments"
    info: dict[str, JsonValue] = {key: ["development"]}
    rows: list[dict[str, JsonValue]] = [{
        "model_name": "red", "litellm_params": PARAMS, "model_info": {"id": "r", **info},
    }]
    router, reference = Router(deepcopy(rows)), routers[1]
    reference.set_model_list(deepcopy(rows))
    for target in (router, reference):
        target.update_settings(routing_groups=cases.SHUFFLE)
        assert target.get_model_names() == ["pool", "red"]
    router.model_group_alias = {"pool": "red", "nick": "red"}
    reference.model_group_alias = {"pool": "red", "nick": "red"}
    incoming: dict[str, JsonValue] = {} if remove else info
    entry = cases.deployment("red", "r", incoming, **PARAMS)
    peer = MODELS.Deployment(**entry.model_dump(exclude_none=True))
    assert (reference.upsert_deployment(peer) is not None) == remove
    assert (router.upsert_deployment(entry) is not None) == remove
    for target in (router, reference):
        assert (key not in target.model_list[0]["model_info"]) == remove
        (alias,) = target.get_model_list("nick")
        assert (key not in JSON_OBJECT.validate_python(alias["model_info"])) == remove
        assert target.get_model_names().count("pool") == (1 if remove else 2)
    assert router.get_model_list() == reference.get_model_list()


def test_settings_edit_metadata(
    monkeypatch: pytest.MonkeyPatch, routers: tuple[Router, Peer],
) -> None:
    monkeypatch.setenv("LITELLM_ENVIRONMENT", "development")
    key = "supported_environments"
    rows: list[dict[str, JsonValue]] = [{
        "model_name": "red", "litellm_params": PARAMS,
        "model_info": {"id": "r", key: ["development"]},
    }]
    router, reference = Router(deepcopy(rows)), routers[1]
    reference.set_model_list(deepcopy(rows))
    router.model_group_alias = {"nick": "red"}
    reference.model_group_alias = {"nick": "red"}
    extra = cases.deployment("red", "extra", {key: ["development", "staging"]})
    router.add_deployment(extra)
    reference.add_deployment(MODELS.Deployment(**extra.model_dump(exclude_none=True)))
    for target in (router, reference):
        assert [row["model_info"][key] for row in target.model_list] == [
            ["development"], ["development", "staging"],
        ]
    changed = cases.deployment("red", "r", {}, model=cases.MINI)
    router.upsert_deployment(changed)
    reference.upsert_deployment(MODELS.Deployment(**changed.model_dump(exclude_none=True)))
    for target in (router, reference):
        first, last = target.get_model_list("nick")
        assert JSON_OBJECT.validate_python(first["model_info"])[key] == ["development", "staging"]
        assert key not in JSON_OBJECT.validate_python(last["model_info"])


def test_settings_omitted_lists(routers: tuple[Router, Peer]) -> None:
    assert betterlite.fallbacks is betterlite.context_window_fallbacks is None
    assert betterlite.default_fallbacks is None
    for target in (Router(), routers[1]):
        initial = target.get_settings()
        assert all(initial[name] is None for name in LISTS)
        target.update_settings(timeout=5)
        assert target.get_settings() == {**initial, "timeout": 5}
        target.reset()
        assert target.get_settings() == {**initial, "timeout": 5}
    regular = Router(fallbacks=[]).get_settings()
    context = Router(context_window_fallbacks=[]).get_settings()
    assert [regular[key] for key in LISTS] == [[], None]
    assert [context[key] for key in LISTS] == [None, []]


@pytest.mark.usefixtures("provider")
def test_settings_direct_prefix(prefixed: tuple[Router, Peer]) -> None:
    call = prefixed[0].acompletion("pool", PROMPT, metadata={"tags": ["route:deep"]})
    assert hidden(asyncio.run(call), "model_id") == "deep"
    for target in prefixed:
        target.reset()
        target.set_model_list(deepcopy(cases.RANKED_ROWS))
        assert target.get_settings()["tag_routing_prefix"] == "route:"
        options: dict[str, JsonValue] = {"metadata": {"tags": ["route:deep"]}}
        result = asyncio.run(target.async_get_available_deployment("pool", options))
        assert result["model_info"]["id"] == "deep"
