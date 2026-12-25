from collections.abc import Mapping
from datetime import UTC, datetime
from typing import Literal, TypeAlias, TypedDict, cast

from litellm.proxy._types import TeamMemberUpdateRequest
from litellm.proxy.management_endpoints.common_utils import (
    _has_meaningful_budget_limit,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_utils.py#L512-L515
    _is_set_budget_value,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_utils.py#L504-L509
    _prisma_value,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_utils.py#L488-L489
    member_budget_patch,
)
from pydantic import JsonValue

ActualValue: TypeAlias = JsonValue | list["ActualValue"] | tuple["ActualValue", ...]


class ScalarValue(TypedDict):
    kind: Literal["scalar"]
    value: JsonValue


class ListValue(TypedDict):
    kind: Literal["list"]
    items: list["PrismaValue"]


class TupleValue(TypedDict):
    kind: Literal["tuple"]
    items: list["PrismaValue"]


PrismaValue: TypeAlias = ScalarValue | ListValue | TupleValue


class PatchCall(TypedDict):
    function: Literal["member_budget_patch"]
    fields: dict[str, JsonValue]


class PrismaCall(TypedDict):
    function: Literal["prisma_value"]
    value: PrismaValue


class IsSetCall(TypedDict):
    function: Literal["is_set_budget_value"]
    value: PrismaValue


class MeaningfulCall(TypedDict):
    function: Literal["has_meaningful_budget_limit"]
    values: dict[str, PrismaValue]


Input: TypeAlias = PatchCall | PrismaCall | IsSetCall | MeaningfulCall


def actual_value(value: PrismaValue) -> ActualValue:
    match value["kind"]:
        case "scalar":
            return value["value"]
        case "list":
            converted = list[ActualValue]()
            for item in value["items"]:
                converted.append(actual_value(item))
            return converted
        case "tuple":
            return tuple(actual_value(item) for item in value["items"])


def describe_actual(value: ActualValue) -> PrismaValue:
    match value:
        case tuple():
            return TupleValue(kind="tuple", items=[describe_actual(item) for item in value])
        case list():
            return ListValue(kind="list", items=[describe_actual(item) for item in value])
        case dict():
            return ScalarValue(kind="scalar", value=value)
        case None | bool() | int() | float() | str():
            return ScalarValue(kind="scalar", value=value)


def run(input_value: Input) -> JsonValue | PrismaValue:
    match input_value["function"]:
        case "member_budget_patch":
            payload: dict[str, JsonValue] = {"team_id": "team", "user_id": "member"}
            payload.update(input_value["fields"])
            request = TeamMemberUpdateRequest.model_validate(payload)
            patch = cast(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_utils.py#L492-L501
                Mapping[str, JsonValue | datetime], member_budget_patch(request)
            )
            rendered: dict[str, JsonValue] = {}
            for column, value in patch.items():
                match value:
                    case datetime():
                        rendered[column] = value.astimezone(UTC).isoformat().replace("+00:00", "Z")
                    case list() | dict() | None | bool() | int() | float() | str():
                        rendered[column] = value
            return rendered
        case "prisma_value":
            return describe_actual(
                cast(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/common_utils.py#L488-L489
                    ActualValue, _prisma_value(actual_value(input_value["value"]))
                )
            )
        case "is_set_budget_value":
            return _is_set_budget_value(actual_value(input_value["value"]))
        case "has_meaningful_budget_limit":
            return _has_meaningful_budget_limit(
                {field: actual_value(value) for field, value in input_value["values"].items()}
            )
