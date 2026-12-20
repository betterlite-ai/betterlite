from typing import TypedDict

from litellm.proxy.management_endpoints.scim.scim_v2 import _parse_scim_eq_filter  # isort: skip  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/scim/scim_v2.py#L1556-L1565
from pydantic import JsonValue, TypeAdapter

_JSON: TypeAdapter[JsonValue] = TypeAdapter(JsonValue)


class Input(TypedDict):
    filter: str


class Parsed(TypedDict):
    attribute: str
    value: str


def run(input_value: Input) -> JsonValue:
    parsed = _parse_scim_eq_filter(input_value["filter"])
    if parsed is None:
        return None
    attribute, value = parsed
    answer: Parsed = {"attribute": attribute, "value": value}
    return _JSON.validate_python(answer)
