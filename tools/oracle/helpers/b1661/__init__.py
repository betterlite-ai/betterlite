import os
from typing import Final

from fastapi.testclient import TestClient
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.common_utils.encrypt_decrypt_utils import decrypt_value_helper
from pydantic import JsonValue

from .fixtures import (
    BODY,
    GET_PATH,
    PROXY,
    SALT_KEY,
    SALT_KEY_ENV,
    SSO_ENV_VARS,
    UPDATE_PATH,
    Answer,
    App,
    Call,
    ConfigTable,
    FakePrisma,
    Input,
    ProxyConfig,
    SsoTable,
)


def decoded_settings(stored: JsonValue) -> JsonValue:
    match stored:
        case str() as text:
            return BODY.validate_json(text)
        case bool() | int() | float() | None | dict() | list():
            return stored


def decrypted_settings(entries: dict[str, JsonValue]) -> dict[str, JsonValue]:
    decrypted: dict[str, JsonValue] = {}
    for key, item in entries.items():
        match item:
            case str() as text:
                decrypted[key] = decrypt_value_helper(
                    value=text, key=key, return_original_value=True
                )
            case bool() | int() | float() | None | dict() | list():
                decrypted[key] = item
    return decrypted


def stored_settings(sso: SsoTable) -> JsonValue:
    if sso.row is None:
        return None
    settings = decoded_settings(sso.row.sso_settings)
    match settings:
        case dict() as entries:
            return decrypted_settings(entries)
        case None | bool() | int() | float() | str() | list():
            return settings


def stored_environment_variables(config: ConfigTable) -> JsonValue:
    if config.row is None:
        return None
    return decoded_settings(config.row.param_value)


CALLER: Final = UserAPIKeyAuth(user_id="b1661-oracle", user_role=LitellmUserRoles.INTERNAL_USER)


def answer_for(call: Call) -> Answer:
    saved = {name: os.environ.get(name) for name in SSO_ENV_VARS}
    try:
        for name in SSO_ENV_VARS:
            os.environ.pop(name, None)
        environment = call.get("environment")
        if environment is not None:
            for name, text in environment.items():
                os.environ[name] = text
        sso = SsoTable(call.get("sso_settings"))
        config = ConfigTable(call.get("environment_variables"))
        connected = call.get("database")
        if connected is None:
            connected = False
        PROXY.prisma_client = FakePrisma(sso, config) if connected else None
        store_model_in_db = call.get("store_model_in_db")
        if store_model_in_db is None:
            store_model_in_db = False
        PROXY.store_model_in_db = store_model_in_db
        PROXY.proxy_config = ProxyConfig(call.get("reload_error"))
        client = TestClient(App(CALLER), raise_server_exceptions=False)
        if call["request"] == "get":
            response = client.get(GET_PATH)
        else:
            response = client.patch(UPDATE_PATH, json=call.get("body"))
        return {
            "status": response.status_code,
            "body": BODY.validate_json(response.content),
            "sso_settings": stored_settings(sso) if connected else None,
            "environment_variables": stored_environment_variables(config) if connected else None,
            "environment": {
                name: os.environ[name] for name in SSO_ENV_VARS if name in os.environ
            },
        }
    finally:
        for name, saved_value in saved.items():
            if saved_value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = saved_value


def run(input_value: Input) -> list[Answer]:
    saved_salt = os.environ.get(SALT_KEY_ENV)
    os.environ[SALT_KEY_ENV] = SALT_KEY
    try:
        return [answer_for(call) for call in input_value["calls"]]
    finally:
        if saved_salt is None:
            os.environ.pop(SALT_KEY_ENV, None)
        else:
            os.environ[SALT_KEY_ENV] = saved_salt
