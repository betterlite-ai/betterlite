import asyncio
from copy import deepcopy
from typing import Final

import litellm
import pytest
import test_router_catalog as cases
from litellm.types.router import RouterRateLimitError as ReferenceLimitError
from litellm.types.router import RoutingStrategy as ReferenceStrategy
from opentelemetry.trace import INVALID_SPAN_CONTEXT, NonRecordingSpan
from pydantic import JsonValue
from test_router_calls import PROMPT, hidden
from test_router_catalog import AuthBucket, Peer

import betterlite
from betterlite import Router
from betterlite._completion.arguments import JSON_OBJECT
from betterlite.types.router import RetryPolicy, RouterRateLimitError, RoutingStrategy

routers = cases.routers
red_pair = cases.red_pair
provider = cases.provider
SPAN: Final = "litellm_parent_otel_span"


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

    @pytest.fixture(autouse=True)
    def configure(self, routers: tuple[Router, Peer], package: str) -> None:
        ours = package == "betterlite"
        self.router = routers[0] if ours else routers[1]
        self.error = RouterRateLimitError if ours else cases.REFERENCE_LIMIT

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

    @pytest.mark.usefixtures("weighted")
    @pytest.mark.parametrize("field", ["models", "team_models"])
    def test_select_mixed_grants(self, field: str) -> None:
        lists: dict[str, list[JsonValue]] = {"models": [], "team_models": []}
        lists[field] = ["staff", 7]
        grants = cases.PROXY_TYPES.UserAPIKeyAuth(**lists)
        options: dict[str, AuthBucket] = {
            "metadata": {"user_api_key_auth": grants}, "_router_weights": {"red": {"two": 1}},
        }
        direct = self.router.get_available_deployment("red", request_kwargs=deepcopy(options))
        assert direct["model_info"]["id"] == "red-1"
        result = asyncio.run(self.router.async_get_available_deployment("red", options))
        assert result["model_info"]["id"] == "red-1"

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

    @pytest.mark.parametrize("prefix", ["route:", "os.environ/BLUE:"])
    def test_select_literal_prefix(self, monkeypatch: pytest.MonkeyPatch, prefix: str) -> None:
        monkeypatch.delenv("BLUE", raising=False)
        if prefix == "route:":
            self.router.update_settings(enable_tag_filtering=True)
            self.router.tag_routing_prefix = prefix
            self.router.reset()
        else:
            self.router.update_settings(enable_tag_filtering=True, tag_routing_prefix=prefix)
        self.router.set_model_list(deepcopy(cases.RANKED_ROWS))
        assert self.router.tag_routing_prefix == prefix
        assert self.router.get_settings()["tag_routing_prefix"] == prefix
        options: dict[str, JsonValue] = {"metadata": {"tags": [f"{prefix}deep"]}}
        result = asyncio.run(self.router.async_get_available_deployment("pool", options))
        assert result["model_info"]["id"] == "deep"

    @pytest.mark.usefixtures("weighted")
    @pytest.mark.parametrize("model", ["lost", "nick"])
    def test_select_fallback_weights(self, model: str, monkeypatch: pytest.MonkeyPatch) -> None:
        router = self.router
        cases.check_fallback_weights(router, model)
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
        original, assigned = 5, 13.5
        router.update_settings(timeout=original)
        router.timeout = assigned
        with pytest.raises(ValueError, match="routing_strategy"):
            router.update_settings(routing_strategy="bogus", timeout=20)
        assert router.timeout == router.get_settings()["timeout"] == assigned
        with pytest.raises(ValueError, match="routing_strategy"):
            router.update_settings(timeout=original, routing_strategy="bogus")
        assert router.timeout == router.get_settings()["timeout"] == original

    def test_settings_replace_priority(self) -> None:
        groups: list[JsonValue] = [cases.PRIORITY.model_dump()]
        self.router.update_settings(routing_groups=groups)
        self.router.update_settings(
            model_group_alias={"pool": "red"}, routing_strategy=cases.LATENCY, routing_groups=[],
        )
        assert self.router.get_settings()["routing_groups"] == []
        assert self.router.model_group_alias == {"pool": "red"}

    def test_settings_reset(self) -> None:
        router = self.router
        router.update_settings(timeout=5, retry_policy={"DefaultRetries": 1})
        assert router.get_settings()["retry_policy"] is not None
        router.routing_strategy_args = {"ttl": 42}
        assigned = 13.5
        router.timeout = assigned
        router.reset()
        assert router.timeout == router.get_settings()["timeout"] == assigned
        assert router.retry_policy is router.get_settings()["retry_policy"] is None
        assert router.get_settings()["routing_strategy_args"] == {"ttl": 42}
        router.set_model_list([])
        assert router.timeout == router.get_settings()["timeout"] == assigned
        assert router.retry_policy is router.get_settings()["retry_policy"] is None
        assert router.routing_strategy_args == {"ttl": 42}

    def test_settings_init_order(self) -> None:
        router = self.router
        router.update_settings(timeout=5)
        before = deepcopy(router.routing_strategy_args), router.timeout
        args: dict[str, JsonValue] = {"confidence_threshold_low": 0.8}
        with pytest.raises(ValueError, match="threshold"):
            router.update_settings(routing_strategy="lar1", routing_strategy_args=args, timeout=20)
        assert (router.routing_strategy_args, router.timeout) == before
        with pytest.raises(ValueError, match=r"bad|timeout"):
            router.update_settings(routing_strategy=cases.LATENCY, timeout="bad",
                                   routing_strategy_args={"ttl": 17})
        assert router.get_settings()["routing_strategy"] == cases.LATENCY
        assert (router.routing_strategy_args, router.timeout) == before
        assert_latency(router, 17)

    def test_settings_restore_args(self) -> None:
        self.router.update_settings(routing_strategy_args={"ttl": 10})
        self.router.update_settings(routing_strategy=cases.LATENCY)
        self.router.routing_strategy_args = {"ttl": 42}
        assert_latency(self.router, 3600)
        self.router.update_settings(routing_strategy_args={"ttl": 10})
        assert_latency(self.router, 10)
        with pytest.raises(ValueError, match="routing_strategy"):
            self.router.update_settings(routing_strategy_args={"ttl": 42}, routing_strategy="bogus")
        assert self.router.routing_strategy_args == {"ttl": 42}
        assert_latency(self.router, 10)

    def test_settings_latency_args(self, routers: tuple[Router, Peer]) -> None:
        router = self.router
        router.update_settings(routing_strategy=cases.LATENCY, routing_strategy_args={"ttl": 10})
        router.routing_strategy_args = {"ttl": 42}
        assert router.routing_strategy_args == {"ttl": 42}
        assert_latency(router, 10)
        router.update_settings(routing_strategy_args={"ttl": 42.0})
        assert_latency(router, 10)
        args: dict[str, JsonValue] = {"ttl": 42}
        if router is routers[0]:
            routers[0].update_settings(routing_strategy=RoutingStrategy.LATENCY_BASED,
                                       routing_strategy_args=args)
        else:
            routers[1].update_settings(routing_strategy=ReferenceStrategy.LATENCY_BASED,
                                       routing_strategy_args=args)
        assert_latency(router, 10)
        router.update_settings(routing_strategy_args={"ttl": 60})
        assert router.routing_strategy_args == {"ttl": 60}
        assert_latency(router, 60)


def assert_latency(router: Router | Peer, ttl: int) -> None:
    args = router.get_settings()["routing_strategy_args"]
    match args:
        case str():
            assert JSON_OBJECT.validate_json(args)["ttl"] == ttl
        case object():
            assert JSON_OBJECT.validate_python(args)["ttl"] == ttl


def test_settings_direct_policy(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    router.model_group_retry_policy = {"red": RetryPolicy(DefaultRetries=1)}
    reference.model_group_retry_policy = {"red": cases.MODELS.RetryPolicy(DefaultRetries=1)}
    cases.compare_settings(router, reference)


def test_settings_empty_fallbacks() -> None:
    regular = Router(fallbacks=[])
    context = Router(context_window_fallbacks=[])
    regular.reset()
    context.update_settings(timeout=5)
    assert regular.get_settings()["fallbacks"] == []
    assert regular.get_settings()["context_window_fallbacks"] is None
    assert context.get_settings()["fallbacks"] is None
    assert context.get_settings()["context_window_fallbacks"] == []
    context.update_settings(fallbacks=[])
    assert context.get_settings()["fallbacks"] == []
    regular.context_window_fallbacks = []
    regular.reset()
    assert regular.get_settings()["context_window_fallbacks"] == []


def test_settings_direct_fallback(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    router.fallbacks = []
    reference.fallbacks = []
    router.set_model_list([])
    reference.set_model_list([])
    assert router.get_settings()["fallbacks"] == reference.get_settings()["fallbacks"] == []


@pytest.mark.usefixtures("provider")
def test_select_completion_prefix(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("OPENAI_BASE_URL", raising=False)
    router = Router(deepcopy(cases.RANKED_ROWS), num_retries=0)
    router.update_settings(enable_tag_filtering=True)
    router.tag_routing_prefix = "route:"
    call = router.acompletion("pool", PROMPT, metadata={"tags": ["route:deep"]})
    assert hidden(asyncio.run(call), "model_id") == "deep"


def test_settings_alias_order(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    router.update_settings(model_group_alias={"zeta": "red", "alpha": "red"})
    reference.update_settings(model_group_alias={"zeta": "red", "alpha": "red"})
    names = router.get_model_names()
    assert names == reference.get_model_names() == ["zeta", "alpha", "red", "blue"]
    rows = router.get_model_list()
    assert rows == reference.get_model_list()
    assert [row["model_name"] for row in rows] == ["zeta", "alpha", "red", "blue", "blue"]


def test_settings_invalid_alias(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    with pytest.raises(ValueError, match="model_group_alias"):
        router.update_settings(model_group_alias={"bad": 7})
    router.update_settings(timeout=5)
    router.set_model_list([])
    assert (router.timeout, router.model_group_alias) == (5, reference.model_group_alias)
    assert router.model_list == []
