from litellm.proxy.policy_engine.attachment_registry import AttachmentRegistry
from litellm.proxy.policy_engine.policy_registry import get_policy_registry
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict


class Config(TypedDict):
    policies: dict[str, dict[str, JsonValue]]
    policy_attachments: list[dict[str, JsonValue]]


class Input(TypedDict):
    config: Config


class Projection(TypedDict):
    policies: list[tuple[str, JsonValue]]
    attachments: list[JsonValue]


def run(input_value: Input) -> Projection:
    config = input_value["config"]
    policies = get_policy_registry()
    policies.load_policies({name: dict(entry) for name, entry in config["policies"].items()})
    attachments = AttachmentRegistry()
    attachments.load_attachments(config["policy_attachments"])
    record: TypeAdapter[JsonValue] = TypeAdapter(JsonValue)
    return {
        "policies": [
            (name, record.validate_json(policy.model_dump_json()))
            for name, policy in policies.get_all_policies().items()
        ],
        "attachments": [
            record.validate_json(attachment.model_dump_json())
            for attachment in attachments.get_all_attachments()
        ],
    }
