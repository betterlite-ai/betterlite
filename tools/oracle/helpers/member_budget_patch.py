from datetime import UTC, datetime
from typing import Literal, TypeAlias, TypedDict, cast

from litellm.proxy._types import TeamMemberUpdateRequest
from litellm.proxy.management_endpoints.common_utils import (
    _has_meaningful_budget_limit,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_utils.py#L512-L515
    _is_set_budget_value,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_utils.py#L504-L509
    _prisma_value,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_utils.py#L488-L489
    member_budget_patch,
)

Json: TypeAlias = None | bool | int | float | str | list["Json"] | dict[str, "Json"]


class ScalarValue(TypedDict):
    kind: Literal["scalar"]
    value: Json


class SequenceValue(TypedDict):
    kind: Literal["tuple", "list"]
    items: list["PrismaValueInput"]


PrismaValueInput: TypeAlias = ScalarValue | SequenceValue


class PatchCall(TypedDict):
    function: Literal["member_budget_patch"]
    fields: dict[str, Json]


class PrismaCall(TypedDict):
    function: Literal["prisma_value"]
    value: PrismaValueInput


class IsSetCall(TypedDict):
    function: Literal["is_set_budget_value"]
    value: PrismaValueInput


class MeaningfulCall(TypedDict):
    function: Literal["has_meaningful_budget_limit"]
    values: dict[str, PrismaValueInput]


Input: TypeAlias = PatchCall | PrismaCall | IsSetCall | MeaningfulCall


def actual_value(value: PrismaValueInput) -> object:
    match value["kind"]:
        case "scalar":
            return value["value"]
        case "list":
            return [actual_value(item) for item in value["items"]]
        case "tuple":
            return tuple(actual_value(item) for item in value["items"])


def describe_actual(value: object) -> Json:
    if isinstance(value, tuple):
        items = cast("tuple[object, ...]", value)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_utils.py#L488-L489
        return {"kind": "tuple", "items": [describe_actual(item) for item in items]}
    if isinstance(value, list):
        items = cast("list[object]", value)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_utils.py#L488-L489
        return {"kind": "list", "items": [describe_actual(item) for item in items]}
    return {"kind": "scalar", "value": cast("Json", value)}  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_utils.py#L488-L489


def zulu(value: datetime) -> str:
    return value.astimezone(UTC).isoformat().replace("+00:00", "Z")


def render_value(value: object) -> Json:
    if isinstance(value, datetime):
        return zulu(value)
    # member_budget_patch returns Mapping[str, object]; every other value is already JSON-shaped
    return cast("Json", value)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_utils.py#L492-L501


def run(input_value: Input) -> Json:
    match input_value["function"]:
        case "member_budget_patch":
            request = TeamMemberUpdateRequest.model_validate(
                {"team_id": "team", "user_id": "member", **input_value["fields"]}
            )
            patch = member_budget_patch(request)
            return {column: render_value(value) for column, value in patch.items()}
        case "prisma_value":
            return describe_actual(_prisma_value(actual_value(input_value["value"])))
        case "is_set_budget_value":
            return _is_set_budget_value(actual_value(input_value["value"]))
        case "has_meaningful_budget_limit":
            values: dict[str, object] = {
                field: actual_value(value) for field, value in input_value["values"].items()
            }
            return _has_meaningful_budget_limit(values)
