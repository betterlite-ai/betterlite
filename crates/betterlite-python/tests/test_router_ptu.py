import asyncio
import json
from copy import deepcopy
from typing import Final

import pytest
import test_router_class as checks
from completion_server import GOOD_KEY, GOOD_MODEL, CompletionServer
from pydantic import JsonValue, TypeAdapter
from test_router_calls import PROMPT, reply
from test_router_class import REFERENCE, deployment_ids, discarding
from test_router_defaults import PTU_TERMS

from betterlite import Router
from betterlite.types.router import DeploymentCatalog

FLAG: Final = "LITELLM_ENABLE_PTU_COST_ATTRIBUTION"
provider = checks.provider
recorded = checks.recorded
restore_router_globals = checks.restore_router_globals


def reference_id(entry: dict[str, JsonValue]) -> str:
    with discarding(REFERENCE.Router([deepcopy(entry)])) as reference:
        (row,) = reference.model_list
        return TypeAdapter(str).validate_python(row["model_info"]["id"])


def test_ptu_production_id(
    monkeypatch: pytest.MonkeyPatch, provider: CompletionServer,
    recorded: list[dict[str, JsonValue]],
) -> None:
    monkeypatch.setenv(FLAG, "True")
    monkeypatch.setenv("LITELLM_ENVIRONMENT", "production")
    entry: dict[str, JsonValue] = {
        "model_name": "chat",
        "litellm_params": {
            "model": f"openai/{GOOD_MODEL}", "api_base": provider.url, "api_key": GOOD_KEY,
            "response_format": {"type": "json_object"},
        },
    }
    pinned = reference_id(entry)
    production: dict[str, JsonValue] = {
        **PTU_TERMS, "id": pinned, "supported_environments": ["production"],
    }
    entries: list[dict[str, JsonValue]] = [
        {**entry, "model_info": {"supported_environments": ["development"]}},
        {**entry, "model_info": production},
    ]
    with discarding(REFERENCE.Router(deepcopy(entries))) as reference:
        router = Router(entries, num_retries=0)
        assert deployment_ids(router) == deployment_ids(reference) == ([pinned], {pinned: 0})
        for rows in (router.model_list, reference.model_list):
            (active,) = rows
            assert active["model_info"]["supported_environments"] == ["production"]
    (settings,) = recorded
    assert settings["generated_ids"] == [pinned, None]
    assert settings["model_list"] == entries
    answer = asyncio.run(router.acompletion("chat", PROMPT))
    (sent,) = provider.calls
    assert sent["body"]["model"] == reply(answer).model == GOOD_MODEL


def reservation(organizations: list[JsonValue] | str | None) -> dict[str, JsonValue]:
    params: dict[str, JsonValue] = {"model": "openai/gpt-4o", "metadata": {"source": "ptu"}}
    if organizations is not None:
        params["organization"] = organizations
    return {"model_name": "reserved", "litellm_params": params, "model_info": PTU_TERMS.copy()}


def check_rejected(entries: list[dict[str, JsonValue]], field: str) -> None:
    with pytest.raises(ValueError, match=field):
        REFERENCE.Router(deepcopy(entries))
    with pytest.raises(ValueError, match=field):
        Router(entries)


def test_ptu_empty_organizations(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv(FLAG, "True")
    entry = reservation([])
    with discarding(REFERENCE.Router([deepcopy(entry)])) as reference:
        router = Router([entry])
        assert router.model_list == reference.model_list == []
        assert router.model_id_to_deployment_index_map == {}
        assert reference.model_id_to_deployment_index_map == {}


@pytest.mark.parametrize("organizations", [None, ["one"], "single"])
def test_ptu_missing_id(
    monkeypatch: pytest.MonkeyPatch, organizations: list[JsonValue] | str | None,
) -> None:
    monkeypatch.setenv(FLAG, "True")
    entry = reservation(organizations)
    with pytest.raises(ValueError, match=r"model_info\.id") as expected:
        REFERENCE.Router([deepcopy(entry)])
    with pytest.raises(ValueError, match=r"model_info\.id") as actual:
        Router([entry])
    entry["model_info"] = {**PTU_TERMS, "id": "unique"}
    assert reference_id(entry) == "unique"
    assert deployment_ids(Router([entry])) == (["unique"], {"unique": 0})
    entry["model_info"] = {**PTU_TERMS, "db_model": True}
    generated = reference_id(entry)
    assert generated in str(actual.value)
    assert generated in str(expected.value)
    assert deployment_ids(Router([entry])) == ([generated], {generated: 0})
    monkeypatch.setenv(FLAG, "False")
    entry["model_info"] = PTU_TERMS.copy()
    assert reference_id(entry) == generated
    assert deployment_ids(Router([entry])) == ([generated], {generated: 0})


def test_ptu_duplicate_id(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv(FLAG, "True")
    entry = reservation(["east", "west"])
    entry["model_info"] = {**PTU_TERMS, "id": "42"}
    with discarding(REFERENCE.Router([deepcopy(entry)])) as reference:
        router = Router([entry])
        assert deployment_ids(router) == deployment_ids(reference) == (["42", "42"], {"42": 1})
    other = reservation([])
    other["model_info"] = {"id": 42}
    check_rejected([entry, other], r"model_info\.id.*42")


@pytest.mark.parametrize("identifier", [None, ""])
def test_ptu_unusable_id(monkeypatch: pytest.MonkeyPatch, identifier: str | None) -> None:
    monkeypatch.setenv(FLAG, "True")
    monkeypatch.setenv("LITELLM_ENVIRONMENT", "production")
    entry = reservation(None)
    entry["model_info"] = {**PTU_TERMS, "id": identifier, "supported_environments": ["staging"]}
    check_rejected([entry], r"model_info\.id")


@pytest.mark.parametrize("flag", [None, "", "1"])
def test_ptu_default_off(monkeypatch: pytest.MonkeyPatch, flag: str | None) -> None:
    if flag is None:
        monkeypatch.delenv(FLAG, raising=False)
    else:
        monkeypatch.setenv(FLAG, flag)
    entry = reservation(None)
    generated = reference_id(entry)
    assert deployment_ids(Router([entry])) == ([generated], {generated: 0})


@pytest.mark.parametrize("field", [
    "ptu_count", "cost_per_ptu_per_hour", "team_id", "ptu_effective_from",
])
def test_ptu_terms_before_id(monkeypatch: pytest.MonkeyPatch, field: str) -> None:
    monkeypatch.setenv(FLAG, "True")
    entry = reservation(None)
    terms = PTU_TERMS.copy()
    del terms[field]
    entry["model_info"] = terms
    check_rejected([entry], field)


def test_ptu_zero_rate(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv(FLAG, " true ")
    entry = reservation(None)
    entry["model_info"] = {**PTU_TERMS, "cost_per_ptu_per_hour": 0}
    check_rejected([entry], r"model_info\.id")


def test_ptu_partial_database(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv(FLAG, "True")
    entry: dict[str, JsonValue] = {
        "model_name": "database",
        "litellm_params": {"model": "gpt-4o", "input_cost_per_token": 1},
        "model_info": {"db_model": True, "ptu_count": 1},
    }
    generated = reference_id(entry)
    assert deployment_ids(Router([entry])) == ([generated], {generated: 0})


def test_catalog_plain_settings() -> None:
    entry = reservation(None)
    entry["model_info"] = {"db_model": True}
    pinned: dict[str, JsonValue] = {**entry, "model_info": {"id": "pinned"}}
    settings: dict[str, JsonValue] = {"model_list": [entry, pinned]}
    catalog = DeploymentCatalog(json.dumps(settings))
    assert catalog.by_id == {reference_id(entry): 0, "pinned": 1}
    settings["generated_ids"] = ["original", "unused"]
    assert DeploymentCatalog(json.dumps(settings)).by_id == {"original": 0, "pinned": 1}
