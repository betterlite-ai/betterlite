from typing import Final, TypedDict

from fastapi.testclient import TestClient
from litellm.proxy._types import ReconcileOutcome
from pydantic import JsonValue

from b824 import fakes

CREATE_PATH: Final = "/access_group/new"


class Input(TypedDict):
    calls: list[fakes.CallFields]


class NewBody(TypedDict):
    access_group: str
    model_names: list[str] | None
    model_ids: list[str] | None


class UpdateBody(TypedDict):
    model_names: list[str] | None
    model_ids: list[str] | None


class DeploymentEffect(TypedDict):
    model_id: str
    model_name: str
    model_info: JsonValue


class Effects(TypedDict):
    deployments: list[DeploymentEffect]
    budget_groups: list[str]
    budgets: list[str]
    operations: list[str]


class Answer(TypedDict):
    status: int
    body: JsonValue
    effects: Effects


def outcome_for(call: fakes.CallFields) -> ReconcileOutcome:
    still = call["reload_still_desired"]
    after = call["reload_live_after"]
    desired = None if still is None else frozenset(still)
    live = None if after is None else frozenset(after)
    return ReconcileOutcome(desired, live)


def effects_of(
    model_table: fakes.ModelTable, budget_table: fakes.BudgetTable, budgets: list[str]
) -> Effects:
    deployments: list[DeploymentEffect] = [
        DeploymentEffect(
            model_id=deployment.model_id,
            model_name=deployment.model_name,
            model_info=deployment.model_info,
        )
        for deployment in model_table.deployments
    ]
    groups = [link.access_group_name for link in budget_table.links]
    return Effects(
        deployments=deployments,
        budget_groups=groups,
        budgets=budgets,
        operations=model_table.operations,
    )


def answer_for(call: fakes.CallFields) -> Answer:
    operations: list[str] = []
    model_table = fakes.ModelTable(call, operations)
    budget_table = fakes.BudgetTable(call, operations)
    caller = fakes.Caller(operations)
    fakes.PROXY.prisma_client = (
        fakes.FakePrisma(model_table, budget_table) if call["database"] else None
    )
    names = call["router_model_names"]
    fakes.PROXY.llm_router = (
        None
        if names is None
        else fakes.FakeRouter(names, call["live_before"], operations)
    )
    fakes.PROXY.user_api_key_cache = caller
    fakes.PROXY.proxy_config = fakes.FakeProxyConfig(operations)
    fakes.PROXY.outcome = outcome_for(call)
    client = TestClient(fakes.App(caller), raise_server_exceptions=False)
    if call["function"] == "create":
        body = NewBody(
            access_group=call["access_group"],
            model_names=call["model_names"],
            model_ids=call["model_ids"],
        )
        response = client.post(CREATE_PATH, json=body)
    elif call["function"] == "update":
        update_body = UpdateBody(
            model_names=call["model_names"], model_ids=call["model_ids"]
        )
        response = client.put(
            f"/access_group/{call['access_group']}/update", json=update_body
        )
    else:
        response = client.delete(f"/access_group/{call['access_group']}/delete")
    return Answer(
        status=response.status_code,
        body=fakes.BODY.validate_json(response.content),
        effects=effects_of(model_table, budget_table, call["budgets"]),
    )


def run(input_value: Input) -> list[Answer]:
    return [
        answer_for(call)
        for call in input_value["calls"]
    ]
