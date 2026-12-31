from __future__ import annotations

import json
import re
from datetime import date, datetime, timezone
from decimal import Decimal, InvalidOperation
from typing import Any


def utc_now() -> str:
    return datetime.now(timezone.utc).replace(microsecond=0).isoformat()


def today_iso(value: date | str | None = None) -> str:
    if value is None:
        return date.today().isoformat()
    if isinstance(value, date):
        return value.isoformat()
    parsed = parse_date_strict(str(value))
    return parsed.isoformat()


def parse_date_strict(value: str) -> date:
    text = str(value).strip()
    for fmt in ("%Y-%m-%d", "%d.%m.%Y"):
        try:
            return datetime.strptime(text, fmt).date()
        except ValueError:
            continue
    raise ValueError(f"дата должна быть в формате ГГГГ-ММ-ДД: {value!r}")


def opt_date(value: Any) -> str | None:
    if value is None or str(value).strip() == "":
        return None
    return parse_date_strict(str(value)).isoformat()


def dec_text(value: Any) -> str | None:
    """Stores decimal-ish input as plain canonical text without binary float drift."""
    if value is None or value == "":
        return None
    if isinstance(value, bool):
        return "1" if value else "0"
    text = str(value).strip().replace("\u00a0", "").replace(" ", "").replace(",", ".")
    try:
        number = Decimal(text)
    except InvalidOperation:
        return str(value).strip()
    if not number.is_finite():
        return str(value).strip()
    normalized = format(number, "f")
    if "." in normalized:
        normalized = normalized.rstrip("0").rstrip(".")
    return normalized or "0"


def money_text(value: Any) -> str | None:
    if value is None or value == "":
        return None
    number = Decimal(str(value).strip().replace("\u00a0", "").replace(" ", "").replace(",", "."))
    if not number.is_finite():
        raise ValueError("денежная сумма должна быть конечным числом")
    return format(number.quantize(Decimal("0.01")), "f")


def clean_text(text: str) -> str:
    if not text:
        return ""
    text = str(text).replace("\r\n", "\n").replace("\r", "\n").replace("\u00a0", " ").replace("\u200b", "")
    lines = []
    for line in text.split("\n"):
        line = re.sub(r"[ \t]+", " ", line).strip()
        if line or (lines and lines[-1] != ""):
            lines.append(line)
    while lines and lines[-1] == "":
        lines.pop()
    return "\n".join(lines)


def json_dumps(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def json_loads(value: str | None, default: Any = None) -> Any:
    if not value:
        return default
    try:
        return json.loads(value)
    except Exception:
        return default


def truthy(value: Any) -> bool:
    if isinstance(value, bool):
        return value
    if value is None:
        return False
    if isinstance(value, (int, float)):
        return value != 0
    return str(value).strip().lower() in {"1", "true", "yes", "да", "истина"}
