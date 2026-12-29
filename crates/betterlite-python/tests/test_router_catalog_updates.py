import asyncio
from copy import deepcopy
from typing import Final

import litellm
import pytest
import test_router_catalog as cases
from litellm.exceptions import BadRequestError as ReferenceBadRequest
from litellm.types.router import RouterRateLimitError as ReferenceLimitError
from opentelemetry.trace import INVALID_SPAN_CONTEXT, NonRecordingSpan
from pydantic import JsonValue
from test_router_calls import PROMPT, hidden
from test_router_catalog import MODELS, POOL, AuthBucket, Peer, compare_settings

import betterlite
from betterlite import Router
from betterlite.exceptions import BadRequestError
from betterlite.types.router import RetryPolicy, RouterRateLimitError

routers = cases.routers
red_pair = cases.red_pair
provider = cases.provider
SPAN: Final = "litellm_parent_otel_span"
REFERENCE_BAD_REQUEST: Final[type[ReferenceBadRequest]] = ReferenceBadRequest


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


def test_settings_reset() -> None:
    router = Router(retry_policy=RetryPolicy(DefaultRetries=1))
    router.routing_strategy_args = {"ttl": 42}
    router.reset()
    assert router.get_settings()["retry_policy"] is None
    assert router.get_settings()["routing_strategy_args"] == {"ttl": 42}
    router.set_model_list([])
    assert router.retry_policy is None
    assert router.routing_strategy_args == {"ttl": 42}


def test_settings_models(routers: tuple[Router, Peer]) -> None:
    router, reference = routers
    policy = RetryPolicy(DefaultRetries=1)
    router.update_settings(routing_groups=[POOL], model_group_retry_policy={"red": policy})
    reference.update_settings(
        routing_groups=[MODELS.RoutingGroup(**POOL.model_dump())],
        model_group_retry_policy={"red": MODELS.RetryPolicy(DefaultRetries=1)},
    )
    compare_settings(router, reference)
    assert router.model_group_retry_policy == {"red": policy}
    assert policy.model_dump() == reference.model_group_retry_policy["red"].model_dump()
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
