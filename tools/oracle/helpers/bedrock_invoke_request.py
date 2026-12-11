from collections.abc import Callable
from typing import Final, NotRequired, Protocol, TypeAlias, TypedDict, cast

import litellm
from litellm.llms.bedrock.chat.invoke_transformations.base_invoke_transformation import (
    AmazonInvokeConfig,
)
from litellm.types.llms.bedrock import Document
from pydantic import JsonValue, TypeAdapter

from bedrock_invoke_primitives.stubs import sealed_environment, unreachable_templates

JSON: TypeAdapter[JsonValue] = TypeAdapter(JsonValue)
NAMES: TypeAdapter[list[str]] = TypeAdapter(list[str])
SETTINGS: TypeAdapter[dict[str, JsonValue]] = TypeAdapter(dict[str, JsonValue])
FAMILIES: Final = frozenset({"anthropic", "nova", "twelvelabs", "openai"})


class Message(TypedDict):
    role: str
    content: JsonValue


class CohereSettings(TypedDict):
    documents: NotRequired[list[Document] | None]
    search_queries_only: NotRequired[bool | None]
    preamble: NotRequired[str | None]
    max_tokens: NotRequired[int | None]
    temperature: NotRequired[float | None]
    p: NotRequired[float | None]
    k: NotRequired[float | None]
    prompt_truncation: NotRequired[str | None]
    frequency_penalty: NotRequired[float | None]
    presence_penalty: NotRequired[float | None]
    seed: NotRequired[int | None]
    return_prompt: NotRequired[bool | None]
    stop_sequences: NotRequired[list[str] | None]
    raw_prompting: NotRequired[bool | None]


class Request(TypedDict):
    model: str
    messages: list[Message]
    optional_params: NotRequired[dict[str, JsonValue]]
    litellm_params: NotRequired[dict[str, JsonValue]]
    headers: NotRequired[dict[str, str]]


class Transform(TypedDict):
    classic: NotRequired[dict[str, JsonValue]]
    cohere_defaults: NotRequired[list[CohereSettings]]
    requests: list[Request]


class AttributeEntry(TypedDict):
    name: str
    value: NotRequired[JsonValue]


class ConstructorRow(TypedDict):
    calls: NotRequired[list[CohereSettings]]


class Constructors(TypedDict):
    rows: NotRequired[list[ConstructorRow]]
    attributes: list[AttributeEntry]


class Input(TypedDict):
    transform: NotRequired[Transform]
    constructors: NotRequired[Constructors]


class BodyConfig(Protocol):
    def transform_request(
        self,
        *,
        model: str,
        messages: list[Message],
        optional_params: dict[str, JsonValue],
        litellm_params: dict[str, JsonValue],
        headers: dict[str, str],
    ) -> dict[str, JsonValue]: ...

    @staticmethod
    def get_bedrock_invoke_provider(model: str) -> str | None: ...


class AbcData:
    pass


ATTR: TypeAlias = JsonValue | Callable[..., JsonValue] | property | AbcData


INVOKE: BodyConfig = cast(BodyConfig, AmazonInvokeConfig())  # type: ignore[no-untyped-call]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/bedrock/chat/invoke_transformations/base_invoke_transformation.py#L78


def probe(value: JsonValue) -> JsonValue:
    values = [value]
    return JSON.validate_python(values)


def configure_classic(classic: dict[str, JsonValue]) -> None:
    ai21 = classic.get("ai21")
    if ai21 is not None:
        litellm.AmazonAI21Config(**ai21)  # type: ignore[arg-type]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/bedrock/chat/invoke_transformations/amazon_ai21_transformation.py#L39-L52
    cohere = classic.get("cohere")
    if cohere is not None:
        litellm.AmazonCohereConfig(**cohere)  # type: ignore[arg-type]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/bedrock/chat/invoke_transformations/amazon_cohere_transformation.py#L24-L33
    llama = classic.get("llama")
    if llama is not None:
        litellm.AmazonLlamaConfig(**llama)  # type: ignore[arg-type]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/bedrock/chat/invoke_transformations/amazon_llama_transformation.py#L25-L34
    mistral = classic.get("mistral")
    if mistral is not None:
        litellm.AmazonMistralConfig(**mistral)  # type: ignore[arg-type]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/bedrock/chat/invoke_transformations/amazon_mistral_transformation.py#L32-L43
    titan = classic.get("titan")
    if titan is not None:
        litellm.AmazonTitanConfig(**titan)  # type: ignore[arg-type]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/bedrock/chat/invoke_transformations/amazon_titan_transformation.py#L29-L39


def run_request(request: Request) -> JsonValue:
    messages = request["messages"]
    options = request.get("optional_params")
    optional_params: dict[str, JsonValue] = {} if options is None else dict(options)
    params = request.get("litellm_params")
    litellm_params: dict[str, JsonValue] = {} if params is None else dict(params)
    extra = request.get("headers")
    headers: dict[str, str] = {} if extra is None else dict(extra)
    body = INVOKE.transform_request(
        model=request["model"],
        messages=messages,
        optional_params=optional_params,
        litellm_params=litellm_params,
        headers=headers,
    )
    state: dict[str, JsonValue] = {
        "model": request["model"],
        "messages": JSON.validate_python(messages),
        "optional_params": JSON.validate_python(optional_params),
        "litellm_params": JSON.validate_python(litellm_params),
        "headers": JSON.validate_python(headers),
    }
    provider = INVOKE.get_bedrock_invoke_provider(request["model"])
    delegated: JsonValue = state if provider in FAMILIES else None
    result: dict[str, JsonValue] = {"body": body, "call": state, "delegated": delegated}
    return result


def transform_case(case: Transform) -> JsonValue:
    classic = case.get("classic")
    if classic is not None:
        configure_classic(classic)
    defaults = case.get("cohere_defaults")
    if defaults is not None:
        for values in defaults:
            litellm.AmazonCohereChatConfig(**values)  # type: ignore[arg-type]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/bedrock/chat/invoke_handler.py#L90-L110
    with sealed_environment({}), unreachable_templates():
        requests = [run_request(request) for request in case["requests"]]
    result: dict[str, JsonValue] = {"requests": requests}
    return result


def cohere_fixture(
    attributes: list[AttributeEntry],
) -> tuple[type[litellm.AmazonCohereChatConfig], dict[str, JsonValue]]:
    namespace: dict[str, ATTR] = {
        "__dunder__": "hidden",
        "function": probe,
        "builtin": len,
        "none": None,
        "descriptor": property(probe),
        "_abc_impl": AbcData(),
    }
    known: dict[str, JsonValue] = {
        "descriptor": JSON.validate_python({"kind": "descriptor"}),
        "_abc_impl": JSON.validate_python({"kind": "abc_data"}),
    }
    for entry in attributes:
        value = entry.get("value")
        namespace[entry["name"]] = value
        known[entry["name"]] = value
    fixture: type[litellm.AmazonCohereChatConfig] = type(
        "CohereFixture", (litellm.AmazonCohereChatConfig,), namespace
    )
    return fixture, known


def projection(
    fixture: type[litellm.AmazonCohereChatConfig], known: dict[str, JsonValue]
) -> dict[str, JsonValue]:
    names = NAMES.validate_python(list(fixture.get_config()))  # type: ignore[no-untyped-call, misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/bedrock/chat/invoke_handler.py#L113
    values: dict[str, JsonValue] = {name: known[name] for name in names}
    return values


def constructors_case(case: Constructors) -> JsonValue:
    projections: list[JsonValue] = []
    rows = case.get("rows")
    if rows is not None:
        for row in rows:
            fixture, known = cohere_fixture(case["attributes"])
            initial = projection(fixture, known)
            after: list[JsonValue] = []
            calls = row.get("calls")
            if calls is not None:
                for values in calls:
                    fixture(**values)  # type: ignore[arg-type]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/bedrock/chat/invoke_handler.py#L90-L110
                    settings = SETTINGS.validate_python(values)
                    known.update(
                        {name: value for name, value in settings.items() if value is not None}
                    )
                    after.append(projection(fixture, known))
            row_result: dict[str, JsonValue] = {"initial": initial, "after": after}
            projections.append(row_result)
    result: dict[str, JsonValue] = {"rows": projections}
    return result


def run(input_value: Input) -> JsonValue:
    litellm.suppress_debug_info = True
    transform = input_value.get("transform")
    if transform is not None:
        return transform_case(transform)
    constructors = input_value.get("constructors")
    if constructors is not None:
        return constructors_case(constructors)
    raise ValueError("the case names no operation")
