import io
from contextlib import redirect_stdout
from typing import Final, NotRequired, Protocol, TypedDict, cast

import litellm
from litellm.router import Router
from litellm.types.router import Deployment
from pydantic import JsonValue, TypeAdapter

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class Params(TypedDict):
    model: str
    custom_llm_provider: NotRequired[str]
    api_base: NotRequired[str]
    input_cost_per_token: NotRequired[float]
    output_cost_per_token: NotRequired[float]
    tag_regex: NotRequired[list[str]]


class Info(TypedDict, total=False):
    id: str


class DeploymentInput(TypedDict):
    model_name: str
    litellm_params: Params
    model_info: NotRequired[Info]


class Input(TypedDict):
    model_list: list[dict[str, JsonValue]]


class DeploymentView(TypedDict):
    model_name: str
    model_info: NotRequired[Info]


class PendingKeywords(TypedDict, total=False):
    _model_name: str


class PendingDeployment(Protocol):
    def __call__(self) -> Deployment | None: ...

    keywords: PendingKeywords | None


class Answer(TypedDict):
    kept: list[list[str]]
    model_names: list[str]
    unresolved: list[str]
    model_cost: dict[str, dict[str, JsonValue]]


LISTING: Final[TypeAdapter[list[DeploymentView] | None]] = TypeAdapter(
    list[DeploymentView] | None
)
MODEL_LIST: Final[TypeAdapter[list[DeploymentInput]]] = TypeAdapter(list[DeploymentInput])


def kept_rows(router: Router) -> list[list[str]]:
    listed = LISTING.validate_python(router.get_model_list())  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L12041-L12048
    if listed is None:
        return []
    rows: list[list[str]] = []
    for deployment in listed:
        info = deployment.get("model_info")
        if info is None:
            continue
        identifier = info.get("id")
        if identifier is None:
            continue
        rows.append([deployment["model_name"], identifier])
    return rows


def all_model_names(router: Router) -> list[str]:
    names = cast(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L764
        set[str],
        router.model_names,  # pyright: ignore[reportUnknownArgumentType, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L764
    )
    return sorted(names)


def unresolved_names(router: Router) -> list[str]:
    pending = cast(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L9057-L9072
        tuple[PendingDeployment, ...],
        router._provider_unresolved_deployments,  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L1036
    )
    names: list[str] = []
    for queued in pending:
        keywords = queued.keywords
        if keywords is None:
            continue
        name = keywords.get("_model_name")
        if name is None:
            continue
        names.append(name)
    return names


def registered_entries(
    deployments: list[DeploymentInput],
) -> dict[str, dict[str, JsonValue]]:
    model_cost = cast(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L563
        dict[str, dict[str, JsonValue]],
        litellm.model_cost,  # pyright: ignore[reportUnknownArgumentType, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L563
    )
    entries: dict[str, dict[str, JsonValue]] = {}
    for deployment in deployments:
        info = deployment.get("model_info")
        if info is None:
            continue
        identifier = info.get("id")
        if identifier is None:
            continue
        entry = model_cost.get(identifier)
        if entry is not None:
            entries[identifier] = {
                field: value for field, value in entry.items() if value is not None
            }
    return entries


def run(input_value: Input) -> JsonValue:
    litellm.suppress_debug_info = True
    deployments = MODEL_LIST.validate_python(input_value["model_list"])
    with redirect_stdout(io.StringIO()):
        router = Router(
            model_list=input_value["model_list"],
            ignore_invalid_deployments=True,
        )
    answer: Answer = {
        "kept": kept_rows(router),
        "model_names": all_model_names(router),
        "unresolved": unresolved_names(router),
        "model_cost": registered_entries(deployments),
    }
    return JSON.validate_python(answer)
