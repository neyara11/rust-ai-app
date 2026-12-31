from __future__ import annotations

import json
import sys
from pathlib import Path
from typing import Any, Callable

from . import __version__
from .errors import ContractKitError
from .store import (
    Workspace,
    card_confirm,
    card_get,
    card_reject,
    card_save_draft,
    case_advance,
    case_start,
    case_status,
    document_get,
    document_next,
    document_save_passport,
    inbox_scan,
    inbox_status,
    playbook_get,
    playbook_save,
    report_due,
    report_history,
    report_portfolio,
)


COMMANDS: dict[str, Callable[[Workspace, dict[str, Any]], dict[str, Any]]] = {
    "inbox_scan": inbox_scan,
    "inbox_status": inbox_status,
    "document_get": document_get,
    "document_next": document_next,
    "document_save_passport": document_save_passport,
    "card_get": card_get,
    "card_save_draft": card_save_draft,
    "card_confirm": card_confirm,
    "card_reject": card_reject,
    "playbook_get": playbook_get,
    "playbook_save": playbook_save,
    "case_start": case_start,
    "case_status": case_status,
    "case_advance": case_advance,
    "report_portfolio": report_portfolio,
    "report_due": report_due,
    "report_history": report_history,
}


def dispatch(action: str, payload: dict[str, Any], root: str | Path) -> dict[str, Any]:
    handler = COMMANDS.get(action)
    if handler is None:
        return {"ok": False, "error": f"Неизвестная команда contract-kit: {action}"}
    try:
        ws = Workspace.open(root)
        return handler(ws, payload if isinstance(payload, dict) else {})
    except ContractKitError as exc:
        return {"ok": False, "error": str(exc)}
    except ValueError as exc:
        return {"ok": False, "error": f"Некорректные данные: {exc}"}


def main(argv: list[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    if not args or args[0] in {"-h", "--help"}:
        print("contract-kit — детерминированное ядро приложения «Реестр договоров»")
        print("Команды:", ", ".join(sorted(COMMANDS)))
        print("Формат: contract-kit <команда> < arguments.json; рабочая папка — текущий каталог.")
        return 0
    if args[0] in {"--version", "-V"}:
        print(f"contract-kit {__version__}")
        return 0
    action = args[0]
    if action not in COMMANDS:
        _write_json({"ok": False, "error": f"Неизвестная команда contract-kit: {action}"})
        return 0
    raw = ""
    try:
        if not sys.stdin.isatty():
            # Windows pipes are byte streams; the platform sends UTF-8 JSON.
            # Reading through sys.stdin's legacy ANSI code page corrupts Cyrillic.
            buffer = getattr(sys.stdin, "buffer", None)
            if buffer is not None:
                raw = buffer.read().decode("utf-8-sig")
            else:
                raw = sys.stdin.read()
    except UnicodeDecodeError as exc:
        _write_json({"ok": False, "error": f"stdin не является UTF-8 JSON: {exc}"})
        return 0
    try:
        payload = json.loads(raw) if raw.strip() else {}
    except json.JSONDecodeError as exc:
        _write_json({"ok": False, "error": f"stdin не является JSON: {exc}"})
        return 0
    if not isinstance(payload, dict):
        _write_json({"ok": False, "error": "Аргументы должны быть JSON-объектом"})
        return 0
    result = dispatch(action, payload, Path.cwd())
    _write_json(result)
    return 0


def _write_json(value: Any) -> None:
    data = (json.dumps(value, ensure_ascii=False, default=str) + "\n").encode("utf-8")
    buffer = getattr(sys.stdout, "buffer", None)
    if buffer is not None:
        buffer.write(data)
        buffer.flush()
    else:
        sys.stdout.write(data.decode("utf-8"))


if __name__ == "__main__":
    raise SystemExit(main())
