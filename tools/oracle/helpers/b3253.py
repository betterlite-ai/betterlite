import asyncio
import json
from typing import Literal, NamedTuple, NotRequired

import litellm
from litellm.proxy.management_endpoints.policy_endpoints import endpoints
from litellm.proxy.management_endpoints.policy_endpoints.ai_policy_suggester import (
    AiPolicySuggester,
)
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict


class SystemPrompt(TypedDict):
    function: Literal["system_prompt"]
    template_ids: list[str]


class UserPrompt(TypedDict):
    function: Literal["user_prompt"]
    attack_examples: list[str]
    description: str


class Selection(TypedDict):
    function: Literal["filter_selection"]
    result: JsonValue


class Template(TypedDict):
    id: str
    title: str
    example_sentences: NotRequired[list[str]]
    description: str


class Function(NamedTuple):
    arguments: str


class Call(NamedTuple):
    function: Function


class Message(NamedTuple):
    tool_calls: list[Call]


class Choice(NamedTuple):
    message: Message


class Completion(NamedTuple):
    choices: list[Choice]


class Model:
    def __init__(self, selection: JsonValue) -> None:
        self.call = Call(Function(json.dumps(selection)))
        self.prompts: dict[str, str] = {}

    async def __call__(self, **kwargs: JsonValue) -> Completion:
        messages = TypeAdapter(list[dict[str, str]]).validate_python(kwargs["messages"])
        self.prompts = {item["role"]: item["content"] for item in messages}
        return Completion([Choice(Message([self.call]))])


def run(input_value: SystemPrompt | UserPrompt | Selection) -> JsonValue:
    adapter: TypeAdapter[list[Template]] = TypeAdapter(list[Template])
    records = adapter.validate_python(endpoints._load_policy_templates_from_local_backup())  # type: ignore[misc]  # noqa: SLF001  # pyright: ignore[reportUnknownMemberType, reportPrivateUsage, reportUnknownArgumentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/policy_endpoints/endpoints.py#L610
    attacks: list[str] = []
    description = ""
    if input_value["function"] == "system_prompt":
        ids = input_value["template_ids"]
        records = [record for record in records if record["id"] in ids]
    elif input_value["function"] == "user_prompt":
        attacks = input_value["attack_examples"]
        description = input_value["description"]
    model = Model(input_value["result"] if input_value["function"] == "filter_selection" else {})
    litellm.acompletion = model
    suggester = AiPolicySuggester()
    output: TypeAdapter[JsonValue] = TypeAdapter(JsonValue)
    answer = output.validate_python(asyncio.run(suggester.suggest(records, attacks, description)))  # type: ignore[misc]  # pyright: ignore[reportUnknownMemberType, reportUnknownArgumentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/policy_endpoints/ai_policy_suggester.py#L54
    match input_value["function"]:
        case "system_prompt":
            return model.prompts["system"]
        case "user_prompt":
            return model.prompts["user"]
        case "filter_selection":
            return answer
