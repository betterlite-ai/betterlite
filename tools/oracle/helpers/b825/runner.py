from datetime import datetime, timezone, tzinfo
from typing import Final
from unittest.mock import patch

from fastapi.testclient import TestClient
from litellm.proxy import proxy_server
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.auth.user_api_key_auth import user_api_key_auth
from litellm.proxy.common_utils import timezone_utils
from pydantic import JsonValue, TypeAdapter

from .inputs import Call, DatabaseInput, Input
from .models import (
    Answer,
    BudgetRow,
    BudgetState,
    DeploymentRow,
    Effect,
    LinkRow,
    LinkState,
    State,
)
from .tables import Database, FakePrisma

BODY: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
FROZEN_NOW: Final[datetime] = datetime(2026, 5, 1, tzinfo=timezone.utc)
JSON_HEADERS: Final[dict[str, str]] = {"content-type": "application/json"}
MASTER_KEY: Final = "sk-oracle-b825"


class FrozenClock:
    @staticmethod
    def now(tz: tzinfo | None = None) -> datetime:
        del tz
        return FROZEN_NOW


class AuthAnswer:
    def __init__(self, caller: UserAPIKeyAuth) -> None:
        self.caller = caller

    def __call__(self) -> UserAPIKeyAuth:
        return self.caller


def database_of(input_value: DatabaseInput | None) -> Database:
    budgets: dict[str, BudgetRow] = {}
    links: dict[str, LinkRow] = {}
    deployments: list[DeploymentRow] = []
    effects: list[Effect] = []
    if input_value is None:
        return Database(deployments, budgets, links, effects)
    for row in input_value["budgets"]:
        budgets[row["budget_id"]] = BudgetRow(
            row["budget_id"],
            row["max_budget"],
            row["soft_budget"],
            row["budget_duration"],
            row["budget_reset_at"],
        )
    for link in input_value["links"]:
        links[link["access_group_name"]] = LinkRow(
            link["access_group_name"],
            link["spend"],
            link["budget_id"],
            link["created_by"],
            link["updated_by"],
            None,
        )
    for deployment in input_value["deployments"]:
        groups: list[JsonValue] = [group for group in deployment["access_groups"]]
        model_info: dict[str, JsonValue] = {"access_groups": groups}
        deployments.append(
            DeploymentRow(deployment["model_id"], deployment["model_name"], model_info)
        )
    return Database(deployments, budgets, links, effects)


def state_of(database: Database) -> State:
    budgets: list[BudgetState] = []
    for budget_id in sorted(database.budgets):
        budget = database.budgets[budget_id]
        state = BudgetState(
            budget_id=budget.budget_id,
            max_budget=budget.max_budget,
            soft_budget=budget.soft_budget,
            budget_duration=budget.budget_duration,
        )
        if budget.budget_reset_at is not None:
            state["budget_reset_at"] = budget.budget_reset_at
        budgets.append(state)
    links: list[LinkState] = []
    for name in sorted(database.links):
        link = database.links[name]
        links.append(
            LinkState(
                access_group_name=link.access_group_name,
                spend=link.spend,
                budget_id=link.budget_id,
                created_by=link.created_by,
                updated_by=link.updated_by,
            )
        )
    return State(budgets=budgets, links=links)


def answer_for(call: Call) -> Answer:
    database = database_of(call["database"])
    url = f"/access_group/{call['access_group']}/budget"
    client = TestClient(proxy_server.app, raise_server_exceptions=False)
    prisma = None if call["database"] is None else FakePrisma(database)
    proxy_server.app.dependency_overrides.clear()
    if call["authenticated"]:
        proxy_server.app.dependency_overrides[user_api_key_auth] = AuthAnswer(
            UserAPIKeyAuth(user_id=call["caller"]["user_id"])
        )
        with (
            patch.object(proxy_server, "prisma_client", prisma),
            patch.object(timezone_utils, "datetime", FrozenClock),
        ):
            response = client.request(
                call["method"].upper(), url, content=call["body"], headers=JSON_HEADERS
            )
    else:
        with (
            patch.object(proxy_server, "prisma_client", prisma),
            patch.object(proxy_server, "master_key", MASTER_KEY),
            patch.object(timezone_utils, "datetime", FrozenClock),
        ):
            response = client.request(
                call["method"].upper(), url, content=call["body"], headers=JSON_HEADERS
            )
    proxy_server.app.dependency_overrides.clear()
    return Answer(
        status=response.status_code,
        body=BODY.validate_json(response.content),
        effects=database.effects,
        state=state_of(database),
    )


def run(input_value: Input) -> list[Answer]:
    answers = [answer_for(call) for call in input_value["calls"]]
    return answers
