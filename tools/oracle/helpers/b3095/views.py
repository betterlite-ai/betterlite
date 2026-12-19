from typing import TypedDict

from litellm.proxy.management_endpoints.daily_activity_scopes import (
    AGENT_RESOLVER,
    CUSTOMER_RESOLVER,
    ORGANIZATION_RESOLVER,
    TAG_RESOLVER,
    TEAM_RESOLVER,
    USER_RESOLVER,
    EntityQuery,
    EntityScopeResolver,
)
from litellm.types.repositories.daily_activity import DailyActivityScope
from pydantic import JsonValue

from .wire import JSON


class QueryView(TypedDict):
    entity_ids: list[str] | None
    exclude_entity_ids: list[str]
    api_key: str | None
    start_date: str | None
    end_date: str | None
    model: str | None
    timezone_offset_minutes: int | None
    include_current_utc_day: bool


class ScopeView(TypedDict):
    table: str
    entity_id_field: str
    entity_ids: list[str] | None
    exclude_entity_ids: list[str]
    api_keys: list[str] | None
    start_date: str
    end_date: str
    model: str | None
    timezone_offset_minutes: int | None
    include_current_utc_day: bool


def optional_texts(values: tuple[str, ...] | None) -> list[str] | None:
    if values is None:
        return None
    return [*values]


def query_value(query: EntityQuery) -> JsonValue:
    return JSON.validate_python(
        QueryView(
            entity_ids=optional_texts(query.entity_ids),
            exclude_entity_ids=[*query.exclude_entity_ids],
            api_key=query.api_key,
            start_date=query.start_date,
            end_date=query.end_date,
            model=query.model,
            timezone_offset_minutes=query.timezone_offset_minutes,
            include_current_utc_day=query.include_current_utc_day,
        )
    )


def scope_object(scope: DailyActivityScope) -> JsonValue:
    view: ScopeView = {
        "table": scope.table.value,
        "entity_id_field": scope.entity_id_field,
        "entity_ids": optional_texts(scope.entity_ids),
        "exclude_entity_ids": [*scope.exclude_entity_ids],
        "api_keys": optional_texts(scope.api_keys),
        "start_date": scope.start_date,
        "end_date": scope.end_date,
        "model": scope.model,
        "timezone_offset_minutes": scope.timezone_offset_minutes,
        "include_current_utc_day": scope.include_current_utc_day,
    }
    return JSON.validate_python(view)


def resolver_set() -> JsonValue:
    return [
        resolver_row(resolver)
        for resolver in (
            USER_RESOLVER,
            TEAM_RESOLVER,
            TAG_RESOLVER,
            ORGANIZATION_RESOLVER,
            CUSTOMER_RESOLVER,
            AGENT_RESOLVER,
        )
    ]


def resolver_row(resolver: EntityScopeResolver) -> JsonValue:
    names = resolver.operation_names
    operations: list[JsonValue] = [
        names["aggregated"],
        names["search"],
        names["key_page"],
        names["model_top_keys"],
        names["export"],
        names.get("cache_leakage_keys"),
    ]
    prefixes: list[JsonValue] = [*resolver.route_prefixes]
    tags: list[JsonValue] = [*resolver.tags]
    row: list[JsonValue] = [
        resolver.entity,
        resolver.table.value,
        resolver.entity_id_field,
        prefixes,
        tags,
        resolver.include_entity_breakdown,
        operations,
    ]
    return JSON.validate_python(row)
