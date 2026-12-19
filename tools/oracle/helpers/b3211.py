import os
from typing import Final, TypedDict

from litellm.proxy._experimental.mcp_server.stdio_gate import is_mcp_stdio_enabled
from litellm.proxy.auth import auth_utils
from litellm.proxy.common_utils.html_forms.default_credentials_hint import (
    should_hide_default_credentials_hint,
)
from litellm.proxy.utils import get_proxy_base_url, get_server_root_path
from litellm.types.proxy.discovery_endpoints.ui_discovery_endpoints import UiDiscoveryEndpoints
from pydantic import JsonValue, TypeAdapter

AUTO_REDIRECT_ENV: Final = "AUTO_REDIRECT_UI_LOGIN_TO_SSO"
AUTO_REDIRECT_KEY: Final = "auto_redirect_ui_login_to_sso"
DISABLE_ADMIN_UI_ENV: Final = "DISABLE_ADMIN_UI"

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class Input(TypedDict):
    environment: dict[str, str]
    general_settings: dict[str, JsonValue]


def env_equals_true(name: str) -> bool:
    value = os.environ.get(name)
    return value is not None and value.lower() == "true"


def run(input_value: Input) -> JsonValue:
    environment = input_value["environment"]
    general_settings = input_value["general_settings"]
    for name, value in environment.items():
        os.environ[name] = value
    auto_redirect = (
        env_equals_true(AUTO_REDIRECT_ENV) or general_settings.get(AUTO_REDIRECT_KEY) is True
    )
    sso_configured = auth_utils.has_user_setup_sso()
    response = UiDiscoveryEndpoints(
        server_root_path=get_server_root_path(),
        proxy_base_url=get_proxy_base_url(),
        auto_redirect_to_sso=sso_configured and auto_redirect,
        admin_ui_disabled=env_equals_true(DISABLE_ADMIN_UI_ENV),
        sso_configured=sso_configured,
        hide_default_credentials_hint=should_hide_default_credentials_hint(general_settings),
        is_control_plane=False,
        workers=[],
        mcp_stdio_enabled=is_mcp_stdio_enabled(),
    )
    return JSON.validate_json(response.model_dump_json())
