from typing import Final, NotRequired, TypedDict

from litellm.proxy.management_endpoints import model_management_endpoints
from litellm.types.router import Deployment, updateDeployment
from pydantic import JsonValue, TypeAdapter

GET_PUBLIC_MODEL_NAME = model_management_endpoints._get_public_model_name  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L1672-L1715


class ModelInfoBlob(TypedDict, total=False):
    team_id: str | None
    team_public_model_name: str | None


class Patch(TypedDict):
    model_name: NotRequired[str | None]
    model_info: NotRequired[ModelInfoBlob | None]


class StoredModel(TypedDict):
    model_id: str
    model_name: str
    litellm_params: dict[str, JsonValue]
    model_info: ModelInfoBlob


class Input(TypedDict):
    patch: Patch
    db_model: StoredModel


PATCH: Final[TypeAdapter[updateDeployment]] = TypeAdapter(updateDeployment)
STORED: Final[TypeAdapter[Deployment]] = TypeAdapter(Deployment)


def run(input_value: Input) -> str:
    patch = PATCH.validate_python(input_value["patch"])
    db_model = STORED.validate_python(input_value["db_model"])
    return GET_PUBLIC_MODEL_NAME(patch_data=patch, db_model=db_model)
