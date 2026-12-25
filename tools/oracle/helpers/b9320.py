from collections.abc import Callable
from typing import Final

from litellm.proxy.policy_engine.attachment_registry import AttachmentRegistry
from litellm.proxy.policy_engine.policy_registry import PolicyRegistry
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict


class Config(TypedDict, total=False):
    policies: dict[str, dict[str, JsonValue]] | None
    policy_attachments: list[dict[str, JsonValue]] | None


class Input(TypedDict):
    config: Config


class Guardrails(TypedDict):
    add: list[str] | None
    remove: list[str] | None


class Condition(TypedDict):
    model: str | list[str] | None


class Step(TypedDict):
    guardrail: str
    on_fail: str
    on_pass: str
    on_error: str | None
    pass_data: bool
    modify_response_message: str | None


class Pipeline(TypedDict):
    mode: str
    steps: list[Step]


class Policy(TypedDict):
    inherit: str | None
    description: str | None
    guardrails: Guardrails
    condition: Condition | None
    pipeline: Pipeline | None


class Attachment(TypedDict):
    policy: str
    scope: str | None
    teams: list[str] | None
    keys: list[str] | None
    models: list[str] | None
    tags: list[str] | None
    priority: int | None
    default: bool


class Projection(TypedDict):
    policies: list[tuple[str, Policy]]
    attachments: list[Attachment]


REGISTRY: Final[Callable[[], PolicyRegistry]] = PolicyRegistry
POLICY: Final[TypeAdapter[Policy]] = TypeAdapter(Policy)
ATTACHMENT: Final[TypeAdapter[Attachment]] = TypeAdapter(Attachment)


def run(input_value: Input) -> Projection:
    config = input_value["config"]
    policies = REGISTRY()
    definitions = config.get("policies")
    if definitions is not None:
        policies.load_policies({name: dict(entry) for name, entry in definitions.items()})
    attachments = AttachmentRegistry()
    bindings = config.get("policy_attachments")
    if bindings is not None:
        attachments.load_attachments(bindings)
    return {
        "policies": [
            (name, POLICY.validate_json(policy.model_dump_json()))
            for name, policy in policies.get_all_policies().items()
        ],
        "attachments": [
            ATTACHMENT.validate_json(attachment.model_dump_json())
            for attachment in attachments.get_all_attachments()
        ],
    }
