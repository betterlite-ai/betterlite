import asyncio
import json
from copy import deepcopy
from typing import Final
from uuid import UUID

import pytest
import test_router_class as checks
from completion_server import GOOD_KEY, GOOD_MODEL, CompletionServer
from pydantic import JsonValue, TypeAdapter
from test_router_calls import PROMPT, hidden, reply
from test_router_class import REFERENCE, deployment_ids, discarding
from test_router_defaults import PTU_TERMS

from betterlite import Router
from betterlite.types.router import DeploymentCatalog

FLAG: Final = "LITELLM_ENABLE_PTU_COST_ATTRIBUTION"
UUID_VERSION: Final = 4
INVERTED: Final[dict[str, JsonValue]] = {**PTU_TERMS, "ptu_effective_to": "2024-01-01T00:00:00Z"}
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


def check_rejected(entries: list[dict[str, JsonValue]], field: str) -> tuple[str, str]:
    with pytest.raises(ValueError, match=field) as expected:
        REFERENCE.Router(deepcopy(entries))
    with pytest.raises(ValueError, match=field) as actual:
        Router(entries)
    return str(expected.value), str(actual.value)


@pytest.mark.parametrize("terms", [PTU_TERMS, INVERTED])
def test_ptu_empty_organizations(
    monkeypatch: pytest.MonkeyPatch, terms: dict[str, JsonValue],
) -> None:
    monkeypatch.setenv(FLAG, "True")
    entry = reservation([])
    entry["model_info"] = terms
    with discarding(REFERENCE.Router([deepcopy(entry)])) as reference:
        router = Router([entry])
        assert deployment_ids(router) == deployment_ids(reference) == ([], {})


def test_ptu_null_id(monkeypatch: pytest.MonkeyPatch, provider: CompletionServer) -> None:
    monkeypatch.setenv(FLAG, "True")
    entry: dict[str, JsonValue] = {
        "model_name": "chat", "model_info": {**PTU_TERMS, "id": None, "db_model": True},
        "litellm_params": {
            "model": f"openai/{GOOD_MODEL}", "api_base": provider.url, "api_key": GOOD_KEY,
            "organization": ["east", "west"],
        },
    }
    router = Router([entry], num_retries=0)
    with discarding(REFERENCE.Router([deepcopy(entry)])) as reference:
        catalogs: list[Router | checks.ReferenceRouter] = [reference, router]
        for catalog in catalogs:
            ids, index = deployment_ids(catalog)
            east, west = TypeAdapter(list[str]).validate_python(ids)
            assert UUID(east).version == UUID(west).version == UUID_VERSION
            assert east != west
            assert index == {east: 0, west: 1}
    for key in router.model_id_to_deployment_index_map:
        assert hidden(reply(router.completion(key, PROMPT)), "model_id") == key


@pytest.mark.parametrize("organizations", [None, ["one"], "single"])
@pytest.mark.parametrize("rate", [0, PTU_TERMS["cost_per_ptu_per_hour"]])
def test_ptu_missing_id(
    monkeypatch: pytest.MonkeyPatch, organizations: list[JsonValue] | str | None, rate: JsonValue,
) -> None:
    monkeypatch.setenv(FLAG, "True" if rate else " true ")
    entry = reservation(organizations)
    entry["model_info"] = {**PTU_TERMS, "cost_per_ptu_per_hour": rate}
    errors = check_rejected([entry], r"model_info\.id")
    entry["model_info"] = {**PTU_TERMS, "id": "unique"}
    assert reference_id(entry) == "unique"
    assert deployment_ids(Router([entry])) == (["unique"], {"unique": 0})
    entry["model_info"] = {**PTU_TERMS, "db_model": True}
    generated = reference_id(entry)
    assert all(generated in message for message in errors)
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
    other["model_info"] = {**INVERTED, "id": 42}
    check_rejected([entry, other], r"model_info\.id.*42")


@pytest.mark.parametrize("identifier", [None, ""])
def test_ptu_unusable_id(monkeypatch: pytest.MonkeyPatch, identifier: str | None) -> None:
    monkeypatch.setenv(FLAG, "True")
    monkeypatch.setenv("LITELLM_ENVIRONMENT", "production")
    entry = reservation(None)
    entry["model_info"] = {**PTU_TERMS, "id": identifier, "supported_environments": ["staging"]}
    check_rejected([entry], r"model_info\.id")


@pytest.mark.parametrize("flag", [None, "", "1", "False"])
def test_ptu_default_off(monkeypatch: pytest.MonkeyPatch, flag: str | None) -> None:
    if flag is None:
        monkeypatch.delenv(FLAG, raising=False)
    else:
        monkeypatch.setenv(FLAG, flag)
    entry = reservation(None)
    generated = reference_id(entry)
    assert deployment_ids(Router([entry])) == ([generated], {generated: 0})


@pytest.mark.parametrize("field", list(PTU_TERMS))
def test_ptu_terms_before_id(monkeypatch: pytest.MonkeyPatch, field: str) -> None:
    monkeypatch.setenv(FLAG, "True")
    entry = reservation(None)
    terms = PTU_TERMS.copy()
    del terms[field]
    entry["model_info"] = terms
    check_rejected([entry], field)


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
