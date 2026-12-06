from fastapi import HTTPException
from litellm.proxy._types import ResetSpendRequest
from litellm.proxy.management_endpoints import team_endpoints
from pydantic import JsonValue, ValidationError

from .tables import (
    BudgetTable,
    Counters,
    MembershipTable,
    budget_ids,
    caller_auth,
    membership_row,
    proxy_module,
)
from .types import BUDGET_RESULT, CALL, COUNTER_KEY, JSON, SPEND, Answer, Call


def result(  # noqa: E501, PLR0913  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L3880-L4130
    call: Call,
    status: int,
    detail: JsonValue,
    table: MembershipTable,
    budgets: BudgetTable,
    counters: Counters,
) -> Answer:
    key = COUNTER_KEY.format(user_id=call["user_id"], team_id=call["team_id"])
    published = counters.published.get(key)
    return {
        "status": status,
        "detail": detail,
        "spend_writes": list(table.spend_writes),
        "budget_writes": list(table.budget_writes),
        "budget_reads": list(budgets.reads),
        "member_reads": list(table.member_reads),
        "counter": None if published is None else SPEND.validate_python(published),
    }


def empty(status: int, detail: JsonValue) -> Answer:
    return {
        "status": status,
        "detail": detail,
        "spend_writes": [],
        "budget_writes": [],
        "budget_reads": [],
        "member_reads": [],
        "counter": None,
    }


def validation_issues(error: ValidationError) -> list[JsonValue]:
    issues: list[JsonValue] = []
    for issue in error.errors(include_url=False):
        loc: list[JsonValue] = ["body"]
        loc.extend(issue["loc"])
        issue_value: dict[str, JsonValue] = {"type": issue["type"], "loc": loc, "msg": issue["msg"]}
        issues.append(issue_value)
    return issues


async def spend_answer(input_value: dict[str, JsonValue]) -> Answer:
    call = CALL.validate_python(input_value)
    try:
        data = ResetSpendRequest.model_validate(call.get("body"))
    except ValidationError as error:
        return empty(422, JSON.validate_python(validation_issues(error)))
    table = MembershipTable(membership_row(call))
    budgets = BudgetTable(budget_ids(call))
    counters = Counters()
    proxy_module(call, table, budgets, counters)
    try:
        response = await team_endpoints.reset_team_member_spend_fn(  # noqa: E501  # type: ignore[misc]  # pyright: ignore[reportAny, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L3970-L4033
            team_id=call["team_id"],
            user_id=call["user_id"],
            data=data,
            user_api_key_dict=caller_auth(call["caller"]),
        )
    except HTTPException as error:
        return result(
            call, error.status_code, JSON.validate_python(error.detail), table, budgets, counters
        )
    return result(call, 200, JSON.validate_python(response), table, budgets, counters)  # noqa: E501  # type: ignore[misc]  # pyright: ignore[reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L4032


async def budget_answer(input_value: dict[str, JsonValue]) -> Answer:
    call = CALL.validate_python(input_value)
    table = MembershipTable(membership_row(call))
    budgets = BudgetTable(budget_ids(call))
    counters = Counters()
    proxy_module(call, table, budgets, counters)
    try:
        response = await team_endpoints.reset_team_member_budget_fn(  # noqa: E501  # type: ignore[misc]  # pyright: ignore[reportAny, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L4069-L4123
            team_id=call["team_id"],
            user_id=call["user_id"],
            user_api_key_dict=caller_auth(call["caller"]),
        )
    except HTTPException as error:
        return result(
            call, error.status_code, JSON.validate_python(error.detail), table, budgets, counters
        )
    validated = BUDGET_RESULT.validate_python(response)  # noqa: E501  # type: ignore[misc]  # pyright: ignore[reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4871-L4876
    return result(
        call, 200, JSON.validate_json(validated.model_dump_json()), table, budgets, counters
    )
