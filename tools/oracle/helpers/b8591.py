from collections.abc import Callable
from typing import TypedDict

from litellm.proxy.proxy_server import (
    _get_cors_config,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L2086-L2122
)

# LiteLLM leaves _get_cors_config unannotated, so the alias names the tuple it returns
GET_CORS_CONFIG: Callable[[str | None, str | None], tuple[list[str], bool]] = _get_cors_config


class Input(TypedDict):
    origins_env: str | None
    credentials_env: str | None


class CorsConfigView(TypedDict):
    origins: list[str]
    allow_credentials: bool


def run(input_value: Input) -> CorsConfigView:
    origins, allow_credentials = GET_CORS_CONFIG(
        input_value["origins_env"], input_value["credentials_env"]
    )
    return {"origins": origins, "allow_credentials": allow_credentials}
