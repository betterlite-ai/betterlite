from typing import TypedDict

from pydantic import JsonValue


class Principal(TypedDict):
    api_key: str | None


class Materialized(TypedDict):
    name: str | None
    value: str | None


class Input(TypedDict):
    materialized: Materialized | None
    failure_status: int | None
    server: dict[str, JsonValue]
    headers: list[tuple[str, str]]
    header_name: str
    auth: Principal | None
    oauth2: dict[str, str] | None
    byok: str | None
    per_server: dict[str, str | dict[str, str]]
    selected: str | dict[str, str] | None
    subject: str | None
    scope: list[dict[str, JsonValue]] | None
