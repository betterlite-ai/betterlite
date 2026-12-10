from collections.abc import Callable
from typing import NotRequired, TypedDict, cast

from litellm.setup_wizard import PROVIDERS, SetupWizard  # pyright: ignore[reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/setup_wizard.py#L43


class Input(TypedDict):
    providers: list[str]
    env_vars: dict[str, str]
    master_key: str


class Provider(TypedDict):
    id: str
    name: str
    description: str
    env_key: str | None
    key_hint: str | None
    test_model: str | None
    models: list[str]
    needs_api_base: NotRequired[bool]
    api_base_hint: NotRequired[str]
    api_version: NotRequired[str]
    api_base: NotRequired[str]
    extra_keys: NotRequired[list[str]]
    extra_hints: NotRequired[list[str]]


def run(input_value: Input) -> str:
    catalog = cast("list[Provider]", PROVIDERS)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/setup_wizard.py#L43
    providers = [
        next(row for row in catalog if row["id"] == name) for name in input_value["providers"]
    ]
    build = cast("Callable[[list[Provider], dict[str, str], str], str]", SetupWizard._build_config)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/setup_wizard.py#L495-L499
    return build(providers, input_value["env_vars"], input_value["master_key"])
