from collections.abc import Iterable, Mapping
from typing import Final

from litellm.types.llms.base import LiteLLMPydanticObjectBase
from pydantic import Field, JsonValue, TypeAdapter

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class Named(LiteLLMPydanticObjectBase):
    name: str


class ToolsListing(LiteLLMPydanticObjectBase):
    tools: list[Named]
    meta: dict[str, JsonValue] | None = None


class PromptsListing(LiteLLMPydanticObjectBase):
    prompts: list[Named]


class ResourcesListing(LiteLLMPydanticObjectBase):
    resources: list[Named]


class TemplatesListing(LiteLLMPydanticObjectBase):
    resource_templates: list[Named]


class Content(LiteLLMPydanticObjectBase):
    type: str
    text: str | None = None


class ResourceContent(LiteLLMPydanticObjectBase):
    text: str | None = None


class ToolAnswer(LiteLLMPydanticObjectBase):
    content: list[Content] = Field(default_factory=list)
    is_error: bool = False


class Message(LiteLLMPydanticObjectBase):
    role: str
    content: Content


class PromptAnswer(LiteLLMPydanticObjectBase):
    description: str | None = None
    messages: list[Message] = Field(default_factory=list)


class ResourceAnswer(LiteLLMPydanticObjectBase):
    contents: list[ResourceContent] = Field(default_factory=list)


class Capabilities(LiteLLMPydanticObjectBase):
    tools: dict[str, JsonValue] | None = None
    prompts: dict[str, JsonValue] | None = None
    resources: dict[str, JsonValue] | None = None


class DiscoveryAnswer(LiteLLMPydanticObjectBase):
    supported_versions: list[str]
    capabilities: Capabilities
    instructions: str | None = None
    result_type: str
    cache_scope: str
    ttl_ms: int


class Rejection(LiteLLMPydanticObjectBase):
    status_code: int
    detail: str | dict[str, JsonValue]


def json_list(values: Iterable[str]) -> list[JsonValue]:
    converted: list[JsonValue] = []
    converted.extend(values)
    return converted


def json_map(values: Mapping[str, str]) -> dict[str, JsonValue]:
    converted: dict[str, JsonValue] = {}
    converted.update(values)
    return converted


def sorted_names(names: Iterable[str]) -> list[JsonValue]:
    ordered = sorted(names)
    return json_list(ordered)


def tools_answer(result: str) -> dict[str, JsonValue]:
    listing = TypeAdapter(ToolsListing).validate_json(result)
    return {
        "operation": "list_tools",
        "tools": sorted_names(tool.name for tool in listing.tools),
        "meta": listing.meta,
    }


def prompts_answer(result: str) -> dict[str, JsonValue]:
    listing = TypeAdapter(PromptsListing).validate_json(result)
    return {
        "operation": "list_prompts",
        "names": sorted_names(prompt.name for prompt in listing.prompts),
    }


def resources_answer(result: str) -> dict[str, JsonValue]:
    listing = TypeAdapter(ResourcesListing).validate_json(result)
    return {
        "operation": "list_resources",
        "names": sorted_names(resource.name for resource in listing.resources),
    }


def templates_answer(result: str) -> dict[str, JsonValue]:
    listing = TypeAdapter(TemplatesListing).validate_json(result)
    return {
        "operation": "list_resource_templates",
        "names": sorted_names(template.name for template in listing.resource_templates),
    }


def discovery_answer(result: str) -> dict[str, JsonValue]:
    discovery = TypeAdapter(DiscoveryAnswer).validate_json(result)
    capabilities = discovery.capabilities
    return {
        "operation": "discover",
        "supported_versions": json_list(discovery.supported_versions),
        "tools": capabilities.tools is not None,
        "prompts": capabilities.prompts is not None,
        "resources": capabilities.resources is not None,
        "result_type": discovery.result_type,
        "cache_scope": discovery.cache_scope,
        "ttl_ms": discovery.ttl_ms,
        "instructions": discovery.instructions,
    }


def prompt_answer(result: str) -> dict[str, JsonValue]:
    prompt = TypeAdapter(PromptAnswer).validate_json(result)
    messages = [
        {"role": message.role, "text": message.content.text} for message in prompt.messages
    ]
    return {
        "operation": "get_prompt",
        "description": prompt.description,
        "messages": JSON.validate_python(messages),
    }


def resource_answer(result: str) -> dict[str, JsonValue]:
    resource = TypeAdapter(ResourceAnswer).validate_json(result)
    first = resource.contents[0] if resource.contents else None
    return {"operation": "read_resource", "text": None if first is None else first.text}


def call_answer(result: str) -> dict[str, JsonValue]:
    answer = TypeAdapter(ToolAnswer).validate_json(result)
    text: str | None = None
    for content in answer.content:
        if content.type == "text":
            text = content.text
            break
    return {"operation": "call_tool", "text": text, "is_error": answer.is_error}


def rejection_answer(operation: str, error: Exception) -> dict[str, JsonValue]:
    rejection = Rejection.model_validate(error, from_attributes=True)
    return {
        "operation": operation,
        "status": rejection.status_code,
        "detail": rejection.detail,
    }
