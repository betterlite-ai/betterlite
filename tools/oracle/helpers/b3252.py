from typing import Final, Literal, TypedDict

from litellm.proxy.management_endpoints.policy_endpoints import endpoints
from pydantic import JsonValue, TypeAdapter

RECORDS: Final[TypeAdapter[list[dict[str, JsonValue]]]] = TypeAdapter(list[dict[str, JsonValue]])


class CleanLineInput(TypedDict):
    function: Literal["clean_line"]
    line: str


class ParseVariationsInput(TypedDict):
    function: Literal["parse_variations"]
    text: str
    competitors: list[str]


class BuildDefinitionsInput(TypedDict):
    function: Literal["build_definitions"]
    template_id: str
    competitors: list[str]
    brand_name: str
    variations: dict[str, list[str]]


class RefinementPromptInput(TypedDict):
    function: Literal["refinement_prompt"]
    instruction: str
    existing_competitors: list[str]
    brand_name: str


class LocalTemplateIdsInput(TypedDict):
    function: Literal["local_template_ids"]


class LocalTemplateInput(TypedDict):
    function: Literal["local_template"]
    template_id: str


Input = (
    CleanLineInput
    | ParseVariationsInput
    | BuildDefinitionsInput
    | RefinementPromptInput
    | LocalTemplateIdsInput
    | LocalTemplateInput
)


def find_template(
    templates: list[dict[str, JsonValue]], template_id: str
) -> dict[str, JsonValue] | None:
    for record in templates:
        if record["id"] == template_id:
            return record
    return None


def run(input_value: Input) -> JsonValue:
    match input_value["function"]:
        case "clean_line":
            return {"name": endpoints._clean_competitor_line(input_value["line"])}  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/policy_endpoints/endpoints.py#L901-L904
        case "parse_variations":
            parsed = endpoints._parse_variations_response(input_value["text"], input_value["competitors"])  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/policy_endpoints/endpoints.py#L942-L960
            return {"variations": TypeAdapter(JsonValue).validate_python(parsed)}
        case "build_definitions":
            templates = RECORDS.validate_python(endpoints._load_policy_templates_from_local_backup())  # type: ignore[misc]  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownArgumentType, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/policy_endpoints/endpoints.py#L610-L623
            template = find_template(templates, input_value["template_id"])
            if template is None:
                raise ValueError("template not found: " + input_value["template_id"])
            definitions: list[JsonValue] = []
            if "guardrailDefinitions" in template:
                definitions = TypeAdapter(list[JsonValue]).validate_python(
                    template["guardrailDefinitions"]
                )
            enriched = TypeAdapter(JsonValue).validate_python(endpoints._build_competitor_guardrail_definitions(definitions, input_value["competitors"], input_value["brand_name"], input_value["variations"]))  # type: ignore[misc]  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownArgumentType, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/policy_endpoints/endpoints.py#L990-L1024
            return {"definitions": enriched}
        case "refinement_prompt":
            prompt = endpoints._build_refinement_prompt(input_value["instruction"], input_value["existing_competitors"], input_value["brand_name"])  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/policy_endpoints/endpoints.py#L756-L770
            return {"prompt": prompt}
        case "local_template_ids":
            records = RECORDS.validate_python(endpoints._load_policy_templates_from_local_backup())  # type: ignore[misc]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownArgumentType, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/policy_endpoints/endpoints.py#L610-L623
            return {"ids": [record["id"] for record in records]}
        case "local_template":
            records = RECORDS.validate_python(endpoints._load_policy_templates_from_local_backup())  # type: ignore[misc]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownArgumentType, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/policy_endpoints/endpoints.py#L610-L623
            return {"template": find_template(records, input_value["template_id"])}
