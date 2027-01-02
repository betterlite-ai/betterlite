import logging
from collections.abc import Mapping
from dataclasses import dataclass, field
from datetime import UTC, datetime, tzinfo
from typing import Self

from pydantic import BaseModel, ConfigDict, JsonValue
from typing_extensions import override

from user_bulk_create import Input


class StoredRow(BaseModel):
    model_config = ConfigDict(extra="allow")
    user_id: str
    user_email: str | None = None


@dataclass
class State:
    input_value: Input
    events: list[str] = field(default_factory=list)
    keys: list[dict[str, JsonValue]] = field(default_factory=list)
    persisted: dict[str, StoredRow] = field(default_factory=dict)
    warnings: list[dict[str, JsonValue]] = field(default_factory=list)
    rosters: dict[str, str] = field(default_factory=dict)
    memberships: list[Mapping[str, JsonValue]] = field(default_factory=list)
    active: int = 0
    peak: int = 0

    def record(self, event: str, step: str, identity: str) -> None:
        self.events.append(event)
        failures = self.input_value["failures"]
        if step in failures and identity in failures[step]:
            raise RuntimeError(event)


class Warnings(logging.Handler):
    def __init__(self, state: State) -> None:
        super().__init__()
        self.state = state

    @override
    def emit(self, record: logging.LogRecord) -> None:
        message = record.getMessage()
        if "could not prepare row" in message:
            index = int(message.split("row ")[1].split(" - ")[0])
            self.state.warnings.append(
                {"stage": "prepare", "class": message.split(" - ")[-1], "index": index}
            )
        elif "Unable to create audit log" in message:
            self.state.warnings.append(
                {"stage": "audit", "class": message.split(" - ")[-1], "index": None}
            )


class FrozenDateTime(datetime):
    @classmethod
    @override
    def now(cls, tz: tzinfo | None = None) -> Self:
        fixed = cls(2026, 5, 3, 12, tzinfo=UTC)
        return fixed.replace(tzinfo=None) if tz is None else fixed.astimezone(tz)
