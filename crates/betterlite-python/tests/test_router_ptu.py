import asyncio
import json
from copy import deepcopy
from typing import Final
from uuid import UUID

import pytest
import test_router_class as checks
from completion_server import GOOD_KEY, GOOD_MODEL, CompletionServer
from pydantic import JsonValue
from test_model_info import REFERENCE_COST
from test_router_calls import PROMPT, hidden, reply
from test_router_class import REFERENCE, deployment_ids, discarding
from test_router_defaults import PTU_TERMS

from betterlite import Router, model_cost
from betterlite.types.router import DeploymentCatalog

FLAG: Final = "LITELLM_ENABLE_PTU_COST_ATTRIBUTION"
UUID_VERSION: Final = 4
INVERTED: Final[dict[str, JsonValue]] = {**PTU_TERMS, "ptu_effective_to": "2024-01-01T00:00:00Z"}
provider, recorded = checks.provider, checks.recorded
restore_router_globals = checks.restore_router_globals


def reservation(org: JsonValue = None, url: str = "", /, **info: JsonValue) -> dict[str, JsonValue]:
    params: dict[str, JsonValue] = {"model": f"openai/{GOOD_MODEL}", "metadata": {"source": "ptu"}}
    if org is not None:
        params["organization"] = org
    if url:
        params.update(api_base=url, api_key=GOOD_KEY, response_format={"type": "json_object"})
    return {"model_name": "chat", "litellm_params": params, "model_info": info}


def reference_id(entry: dict[str, JsonValue]) -> str:
    with discarding(REFERENCE.Router([deepcopy(entry)])) as reference:
        return next(iter(reference.model_id_to_deployment_index_map))


def test_ptu_production_id(monkeypatch: pytest.MonkeyPatch, provider: CompletionServer,
                           recorded: list[dict[str, JsonValue]]) -> None:
    monkeypatch.setenv(FLAG, "True")
    monkeypatch.setenv("LITELLM_ENVIRONMENT", "production")
    pinned = reference_id(entry := reservation(None, provider.url))
    prod: dict[str, JsonValue] = dict(PTU_TERMS, id=pinned, supported_environments=["production"])
    entry["model_info"] = {"supported_environments": ["development"]}
    entries: list[dict[str, JsonValue]] = [entry, {**entry, "model_info": prod}]
    with discarding(REFERENCE.Router(deepcopy(entries))) as reference:
        router = Router(entries, num_retries=0)
        assert deployment_ids(router) == deployment_ids(reference) == ([pinned], {pinned: 0})
        for rows in (router.model_list, reference.model_list):
            assert rows[0]["model_info"]["supported_environments"] == ["production"]
    assert recorded[0]["generated_ids"] == [pinned, None]
    assert recorded[0]["model_list"] == entries
    answer = reply(asyncio.run(router.acompletion("chat", PROMPT)))
    (sent,) = provider.calls
    assert sent["body"].get("model") == answer.model == GOOD_MODEL
    assert hidden(answer, "model_id") == pinned


def check_rejected(entries: list[dict[str, JsonValue]], field: str) -> tuple[str, str]:
    with pytest.raises(ValueError, match=field) as expected:
        REFERENCE.Router(deepcopy(entries))
    with pytest.raises(ValueError, match=field) as actual:
        Router(entries)
    return str(expected.value), str(actual.value)


def test_ptu_empty_organizations(monkeypatch: pytest.MonkeyPatch,
                                 recorded: list[dict[str, JsonValue]]) -> None:
    monkeypatch.setenv(FLAG, "True")
    for terms in (PTU_TERMS, INVERTED, dict(PTU_TERMS, id=None)):
        entry = reservation([], **terms)
        with discarding(REFERENCE.Router([deepcopy(entry)])) as reference:
            assert deployment_ids(Router([entry])) == deployment_ids(reference) == ([], {})
    assert recorded[-1]["generated_ids"] == [None]
    check_rejected([reservation(["east"], **INVERTED)], "ptu_effective_to")
    entry = reservation(["east", "west"], id="42", **PTU_TERMS)
    with discarding(REFERENCE.Router([deepcopy(entry)])) as ref:
        assert deployment_ids(Router([entry])) == deployment_ids(ref) == (["42", "42"], {"42": 1})
    check_rejected([entry, reservation([], id=42, **INVERTED)], r"model_info\.id.*42")
    monkeypatch.delenv(FLAG)
    entries = [reservation([], **INVERTED), reservation(["east", "west"], id=None, **PTU_TERMS)]
    Router(entries)
    assert recorded[-1]["model_list"] == entries


@pytest.mark.parametrize("orgs", ["single", ["east", "west"], [None, "west"], ["east", None]])
def test_ptu_null_id(monkeypatch: pytest.MonkeyPatch, provider: CompletionServer,
                     orgs: JsonValue) -> None:
    monkeypatch.setenv(FLAG, "True")
    entry = reservation(orgs, provider.url, id=None, db_model=True, **PTU_TERMS)
    router = Router([entry], num_retries=0)
    with discarding(REFERENCE.Router([deepcopy(entry)])) as reference:
        names = [orgs] if orgs == "single" else orgs
        assert [row["litellm_params"].get("organization") for row in router.model_list] == names
        for ids, index in (deployment_ids(reference), deployment_ids(router)):
            assert (list(index), list(index.values())) == (ids, list(range(len(ids))))
            assert all(UUID(key).version == UUID_VERSION for key in index)
        ours, theirs = deployment_ids(router)[1], deployment_ids(reference)[1]
        for key, expected in zip(ours, theirs, strict=True):
            assert model_cost[key] == REFERENCE_COST.model_cost[expected]
            assert hidden(reply(router.completion(key, PROMPT)), "model_id") == key


@pytest.mark.parametrize("org", [None, ["one"], "single"])
@pytest.mark.parametrize("rate", [0, PTU_TERMS["cost_per_ptu_per_hour"]])
def test_ptu_missing_id(monkeypatch: pytest.MonkeyPatch, org: JsonValue, rate: JsonValue) -> None:
    monkeypatch.setenv(FLAG, "True")
    entry = reservation(org, **{**PTU_TERMS, "cost_per_ptu_per_hour": rate})
    errors = check_rejected([entry], r"model_info\.id")
    entry["model_info"] = {**PTU_TERMS, "id": "unique"}
    assert deployment_ids(Router([entry])) == ([reference_id(entry)], {"unique": 0})
    for flag in ("True", "False", "", "1", None):
        monkeypatch.delenv(FLAG)
        if flag is not None:
            monkeypatch.setenv(FLAG, flag)
        entry["model_info"] = {**PTU_TERMS, "db_model": flag == "True"}
        generated = reference_id(entry)
        assert all(generated in message for message in errors)
        assert deployment_ids(Router([entry])) == ([generated], {generated: 0})


def test_ptu_invalid_config(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv(FLAG, " true ")
    monkeypatch.setenv("LITELLM_ENVIRONMENT", "production")
    for identifier in (None, ""):
        entry = reservation(id=identifier, supported_environments=["staging"], **PTU_TERMS)
        check_rejected([entry], r"model_info\.id")
    for field in PTU_TERMS:
        terms = {key: value for key, value in PTU_TERMS.items() if key != field}
        check_rejected([reservation(**terms)], field)
    window = reservation(team_id="tenant", ptu_effective_from=PTU_TERMS["ptu_effective_from"])
    assert deployment_ids(Router([window]))[0] == [reference_id(window)]
    partial = reservation(db_model=True, ptu_count=1)
    assert deployment_ids(Router([partial]))[0] == [reference_id(partial)]


def test_catalog_plain_settings() -> None:
    entry = reservation(db_model=True)
    settings: dict[str, JsonValue] = {"model_list": [entry, reservation(id="pinned")]}
    assert DeploymentCatalog(json.dumps(settings)).by_id == {reference_id(entry): 0, "pinned": 1}
    settings["generated_ids"] = ["", "second"]
    assert DeploymentCatalog(json.dumps(settings)).by_id == {"": 0, "pinned": 1}
    settings["model_list"] = [reservation([None, "west"], id=None)]
    assert DeploymentCatalog(json.dumps(settings)).by_id == {"": 0, "second": 1}
    for size in (1, 3):
        settings["generated_ids"] = [str(index) for index in range(size)]
        with pytest.raises(ValueError, match="generated_ids"):
            DeploymentCatalog(json.dumps(settings))
