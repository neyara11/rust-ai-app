from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import sqlite3
from contextlib import contextmanager
from datetime import date, datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Iterator

from . import __version__
from .errors import ContractKitError
from .extract import (
    PLATFORM_PDF_EXTENSIONS,
    SUPPORTED_EXTENSIONS,
    Extraction,
    ExtractionError,
    extract_file,
)
from .util import clean_text, json_dumps, json_loads, opt_date, today_iso, truthy, utc_now


SCHEMA_VERSION = 1

SCHEMA = r"""
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);

CREATE TABLE IF NOT EXISTS counterparties (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    inn TEXT,
    status TEXT NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'confirmed', 'rejected')),
    source_folder TEXT,
    attributes_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    confirmed_at TEXT
);
CREATE INDEX IF NOT EXISTS ix_counterparties_inn ON counterparties(inn);

CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sha256 TEXT NOT NULL,
    original_path TEXT NOT NULL,
    size INTEGER NOT NULL,
    extension TEXT,
    status TEXT NOT NULL,
    reason TEXT,
    duplicate_of INTEGER REFERENCES files(id) ON DELETE SET NULL,
    parent_file_id INTEGER REFERENCES files(id) ON DELETE SET NULL,
    counterparty_id INTEGER REFERENCES counterparties(id) ON DELETE SET NULL,
    extracted_path TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(original_path, sha256)
);
CREATE INDEX IF NOT EXISTS ix_files_sha ON files(sha256);
CREATE INDEX IF NOT EXISTS ix_files_status ON files(status);

CREATE TABLE IF NOT EXISTS documents (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL UNIQUE REFERENCES files(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    title TEXT,
    number TEXT,
    doc_date TEXT,
    signed INTEGER,
    fields_json TEXT,
    sources_json TEXT,
    confidence_json TEXT,
    warnings_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS contracts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    counterparty_id INTEGER NOT NULL REFERENCES counterparties(id) ON DELETE CASCADE,
    number TEXT,
    contract_date TEXT,
    title TEXT,
    subject TEXT,
    our_entity TEXT,
    status TEXT NOT NULL DEFAULT 'draft',
    attributes_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_contracts_cp ON contracts(counterparty_id);

CREATE TABLE IF NOT EXISTS contract_relations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    from_contract_id INTEGER NOT NULL REFERENCES contracts(id) ON DELETE CASCADE,
    to_contract_id INTEGER NOT NULL REFERENCES contracts(id) ON DELETE CASCADE,
    relation TEXT NOT NULL,
    note TEXT,
    created_at TEXT NOT NULL,
    UNIQUE(from_contract_id, to_contract_id, relation)
);

CREATE TABLE IF NOT EXISTS contract_revisions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    contract_id INTEGER NOT NULL REFERENCES contracts(id) ON DELETE CASCADE,
    source_document_id INTEGER REFERENCES documents(id) ON DELETE SET NULL,
    effective_from TEXT,
    effective_to TEXT,
    signed INTEGER NOT NULL DEFAULT 0,
    price_total TEXT,
    currency TEXT,
    vat_rate TEXT,
    auto_renewal INTEGER,
    notice_days INTEGER,
    status TEXT NOT NULL DEFAULT 'draft',
    attributes_json TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_revisions_contract ON contract_revisions(contract_id);

CREATE TABLE IF NOT EXISTS revision_services (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    revision_id INTEGER NOT NULL REFERENCES contract_revisions(id) ON DELETE CASCADE,
    line_no INTEGER NOT NULL,
    name TEXT NOT NULL,
    unit TEXT,
    quantity TEXT,
    unit_price TEXT,
    amount TEXT,
    attributes_json TEXT
);
CREATE INDEX IF NOT EXISTS ix_revision_services ON revision_services(revision_id);

CREATE TABLE IF NOT EXISTS questions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    counterparty_id INTEGER REFERENCES counterparties(id) ON DELETE CASCADE,
    contract_id INTEGER REFERENCES contracts(id) ON DELETE SET NULL,
    text TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'resolved')),
    created_at TEXT NOT NULL,
    resolved_at TEXT
);

CREATE TABLE IF NOT EXISTS confirmations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    counterparty_id INTEGER NOT NULL REFERENCES counterparties(id) ON DELETE CASCADE,
    action TEXT NOT NULL CHECK (action IN ('confirm', 'reject')),
    comment TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS playbooks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sha256 TEXT NOT NULL UNIQUE,
    path TEXT NOT NULL,
    snapshot_path TEXT NOT NULL,
    captured_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS renewal_cases (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    contract_id INTEGER NOT NULL REFERENCES contracts(id) ON DELETE CASCADE,
    playbook_id INTEGER REFERENCES playbooks(id) ON DELETE SET NULL,
    period_from TEXT,
    period_to TEXT,
    stage TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'в работе',
    responsible TEXT,
    next_action TEXT,
    next_due TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_cases_contract ON renewal_cases(contract_id);

CREATE TABLE IF NOT EXISTS process_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    case_id INTEGER NOT NULL REFERENCES renewal_cases(id) ON DELETE CASCADE,
    event TEXT NOT NULL,
    from_stage TEXT,
    to_stage TEXT,
    details_json TEXT,
    created_at TEXT NOT NULL
);
"""


def connect(db_path: Path) -> sqlite3.Connection:
    conn = sqlite3.connect(str(db_path))
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA foreign_keys = ON")
    conn.execute("PRAGMA busy_timeout = 5000")
    return conn


class Workspace:
    def __init__(self, root: Path) -> None:
        self.root = root

    @classmethod
    def open(cls, root: str | Path) -> "Workspace":
        root_path = Path(root).expanduser().resolve()
        root_path.mkdir(parents=True, exist_ok=True)
        ws = cls(root_path)
        ws.registry_dir.mkdir(parents=True, exist_ok=True)
        for directory in ("extracted", "playbooks", "templates"):
            (ws.registry_dir / directory).mkdir(parents=True, exist_ok=True)
        (ws.root / "reports").mkdir(exist_ok=True)
        (ws.root / "archive").mkdir(exist_ok=True)
        (ws.root / "inbox").mkdir(exist_ok=True)
        conn = ws.connect()
        try:
            conn.executescript(SCHEMA)
            conn.execute(
                "INSERT OR IGNORE INTO meta(key, value) VALUES ('schema_version', ?)",
                (str(SCHEMA_VERSION),),
            )
            conn.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES ('kit_version', ?)",
                (__version__,),
            )
            conn.commit()
        finally:
            conn.close()
        return ws

    @property
    def registry_dir(self) -> Path:
        return self.root / "_registry"

    @property
    def db_path(self) -> Path:
        return self.registry_dir / "registry.db"

    @property
    def extracted_dir(self) -> Path:
        return self.registry_dir / "extracted"

    @property
    def inbox_dir(self) -> Path:
        return self.root / "inbox"

    @property
    def archive_dir(self) -> Path:
        return self.root / "archive"

    @property
    def reports_dir(self) -> Path:
        return self.root / "reports"

    @property
    def agents_path(self) -> Path:
        return self.root / "AGENTS.md"

    def connect(self) -> sqlite3.Connection:
        return connect(self.db_path)

    def relative(self, path: Path) -> str:
        try:
            return path.resolve().relative_to(self.root).as_posix()
        except ValueError:
            return path.as_posix()


@contextmanager
def db(ws: Workspace) -> Iterator[sqlite3.Connection]:
    conn = ws.connect()
    try:
        yield conn
        conn.commit()
    except Exception:
        conn.rollback()
        raise
    finally:
        conn.close()


def row_dict(row: sqlite3.Row | None) -> dict[str, Any] | None:
    return dict(row) if row is not None else None


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _decode_json_fields(item: dict[str, Any], keys: tuple[str, ...]) -> dict[str, Any]:
    out = dict(item)
    for key in keys:
        if key in out and isinstance(out[key], str) and key.endswith("_json"):
            out[key.removesuffix("_json")] = json_loads(out.pop(key), {})
        elif key in out and key.endswith("_json"):
            out[key.removesuffix("_json")] = out.pop(key)
    return out


def _decode_file(row: sqlite3.Row) -> dict[str, Any]:
    return dict(row)


def _insert_file(
    conn: sqlite3.Connection,
    *,
    sha: str,
    relative_path: str,
    size: int,
    extension: str,
    status: str,
    reason: str | None = None,
    duplicate_of: int | None = None,
    parent_file_id: int | None = None,
    extracted_path: str | None = None,
    now: str | None = None,
) -> int:
    now = now or utc_now()
    cur = conn.execute(
        """INSERT INTO files(sha256, original_path, size, extension, status, reason, duplicate_of, parent_file_id, extracted_path, created_at, updated_at)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
        (sha, relative_path, size, extension, status, reason, duplicate_of, parent_file_id, extracted_path, now, now),
    )
    return int(cur.lastrowid)


def _extract_into(
    conn: sqlite3.Connection,
    ws: Workspace,
    file_id: int,
    source: Path,
    sha: str,
    *,
    parent_file_id: int | None = None,
) -> tuple[str, list[int]]:
    """Extract a file and register email/archive attachments recursively."""
    directory = ws.extracted_dir / sha[:24]
    directory.mkdir(parents=True, exist_ok=True)
    extraction = extract_file(source, directory)
    payload_path = directory / "extract.json"
    payload_path.write_text(json.dumps(extraction.to_jsonable(), ensure_ascii=False, indent=2), encoding="utf-8")
    relative_payload = ws.relative(payload_path)
    conn.execute(
        "UPDATE files SET status=?, extracted_path=?, reason=?, updated_at=? WHERE id=?",
        ("extracted", relative_payload, None, utc_now(), file_id),
    )
    child_ids: list[int] = []
    for index, child in enumerate(extraction.attachments, start=1):
        if child.saved_path is None or not child.saved_path.is_file():
            continue
        child_path = child.saved_path
        child_sha = _sha256(child_path)
        child_rel = ws.relative(child_path)
        existing = conn.execute(
            "SELECT id FROM files WHERE original_path=? AND sha256=?", (child_rel, child_sha)
        ).fetchone()
        if existing:
            child_ids.append(int(existing["id"]))
            continue
        if child.metadata.get("requires_platform") or child.format == "pdf":
            child_id = _insert_file(
                conn, sha=child_sha, relative_path=child_rel, size=child_path.stat().st_size,
                extension=".pdf", status="platform_pdf_required",
                reason="PDF-вложение: использовать platform_pdf_info/read/render_pages",
                parent_file_id=file_id,
            )
            child_ids.append(child_id)
            continue
        reason = child.metadata.get("error")
        if reason:
            child_id = _insert_file(
                conn, sha=child_sha, relative_path=child_rel, size=child_path.stat().st_size,
                extension=child_path.suffix.lower(), status="error", reason=str(reason),
                parent_file_id=file_id,
            )
            child_ids.append(child_id)
            continue
        child_id = _insert_file(
            conn, sha=child_sha, relative_path=child_rel, size=child_path.stat().st_size,
            extension=child_path.suffix.lower(), status="extracted", parent_file_id=file_id,
        )
        child_ids.append(child_id)
        # Write child's own extract payload so document_get works uniformly.
        child_extraction = Extraction(
            filename=child.filename, format=child.format, text=child.text, tables=child.tables,
            table_info=child.table_info, metadata=child.metadata, warnings=child.warnings,
            saved_path=child.saved_path,
        )
        child_json = directory / f"attachment-{index}.json"
        child_json.write_text(json.dumps(child_extraction.to_jsonable(), ensure_ascii=False, indent=2), encoding="utf-8")
        conn.execute(
            "UPDATE files SET extracted_path=?, updated_at=? WHERE id=?",
            (ws.relative(child_json), utc_now(), child_id),
        )
        for grandchild in child.attachments:
            if grandchild.saved_path is None or not grandchild.saved_path.is_file():
                continue
            g_sha = _sha256(grandchild.saved_path)
            g_rel = ws.relative(grandchild.saved_path)
            if conn.execute("SELECT 1 FROM files WHERE original_path=? AND sha256=?", (g_rel, g_sha)).fetchone():
                continue
            if grandchild.metadata.get("requires_platform") or grandchild.format == "pdf":
                g_status, g_reason = "platform_pdf_required", "PDF-вложение: использовать platform_pdf_*"
            elif grandchild.metadata.get("error"):
                g_status, g_reason = "error", str(grandchild.metadata["error"])
            else:
                g_status, g_reason = "extracted", None
            g_id = _insert_file(
                conn, sha=g_sha, relative_path=g_rel, size=grandchild.saved_path.stat().st_size,
                extension=grandchild.saved_path.suffix.lower(), status=g_status, reason=g_reason,
                parent_file_id=child_id,
            )
            child_ids.append(g_id)
            if g_status == "extracted":
                g_json = directory / f"attachment-{index}-{g_id}.json"
                g_json.write_text(json.dumps(grandchild.to_jsonable(), ensure_ascii=False, indent=2), encoding="utf-8")
                conn.execute("UPDATE files SET extracted_path=? WHERE id=?", (ws.relative(g_json), g_id))
    return relative_payload, child_ids


def inbox_scan(ws: Workspace, payload: dict[str, Any] | None = None) -> dict[str, Any]:
    payload = payload or {}
    folder_arg = str(payload.get("folder") or "inbox").strip().replace("\\", "/").strip("/")
    if not folder_arg:
        folder_arg = "inbox"
    if folder_arg.startswith("inbox/") or folder_arg == "inbox":
        scan_dir = (ws.root / folder_arg).resolve()
    else:
        scan_dir = (ws.inbox_dir / folder_arg).resolve()
    inbox_root = ws.inbox_dir.resolve()
    if scan_dir != inbox_root and inbox_root not in scan_dir.parents:
        raise ContractKitError("inbox_scan обходит только inbox/ и его подпапки")
    if not scan_dir.is_dir():
        raise ContractKitError(f"Папка для сканирования не найдена: {ws.relative(scan_dir)}")
    now = utc_now()
    counts = {"total": 0, "new": 0, "existing": 0, "duplicate": 0, "extracted": 0, "platform_pdf": 0, "unsupported": 0, "errors": 0, "attachments": 0}
    scanned: list[dict[str, Any]] = []
    with db(ws) as conn:
        paths = sorted(p for p in scan_dir.rglob("*") if p.is_file() and not p.is_symlink())
        for path in paths:
            counts["total"] += 1
            relative = ws.relative(path)
            sha = _sha256(path)
            size = path.stat().st_size
            existing = conn.execute("SELECT * FROM files WHERE original_path=? AND sha256=?", (relative, sha)).fetchone()
            if existing:
                counts["existing"] += 1
                scanned.append(_decode_file(existing))
                continue
            ext = path.suffix.lower()
            dup = conn.execute(
                "SELECT id FROM files WHERE sha256=? AND status NOT IN ('duplicate') ORDER BY id LIMIT 1", (sha,)
            ).fetchone()
            if dup:
                file_id = _insert_file(
                    conn, sha=sha, relative_path=relative, size=size, extension=ext, status="duplicate",
                    reason=f"Точный дубль файла id={dup['id']}", duplicate_of=int(dup["id"]), now=now,
                )
                counts["duplicate"] += 1
                scanned.append(_decode_file(conn.execute("SELECT * FROM files WHERE id=?", (file_id,)).fetchone()))
                continue
            counts["new"] += 1
            if size == 0:
                file_id = _insert_file(
                    conn, sha=sha, relative_path=relative, size=0, extension=ext, status="error",
                    reason="Файл нулевого размера (0 байт): содержимое отсутствует. Сохраните файл заново из источника.",
                    now=now,
                )
                counts["errors"] += 1
            elif ext in PLATFORM_PDF_EXTENSIONS:
                file_id = _insert_file(
                    conn, sha=sha, relative_path=relative, size=size, extension=ext, status="platform_pdf_required",
                    reason="PDF разбирается платформенными platform_pdf_info/platform_pdf_read/platform_pdf_render_pages",
                    now=now,
                )
                counts["platform_pdf"] += 1
            elif ext in SUPPORTED_EXTENSIONS:
                file_id = _insert_file(conn, sha=sha, relative_path=relative, size=size, extension=ext, status="new", now=now)
                try:
                    _extract_payload, children = _extract_into(conn, ws, file_id, path, sha)
                    counts["extracted"] += 1
                    counts["attachments"] += len(children)
                    for child_id in children:
                        child_row = conn.execute("SELECT * FROM files WHERE id=?", (child_id,)).fetchone()
                        if child_row:
                            scanned.append(_decode_file(child_row))
                except ExtractionError as exc:
                    conn.execute("UPDATE files SET status='error', reason=?, updated_at=? WHERE id=?", (str(exc), utc_now(), file_id))
                    counts["errors"] += 1
                except Exception as exc:  # parser library failure must not lose the file record
                    conn.execute("UPDATE files SET status='error', reason=?, updated_at=? WHERE id=?", (f"Ошибка извлечения: {exc}", utc_now(), file_id))
                    counts["errors"] += 1
            else:
                file_id = _insert_file(
                    conn, sha=sha, relative_path=relative, size=size, extension=ext, status="unsupported",
                    reason=f"Формат {ext or '(без расширения)'} не поддерживается автоматическим извлечением",
                    now=now,
                )
                counts["unsupported"] += 1
            scanned.append(_decode_file(conn.execute("SELECT * FROM files WHERE id=?", (file_id,)).fetchone()))
        conn.execute("INSERT OR REPLACE INTO meta(key, value) VALUES ('last_scan_at', ?)", (now,))
    return {"ok": True, "folder": ws.relative(scan_dir), "scanned_at": now, "counts": counts, "files": scanned[:300], "truncated": len(scanned) > 300}


def inbox_status(ws: Workspace, payload: dict[str, Any] | None = None) -> dict[str, Any]:
    with db(ws) as conn:
        by_status = {
            row["status"]: row["n"]
            for row in conn.execute("SELECT status, COUNT(*) AS n FROM files GROUP BY status").fetchall()
        }
        problems = [
            dict(row)
            for row in conn.execute(
                "SELECT id, original_path, status, reason FROM files WHERE status IN ('error','unsupported','duplicate') ORDER BY id"
            ).fetchall()
        ]
        docs = conn.execute("SELECT COUNT(*) AS n FROM documents").fetchone()["n"]
        counterparties = conn.execute("SELECT status, COUNT(*) AS n FROM counterparties GROUP BY status").fetchall()
        last_scan = conn.execute("SELECT value FROM meta WHERE key='last_scan_at'").fetchone()
        pending = [
            dict(row)
            for row in conn.execute(
                """SELECT f.id, f.original_path, f.status FROM files f
                   LEFT JOIN documents d ON d.file_id=f.id
                   WHERE f.status IN ('extracted','platform_pdf_required') AND d.id IS NULL AND f.parent_file_id IS NULL
                   ORDER BY f.id LIMIT 100"""
            ).fetchall()
        ]
    return {
        "ok": True,
        "last_scan_at": last_scan["value"] if last_scan else None,
        "files_by_status": by_status,
        "files_total": sum(by_status.values()),
        "documents_saved": docs,
        "counterparties": {row["status"]: row["n"] for row in counterparties},
        "problems": problems[:200],
        "pending_files_without_passport": pending,
    }


def _file_or_error(conn: sqlite3.Connection, file_id: Any) -> sqlite3.Row:
    try:
        fid = int(file_id)
    except (TypeError, ValueError) as exc:
        raise ContractKitError("file_id должен быть целым числом") from exc
    row = conn.execute("SELECT * FROM files WHERE id=?", (fid,)).fetchone()
    if not row:
        raise ContractKitError(f"Файл id={fid} не найден в реестре")
    return row


def _load_extraction(ws: Workspace, row: sqlite3.Row) -> dict[str, Any] | None:
    path_text = row["extracted_path"]
    if not path_text:
        return None
    path = ws.root / path_text
    if not path.is_file():
        return None
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except Exception as exc:
        raise ContractKitError(f"Не удалось прочитать извлечённые данные {path_text}: {exc}") from exc


def document_get(ws: Workspace, payload: dict[str, Any]) -> dict[str, Any]:
    payload = payload or {}
    offset = max(0, int(payload.get("offset") or 0))
    limit = int(payload.get("limit_chars") or payload.get("limit") or 12000)
    limit = max(500, min(limit, 20000))
    include_tables = truthy(payload.get("include_tables", False))
    with db(ws) as conn:
        if payload.get("file_id") is not None:
            row = _file_or_error(conn, payload["file_id"])
        elif payload.get("path"):
            raw = str(payload["path"]).replace("\\", "/").strip().lstrip("./")
            row = conn.execute("SELECT * FROM files WHERE original_path=? ORDER BY id DESC LIMIT 1", (raw,)).fetchone()
            if not row:
                raise ContractKitError(f"Файл {raw} не найден в инвентаризации; сначала запусти inbox_scan")
        else:
            raise ContractKitError("Нужен file_id или path")
        file_row = dict(row)
        if row["duplicate_of"]:
            original = conn.execute("SELECT id FROM files WHERE id=?", (row["duplicate_of"],)).fetchone()
            return {
                "ok": True,
                "file": file_row,
                "duplicate": True,
                "instruction": f"Это точный дубль files.id={original['id'] if original else row['duplicate_of']}; читай оригинал.",
            }
        if row["status"] == "platform_pdf_required" or row["extension"] == ".pdf":
            return {
                "ok": True,
                "file": file_row,
                "platform_pdf": True,
                "instruction": (
                    "contract-kit не извлекает PDF. Вызови platform_pdf_info(path), затем platform_pdf_read(path, pages"
                    ", geometry: true для таблиц) или platform_pdf_render_pages(path, pages) для сканов. "
                    "После анализа сохрани паспорт через document_save_passport с этим file_id."
                ),
            }
        if row["status"] in {"error", "unsupported"}:
            raise ContractKitError(f"Файл id={row['id']} не извлечён ({row['status']}): {row['reason']}")
        extraction = _load_extraction(ws, row)
        if extraction is None:
            raise ContractKitError(f"Для файла id={row['id']} нет извлечённых данных")
        full_text = extraction.get("text") or ""
        text = full_text[offset : offset + limit]
        next_offset = offset + len(text)
        result: dict[str, Any] = {
            "ok": True,
            "file": file_row,
            "format": extraction.get("format"),
            "metadata": extraction.get("metadata") or {},
            "table_info": extraction.get("table_info") or [],
            "warnings": extraction.get("warnings") or [],
            "text": text,
            "offset": offset,
            "next_offset": next_offset,
            "total_chars": len(full_text),
            "eof": next_offset >= len(full_text),
        }
        if include_tables:
            result["tables"] = extraction.get("tables") or []
        return result


def document_next(ws: Workspace, payload: dict[str, Any] | None = None) -> dict[str, Any]:
    payload = payload or {}
    status = payload.get("status")
    with db(ws) as conn:
        params: list[Any] = []
        where = "f.status IN ('extracted','platform_pdf_required') AND d.id IS NULL"
        if status:
            where = "f.status=? AND d.id IS NULL"
            params.append(str(status))
        row = conn.execute(
            f"""SELECT f.id FROM files f LEFT JOIN documents d ON d.file_id=f.id
                WHERE {where} ORDER BY CASE WHEN f.status='platform_pdf_required' THEN 1 ELSE 0 END, f.id LIMIT 1""",
            params,
        ).fetchone()
    if not row:
        return {"ok": True, "done": True, "message": "Нет файлов без сохранённого паспорта."}
    result = document_get(ws, {"file_id": int(row["id"])})
    result["done"] = False
    return result


def _document_dict(row: sqlite3.Row) -> dict[str, Any]:
    item = dict(row)
    for key in ("fields", "sources", "confidence", "warnings"):
        item[key] = json_loads(item.pop(f"{key}_json", None), {} if key in {"fields", "confidence"} else [])
    if item.get("signed") is not None:
        item["signed"] = bool(item["signed"])
    return item


def document_save_passport(ws: Workspace, payload: dict[str, Any]) -> dict[str, Any]:
    payload = payload or {}
    file_id = payload.get("file_id")
    kind = str(payload.get("kind") or "").strip()
    if not kind:
        raise ContractKitError("Поле kind обязательно: тип документа (договор, допсоглашение, приложение, КП, письмо, прайс, прочее…)")
    fields = payload.get("fields") if isinstance(payload.get("fields"), dict) else {}
    sources = payload.get("sources") if isinstance(payload.get("sources"), list) else []
    confidence = payload.get("confidence") if isinstance(payload.get("confidence"), dict) else {}
    warnings = payload.get("warnings") if isinstance(payload.get("warnings"), list) else []
    doc_date = opt_date(payload.get("doc_date") or payload.get("date")) if (payload.get("doc_date") or payload.get("date")) else None
    signed = payload.get("signed")
    signed_db = None if signed is None else (1 if truthy(signed) else 0)
    now = utc_now()
    with db(ws) as conn:
        row = _file_or_error(conn, file_id)
        if row["status"] in {"unsupported", "error"}:
            raise ContractKitError(f"Нельзя сохранить паспорт для нечитаемого файла id={row['id']}: {row['reason']}")
        existing = conn.execute("SELECT * FROM documents WHERE file_id=?", (row["id"],)).fetchone()
        if existing:
            conn.execute(
                """UPDATE documents SET kind=?, title=?, number=?, doc_date=?, signed=?, fields_json=?, sources_json=?,
                   confidence_json=?, warnings_json=?, updated_at=? WHERE id=?""",
                (
                    kind, payload.get("title"), payload.get("number"), doc_date, signed_db,
                    json_dumps(fields), json_dumps(sources), json_dumps(confidence), json_dumps(warnings),
                    now, existing["id"],
                ),
            )
            doc_id = existing["id"]
        else:
            cur = conn.execute(
                """INSERT INTO documents(file_id, kind, title, number, doc_date, signed, fields_json, sources_json, confidence_json, warnings_json, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                (
                    row["id"], kind, payload.get("title"), payload.get("number"), doc_date, signed_db,
                    json_dumps(fields), json_dumps(sources), json_dumps(confidence), json_dumps(warnings),
                    now, now,
                ),
            )
            doc_id = cur.lastrowid
        saved = conn.execute("SELECT * FROM documents WHERE id=?", (doc_id,)).fetchone()
        return {"ok": True, "document": _document_dict(saved)}


def _bool_db(value: Any) -> int | None:
    if value is None or value == "":
        return None
    return 1 if truthy(value) else 0


def _opt_int(value: Any) -> int | None:
    if value is None or value == "":
        return None
    try:
        return int(value)
    except (TypeError, ValueError) as exc:
        raise ContractKitError(f"Ожидалось целое число: {value!r}") from exc


def _check_attributes(value: Any) -> str | None:
    if value is None:
        return None
    if not isinstance(value, dict):
        raise ContractKitError("attributes должен быть JSON-объектом")
    return json_dumps(value)


def _safe_archive_name(value: str) -> str:
    cleaned = re.sub(r'[<>:"/\\|?*\x00-\x1f]', "_", value).strip(" .")
    return cleaned[:100] or "counterparty"


def _link_folder_files(conn: sqlite3.Connection, ws: Workspace, cp_id: int, folder: str, now: str) -> int:
    prefix = folder.strip("/") + "/"
    roots = [
        int(row["id"])
        for row in conn.execute(
            "SELECT id FROM files WHERE original_path=? OR original_path LIKE ?", (folder.strip("/"), prefix + "%")
        ).fetchall()
    ]
    linked: set[int] = set(roots)
    frontier = list(roots)
    while frontier:
        current = frontier.pop()
        for row in conn.execute("SELECT id FROM files WHERE parent_file_id=?", (current,)).fetchall():
            child = int(row["id"])
            if child not in linked:
                linked.add(child)
                frontier.append(child)
    for file_id in linked:
        conn.execute("UPDATE files SET counterparty_id=?, updated_at=? WHERE id=?", (cp_id, now, file_id))
    return len(linked)


def _decode_attrs(row: sqlite3.Row | dict[str, Any]) -> dict[str, Any]:
    item = dict(row)
    item["attributes"] = json_loads(item.pop("attributes_json", None), {})
    return item


def _card_payload(ws: Workspace, conn: sqlite3.Connection, cp_id: int) -> dict[str, Any]:
    cp = conn.execute("SELECT * FROM counterparties WHERE id=?", (cp_id,)).fetchone()
    if not cp:
        raise ContractKitError(f"Контрагент id={cp_id} не найден")
    counterparty = _decode_attrs(cp)
    contracts_out: list[dict[str, Any]] = []
    contracts = conn.execute("SELECT * FROM contracts WHERE counterparty_id=? ORDER BY id", (cp_id,)).fetchall()
    for contract in contracts:
        item = _decode_attrs(contract)
        revisions = []
        for rev in conn.execute(
            "SELECT * FROM contract_revisions WHERE contract_id=? ORDER BY COALESCE(effective_from,''), id",
            (contract["id"],),
        ).fetchall():
            r = _decode_attrs(rev)
            r["auto_renewal"] = None if r.get("auto_renewal") is None else bool(r["auto_renewal"])
            r["signed"] = bool(r.get("signed"))
            r["services"] = [
                _decode_attrs(s)
                for s in conn.execute(
                    "SELECT * FROM revision_services WHERE revision_id=? ORDER BY line_no, id",
                    (rev["id"],),
                ).fetchall()
            ]
            revisions.append(r)
        item["revisions"] = revisions
        item["relations"] = [
            dict(r)
            for r in conn.execute(
                "SELECT * FROM contract_relations WHERE from_contract_id=? OR to_contract_id=? ORDER BY id",
                (contract["id"], contract["id"]),
            ).fetchall()
        ]
        item["cases"] = [
            dict(c)
            for c in conn.execute(
                "SELECT * FROM renewal_cases WHERE contract_id=? ORDER BY id DESC", (contract["id"],)
            ).fetchall()
        ]
        contracts_out.append(item)
    questions = [
        dict(q)
        for q in conn.execute(
            "SELECT * FROM questions WHERE counterparty_id=? ORDER BY CASE status WHEN 'open' THEN 0 ELSE 1 END, id",
            (cp_id,),
        ).fetchall()
    ]
    documents = [
        {
            "document_id": row["id"],
            "file_id": row["file_id"],
            "kind": row["kind"],
            "title": row["title"],
            "number": row["number"],
            "doc_date": row["doc_date"],
            "signed": None if row["signed"] is None else bool(row["signed"]),
            "path": row["original_path"],
            "file_status": row["file_status"],
        }
        for row in conn.execute(
            """SELECT d.id, d.file_id, d.kind, d.title, d.number, d.doc_date, d.signed, f.original_path, f.status AS file_status
               FROM documents d JOIN files f ON f.id=d.file_id
               WHERE f.counterparty_id=? ORDER BY d.id""",
            (cp_id,),
        ).fetchall()
    ]
    return {
        "counterparty": counterparty,
        "contracts": contracts_out,
        "documents": documents,
        "questions": questions,
    }


def card_get(ws: Workspace, payload: dict[str, Any]) -> dict[str, Any]:
    try:
        cp_id = int(payload.get("counterparty_id"))
    except (TypeError, ValueError) as exc:
        raise ContractKitError("counterparty_id обязателен и должен быть числом") from exc
    with db(ws) as conn:
        card = _card_payload(ws, conn, cp_id)
        # Documents may have been saved before files were linked to the counterparty; include by email/archive relation too.
        known = {d["document_id"] for d in card["documents"]}
        for row in conn.execute(
            """SELECT d.id, d.file_id, d.kind, d.title, d.number, d.doc_date, d.signed, f.original_path, f.status AS file_status
               FROM documents d JOIN files f ON f.id=d.file_id WHERE d.file_id IN (
                 SELECT id FROM files WHERE counterparty_id=? UNION
                 SELECT child.id FROM files child JOIN files parent ON child.parent_file_id=parent.id WHERE parent.counterparty_id=?
               ) ORDER BY d.id""",
            (cp_id, cp_id),
        ).fetchall():
            if row["id"] not in known:
                card["documents"].append(
                    {
                        "document_id": row["id"], "file_id": row["file_id"], "kind": row["kind"],
                        "title": row["title"], "number": row["number"], "doc_date": row["doc_date"],
                        "signed": None if row["signed"] is None else bool(row["signed"]),
                        "path": row["original_path"], "file_status": row["file_status"],
                    }
                )
        return {"ok": True, "card": card}


def card_save_draft(ws: Workspace, payload: dict[str, Any]) -> dict[str, Any]:
    payload = payload or {}
    cp_raw = payload.get("counterparty")
    if not isinstance(cp_raw, dict):
        raise ContractKitError("Нужен объект counterparty {id?|name, inn?, attributes?}")
    now = utc_now()
    with db(ws) as conn:
        cp_id: int | None = None
        if cp_raw.get("id") is not None:
            row = conn.execute("SELECT * FROM counterparties WHERE id=?", (_opt_int(cp_raw["id"]),)).fetchone()
            if not row:
                raise ContractKitError(f"Контрагент id={cp_raw['id']} не найден")
            cp_id = int(row["id"])
        elif cp_raw.get("inn") not in (None, ""):
            row = conn.execute(
                "SELECT * FROM counterparties WHERE inn=? ORDER BY CASE status WHEN 'draft' THEN 0 ELSE 1 END, id DESC LIMIT 1",
                (str(cp_raw["inn"]).strip(),),
            ).fetchone()
            if row:
                cp_id = int(row["id"])
        existing = conn.execute("SELECT * FROM counterparties WHERE id=?", (cp_id,)).fetchone() if cp_id else None
        if existing and existing["status"] == "confirmed":
            raise ContractKitError(
                f"Карточка контрагента id={cp_id} уже подтверждена и не перезаписывается черновиком; изменения подтверждённой карточки — отдельное предложение (следующий этап)"
            )
        name = str(cp_raw.get("name") or (existing["name"] if existing else "")).strip()
        if not name:
            raise ContractKitError("counterparty.name обязателен")
        inn = cp_raw.get("inn") if "inn" in cp_raw else (existing["inn"] if existing else None)
        inn = str(inn).strip() if inn not in (None, "") else None
        attrs = cp_raw.get("attributes") if "attributes" in cp_raw else (
            json_loads(existing["attributes_json"], {}) if existing else {}
        )
        attrs_json = _check_attributes(attrs if attrs is not None else {})
        source_folder = payload.get("source_folder", cp_raw.get("source_folder"))
        if source_folder is not None and str(source_folder).strip() != "":
            folder = str(source_folder).replace("\\", "/").strip().strip("/")
            while folder.startswith("./"):
                folder = folder[2:]
            if folder.startswith("inbox/"):
                candidate = folder
            else:
                candidate = f"inbox/{folder}"
            if not candidate.startswith("inbox/"):
                raise ContractKitError("source_folder должен находиться внутри inbox/")
            source_folder = candidate
        else:
            source_folder = existing["source_folder"] if existing else None
        if existing:
            conn.execute(
                "UPDATE counterparties SET name=?, inn=?, source_folder=?, attributes_json=?, updated_at=? WHERE id=?",
                (name, inn, source_folder, attrs_json, now, cp_id),
            )
        else:
            cur = conn.execute(
                "INSERT INTO counterparties(name, inn, status, source_folder, attributes_json, created_at, updated_at) VALUES (?, ?, 'draft', ?, ?, ?, ?)",
                (name, inn, source_folder, attrs_json, now, now),
            )
            cp_id = int(cur.lastrowid)
        if source_folder:
            _link_folder_files(conn, ws, cp_id, source_folder, now)

        contract_id_by_number: dict[str, int] = {}
        contracts = payload.get("contracts") or []
        if not isinstance(contracts, list):
            raise ContractKitError("contracts должен быть массивом")
        for raw in contracts:
            if not isinstance(raw, dict):
                raise ContractKitError("Каждый элемент contracts должен быть объектом")
            cid = _opt_int(raw.get("id"))
            was_existing = cid is not None
            if cid is not None:
                row = conn.execute("SELECT * FROM contracts WHERE id=? AND counterparty_id=?", (cid, cp_id)).fetchone()
                if not row:
                    raise ContractKitError(f"Договор id={cid} не найден у контрагента {cp_id}")
                contract_id = cid
            else:
                number = raw.get("number")
                cdate = opt_date(raw.get("contract_date") or raw.get("date")) if (raw.get("contract_date") or raw.get("date")) else None
                row = None
                if number not in (None, ""):
                    row = conn.execute(
                        "SELECT * FROM contracts WHERE counterparty_id=? AND COALESCE(number,'')=? AND COALESCE(contract_date,'')=? ORDER BY id LIMIT 1",
                        (cp_id, str(number).strip(), cdate or ""),
                    ).fetchone()
                if row:
                    contract_id = int(row["id"])
                    was_existing = True
                else:
                    cur = conn.execute(
                        """INSERT INTO contracts(counterparty_id, number, contract_date, title, subject, our_entity, status, attributes_json, created_at, updated_at)
                           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                        (
                            cp_id, str(number).strip() if number not in (None, "") else None, cdate,
                            raw.get("title"), raw.get("subject"), raw.get("our_entity"),
                            str(raw.get("status") or "draft"), _check_attributes(raw.get("attributes") or {}), now, now,
                        ),
                    )
                    contract_id = int(cur.lastrowid)
                    if number not in (None, ""):
                        contract_id_by_number[str(number).strip()] = contract_id
                    # Newly created contract: revisions are handled below.
            if was_existing:
                # Update existing contract core fields when the caller supplied them.
                current = conn.execute("SELECT * FROM contracts WHERE id=?", (contract_id,)).fetchone()
                attrs_c = raw.get("attributes") if "attributes" in raw else json_loads(current["attributes_json"], {})
                conn.execute(
                    """UPDATE contracts SET number=?, contract_date=?, title=?, subject=?, our_entity=?, status=?, attributes_json=?, updated_at=? WHERE id=?""",
                    (
                        raw.get("number", current["number"]),
                        opt_date(raw.get("contract_date") or raw.get("date")) if (raw.get("contract_date") or raw.get("date")) else current["contract_date"],
                        raw.get("title", current["title"]),
                        raw.get("subject", current["subject"]),
                        raw.get("our_entity", current["our_entity"]),
                        raw.get("status", current["status"]),
                        _check_attributes(attrs_c if attrs_c is not None else {}),
                        now, contract_id,
                    ),
                )
            if raw.get("number") not in (None, ""):
                contract_id_by_number[str(raw["number"]).strip()] = contract_id
            for rev_raw in raw.get("revisions") or []:
                if not isinstance(rev_raw, dict):
                    raise ContractKitError("revision должен быть объектом")
                rev_id = _opt_int(rev_raw.get("id"))
                eff_from = opt_date(rev_raw.get("effective_from")) if rev_raw.get("effective_from") else None
                eff_to = opt_date(rev_raw.get("effective_to")) if rev_raw.get("effective_to") else None
                source_doc = _opt_int(rev_raw.get("source_document_id", rev_raw.get("document_id")))
                signed_db = 1 if truthy(rev_raw.get("signed")) else 0
                if rev_id is not None:
                    row = conn.execute("SELECT * FROM contract_revisions WHERE id=? AND contract_id=?", (rev_id, contract_id)).fetchone()
                    if not row:
                        raise ContractKitError(f"Редакция id={rev_id} не найдена у договора {contract_id}")
                else:
                    row = conn.execute(
                        """SELECT * FROM contract_revisions WHERE contract_id=? AND COALESCE(effective_from,'')=? AND COALESCE(effective_to,'')=? AND COALESCE(source_document_id,0)=? AND signed=? ORDER BY id LIMIT 1""",
                        (contract_id, eff_from or "", eff_to or "", source_doc or 0, signed_db),
                    ).fetchone()
                rev_values = (
                    source_doc, eff_from, eff_to, signed_db, rev_raw.get("price_total"), rev_raw.get("currency"),
                    rev_raw.get("vat_rate"), _bool_db(rev_raw.get("auto_renewal")), _opt_int(rev_raw.get("notice_days")),
                    str(rev_raw.get("status") or ("signed" if signed_db else "draft")),
                    _check_attributes(rev_raw.get("attributes") or {}),
                )
                if row:
                    revision_id = int(row["id"])
                    conn.execute(
                        """UPDATE contract_revisions SET source_document_id=?, effective_from=?, effective_to=?, signed=?, price_total=?, currency=?, vat_rate=?, auto_renewal=?, notice_days=?, status=?, attributes_json=?, updated_at=? WHERE id=?""",
                        (*rev_values, now, revision_id),
                    )
                else:
                    cur = conn.execute(
                        """INSERT INTO contract_revisions(contract_id, source_document_id, effective_from, effective_to, signed, price_total, currency, vat_rate, auto_renewal, notice_days, status, attributes_json, created_at, updated_at)
                           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                        (contract_id, *rev_values, now, now),
                    )
                    revision_id = int(cur.lastrowid)
                if "services" in rev_raw and isinstance(rev_raw.get("services"), list):
                    conn.execute("DELETE FROM revision_services WHERE revision_id=?", (revision_id,))
                    for line_no, service in enumerate(rev_raw["services"], start=1):
                        if not isinstance(service, dict) or not str(service.get("name") or "").strip():
                            raise ContractKitError("У каждой услуги должно быть name")
                        conn.execute(
                            "INSERT INTO revision_services(revision_id, line_no, name, unit, quantity, unit_price, amount, attributes_json) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                            (
                                revision_id, line_no, str(service["name"]).strip(), service.get("unit"),
                                None if service.get("quantity") is None else str(service.get("quantity")),
                                None if service.get("unit_price") is None else str(service.get("unit_price")),
                                None if service.get("amount") is None else str(service.get("amount")),
                                _check_attributes(service.get("attributes") or {}),
                            ),
                        )

        for relation in payload.get("relations") or []:
            if not isinstance(relation, dict):
                continue
            from_id = _opt_int(relation.get("from_contract_id"))
            to_id = _opt_int(relation.get("to_contract_id"))
            rel = str(relation.get("relation") or "").strip()
            if not rel or from_id is None or to_id is None:
                continue
            for cid_check in (from_id, to_id):
                if not conn.execute("SELECT 1 FROM contracts WHERE id=? AND counterparty_id=?", (cid_check, cp_id)).fetchone():
                    raise ContractKitError(f"Договор id={cid_check} не принадлежит контрагенту {cp_id}")
            conn.execute(
                "INSERT OR IGNORE INTO contract_relations(from_contract_id, to_contract_id, relation, note, created_at) VALUES (?, ?, ?, ?, ?)",
                (from_id, to_id, rel, relation.get("note"), now),
            )

        for question in payload.get("questions") or []:
            text = str(question.get("text") if isinstance(question, dict) else question or "").strip()
            if not text:
                continue
            if conn.execute("SELECT 1 FROM questions WHERE counterparty_id=? AND text=? AND status='open'", (cp_id, text)).fetchone():
                continue
            contract_id_q = None
            if isinstance(question, dict):
                contract_id_q = _opt_int(question.get("contract_id"))
                if contract_id_q is None and question.get("contract_number") in contract_id_by_number:
                    contract_id_q = contract_id_by_number[str(question["contract_number"]).strip()]
            conn.execute(
                "INSERT INTO questions(counterparty_id, contract_id, text, status, created_at) VALUES (?, ?, ?, 'open', ?)",
                (cp_id, contract_id_q, text, now),
            )
        card = _card_payload(ws, conn, cp_id)
    return {"ok": True, "saved": True, "card": card}


def card_confirm(ws: Workspace, payload: dict[str, Any]) -> dict[str, Any]:
    cp_id = _opt_int(payload.get("counterparty_id"))
    if cp_id is None:
        raise ContractKitError("counterparty_id обязателен")
    comment = payload.get("comment")
    resolve_questions = truthy(payload.get("resolve_questions", False))
    now = utc_now()
    with db(ws) as conn:
        cp = conn.execute("SELECT * FROM counterparties WHERE id=?", (cp_id,)).fetchone()
        if not cp:
            raise ContractKitError(f"Контрагент id={cp_id} не найден")
        if cp["status"] == "confirmed":
            return {"ok": True, "already_confirmed": True, "card": _card_payload(ws, conn, cp_id)["counterparty"], "archive": {"moved": False, "reason": "Карточка уже подтверждена"}}
        open_questions = conn.execute("SELECT id, text FROM questions WHERE counterparty_id=? AND status='open'", (cp_id,)).fetchall()
        if open_questions and not resolve_questions:
            raise ContractKitError(
                "Есть открытые вопросы (%d). Задай их пользователю через platform_ask_user и отметь решёнными (resolve_questions: true) или попроси подтвердить с явным указанием." % len(open_questions)
            )
        contracts_count = conn.execute("SELECT COUNT(*) AS n FROM contracts WHERE counterparty_id=?", (cp_id,)).fetchone()["n"]
        if contracts_count == 0 and not truthy(payload.get("allow_empty", False)):
            raise ContractKitError("В карточке нет договоров; подтверждение пустой карточки требует allow_empty: true")
        if resolve_questions and open_questions:
            conn.execute("UPDATE questions SET status='resolved', resolved_at=? WHERE counterparty_id=? AND status='open'", (now, cp_id))
        conn.execute("UPDATE counterparties SET status='confirmed', confirmed_at=?, updated_at=? WHERE id=?", (now, now, cp_id))
        conn.execute("INSERT INTO confirmations(counterparty_id, action, comment, created_at) VALUES (?, 'confirm', ?, ?)", (cp_id, comment, now))
        archive_result: dict[str, Any] = {"moved": False}
        source_folder = cp["source_folder"]
        if source_folder and truthy(payload.get("move_to_archive", True)):
            src = (ws.root / source_folder).resolve()
            inbox_root = ws.inbox_dir.resolve()
            if src.is_dir() and (src == inbox_root or inbox_root in src.parents) and src != inbox_root:
                base = f"{_safe_archive_name(cp['inn'] or 'no-inn')}_{_safe_archive_name(cp['name'])}"
                dest_parent = ws.archive_dir
                dest_parent.mkdir(parents=True, exist_ok=True)
                dest = dest_parent / base
                counter = 2
                while dest.exists():
                    dest = dest_parent / f"{base}_{counter}"
                    counter += 1
                try:
                    shutil.move(str(src), str(dest))
                    old_prefix = source_folder.rstrip("/")
                    new_prefix = ws.relative(dest).rstrip("/")
                    rows = conn.execute("SELECT id, original_path FROM files WHERE original_path=? OR original_path LIKE ?", (old_prefix, old_prefix + "/%")).fetchall()
                    for row in rows:
                        updated_path = new_prefix + row["original_path"][len(old_prefix):]
                        conn.execute("UPDATE files SET original_path=?, updated_at=? WHERE id=?", (updated_path, now, row["id"]))
                    archive_result = {"moved": True, "from": old_prefix, "to": new_prefix, "files": len(rows)}
                    conn.execute("UPDATE counterparties SET source_folder=?, updated_at=? WHERE id=?", (new_prefix, now, cp_id))
                except Exception as exc:
                    archive_result = {"moved": False, "reason": f"Не удалось перенести папку: {exc}"}
            else:
                archive_result = {"moved": False, "reason": "Папка-источник не найдена в inbox/"}
        card = _card_payload(ws, conn, cp_id)
    return {"ok": True, "confirmed": True, "card": card, "archive": archive_result}


def card_reject(ws: Workspace, payload: dict[str, Any]) -> dict[str, Any]:
    cp_id = _opt_int(payload.get("counterparty_id"))
    if cp_id is None:
        raise ContractKitError("counterparty_id обязателен")
    comment = payload.get("comment")
    now = utc_now()
    with db(ws) as conn:
        cp = conn.execute("SELECT * FROM counterparties WHERE id=?", (cp_id,)).fetchone()
        if not cp:
            raise ContractKitError(f"Контрагент id={cp_id} не найден")
        conn.execute("UPDATE counterparties SET status='rejected', updated_at=? WHERE id=?", (now, cp_id))
        conn.execute("INSERT INTO confirmations(counterparty_id, action, comment, created_at) VALUES (?, 'reject', ?, ?)", (cp_id, comment, now))
    return {"ok": True, "rejected": True, "counterparty_id": cp_id}


def _snapshot_playbook(ws: Workspace, conn: sqlite3.Connection) -> dict[str, Any]:
    path = ws.agents_path
    if not path.is_file():
        raise ContractKitError("В корне рабочей области нет AGENTS.md — сначала опиши регламент работы")
    raw = path.read_bytes()
    sha = hashlib.sha256(raw).hexdigest()
    snapshots_dir = ws.registry_dir / "playbooks"
    snapshots_dir.mkdir(parents=True, exist_ok=True)
    snapshot = snapshots_dir / f"{sha}.md"
    if not snapshot.exists():
        snapshot.write_bytes(raw)
    existing = conn.execute("SELECT * FROM playbooks WHERE sha256=?", (sha,)).fetchone()
    if not existing:
        conn.execute(
            "INSERT INTO playbooks(sha256, path, snapshot_path, captured_at) VALUES (?, ?, ?, ?)",
            (sha, "AGENTS.md", ws.relative(snapshot), utc_now()),
        )
        existing = conn.execute("SELECT * FROM playbooks WHERE sha256=?", (sha,)).fetchone()
    return dict(existing)


def playbook_get(ws: Workspace, payload: dict[str, Any] | None = None) -> dict[str, Any]:
    path = ws.agents_path
    with db(ws) as conn:
        snapshots = [dict(r) for r in conn.execute("SELECT * FROM playbooks ORDER BY id DESC").fetchall()]
        if not path.is_file():
            return {"ok": True, "exists": False, "path": "AGENTS.md", "snapshots": snapshots}
        raw = path.read_bytes()
        sha = hashlib.sha256(raw).hexdigest()
        text = raw.decode("utf-8", errors="replace")
        return {
            "ok": True,
            "exists": True,
            "path": "AGENTS.md",
            "sha256": sha,
            "content": text[:60000],
            "truncated": len(text) > 60000,
            "snapshots": snapshots,
            "snapshot_current": any(s["sha256"] == sha for s in snapshots),
        }


def playbook_save(ws: Workspace, payload: dict[str, Any]) -> dict[str, Any]:
    payload = payload or {}
    with db(ws) as conn:
        if "content" in payload and payload.get("content") is not None:
            if not truthy(payload.get("confirmed", False)):
                raise ContractKitError(
                    "Изменение регламента через агента требует подтверждения пользователя: сначала покажи диф/формулировку через platform_ask_user и передай confirmed: true"
                )
            content = str(payload.get("content")).replace("\r\n", "\n").replace("\r", "\n")
            if not content.strip():
                raise ContractKitError("content не может быть пустым")
            if len(content.encode("utf-8")) > 200_000:
                raise ContractKitError("AGENTS.md слишком большой (лимит 200 КиБ)")
            old = ws.agents_path.read_bytes() if ws.agents_path.is_file() else b""
            new = content.encode("utf-8")
            if not new.endswith(b"\n"):
                new += b"\n"
            if new != old:
                tmp = ws.agents_path.with_suffix(".md.tmp")
                tmp.write_bytes(new)
                os.replace(tmp, ws.agents_path)
            snapshot = _snapshot_playbook(ws, conn)
            return {"ok": True, "changed": new != old, "path": "AGENTS.md", "sha256": snapshot["sha256"], "snapshot": snapshot}
        snapshot = _snapshot_playbook(ws, conn)
        return {"ok": True, "changed": False, "path": "AGENTS.md", "sha256": snapshot["sha256"], "snapshot": snapshot}


def case_start(ws: Workspace, payload: dict[str, Any]) -> dict[str, Any]:
    payload = payload or {}
    contract_id = _opt_int(payload.get("contract_id"))
    if contract_id is None:
        raise ContractKitError("contract_id обязателен")
    now = utc_now()
    with db(ws) as conn:
        contract = conn.execute("SELECT * FROM contracts WHERE id=?", (contract_id,)).fetchone()
        if not contract:
            raise ContractKitError(f"Договор id={contract_id} не найден")
        snapshot = _snapshot_playbook(ws, conn)
        case_id = _opt_int(payload.get("case_id"))
        stage = str(payload.get("stage") or "новый").strip()
        status = str(payload.get("status") or "в работе").strip()
        period_from = opt_date(payload.get("period_from")) if payload.get("period_from") else None
        period_to = opt_date(payload.get("period_to")) if payload.get("period_to") else None
        responsible = payload.get("responsible")
        next_action = payload.get("next_action")
        next_due = opt_date(payload.get("next_due")) if payload.get("next_due") else None
        if case_id is not None:
            existing = conn.execute("SELECT * FROM renewal_cases WHERE id=? AND contract_id=?", (case_id, contract_id)).fetchone()
            if not existing:
                raise ContractKitError(f"Случай id={case_id} не найден у договора {contract_id}")
            conn.execute(
                """UPDATE renewal_cases SET playbook_id=?, period_from=?, period_to=?, stage=?, status=?, responsible=?, next_action=?, next_due=?, updated_at=? WHERE id=?""",
                (snapshot["id"], period_from, period_to, stage, status, responsible, next_action, next_due, now, case_id),
            )
            conn.execute(
                "INSERT INTO process_events(case_id, event, from_stage, to_stage, details_json, created_at) VALUES (?, 'case_started', ?, ?, ?, ?)",
                (case_id, existing["stage"], stage, json_dumps({"note": payload.get("note")}), now),
            )
        else:
            cur = conn.execute(
                """INSERT INTO renewal_cases(contract_id, playbook_id, period_from, period_to, stage, status, responsible, next_action, next_due, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                (contract_id, snapshot["id"], period_from, period_to, stage, status, responsible, next_action, next_due, now, now),
            )
            case_id = int(cur.lastrowid)
            conn.execute(
                "INSERT INTO process_events(case_id, event, from_stage, to_stage, details_json, created_at) VALUES (?, 'case_started', NULL, ?, ?, ?)",
                (case_id, stage, json_dumps({"note": payload.get("note"), "playbook_sha256": snapshot["sha256"]}), now),
            )
        result_case_id = case_id
    return case_status(ws, {"case_id": result_case_id})


def case_status(ws: Workspace, payload: dict[str, Any]) -> dict[str, Any]:
    payload = payload or {}
    case_id = _opt_int(payload.get("case_id"))
    with db(ws) as conn:
        if case_id is None:
            contract_id = _opt_int(payload.get("contract_id"))
            if contract_id is None:
                raise ContractKitError("Нужен case_id или contract_id")
            row = conn.execute("SELECT * FROM renewal_cases WHERE contract_id=? ORDER BY id DESC LIMIT 1", (contract_id,)).fetchone()
            if not row:
                raise ContractKitError(f"У договора id={contract_id} нет кампании/случая")
            case_id = int(row["id"])
        row = conn.execute(
            """SELECT rc.*, c.number AS contract_number, cp.name AS counterparty_name, p.sha256 AS playbook_sha256
               FROM renewal_cases rc JOIN contracts c ON c.id=rc.contract_id
               JOIN counterparties cp ON cp.id=c.counterparty_id
               LEFT JOIN playbooks p ON p.id=rc.playbook_id WHERE rc.id=?""",
            (case_id,),
        ).fetchone()
        if not row:
            raise ContractKitError(f"Случай id={case_id} не найден")
        events = [dict(e) for e in conn.execute("SELECT * FROM process_events WHERE case_id=? ORDER BY id", (case_id,)).fetchall()]
        for event in events:
            event["details"] = json_loads(event.pop("details_json", None), {})
        return {"ok": True, "case": dict(row), "events": events}


def case_advance(ws: Workspace, payload: dict[str, Any]) -> dict[str, Any]:
    payload = payload or {}
    case_id = _opt_int(payload.get("case_id"))
    if case_id is None:
        raise ContractKitError("case_id обязателен")
    stage = str(payload.get("stage") or "").strip()
    if not stage:
        raise ContractKitError("Новый этап stage обязателен")
    now = utc_now()
    with db(ws) as conn:
        existing = conn.execute("SELECT * FROM renewal_cases WHERE id=?", (case_id,)).fetchone()
        if not existing:
            raise ContractKitError(f"Случай id={case_id} не найден")
        fields = {
            "stage": stage,
            "status": str(payload.get("status") or existing["status"]),
            "responsible": payload.get("responsible", existing["responsible"]),
            "next_action": payload.get("next_action", existing["next_action"]),
            "next_due": opt_date(payload["next_due"]) if payload.get("next_due") else existing["next_due"],
        }
        conn.execute(
            "UPDATE renewal_cases SET stage=?, status=?, responsible=?, next_action=?, next_due=?, updated_at=? WHERE id=?",
            (fields["stage"], fields["status"], fields["responsible"], fields["next_action"], fields["next_due"], now, case_id),
        )
        conn.execute(
            "INSERT INTO process_events(case_id, event, from_stage, to_stage, details_json, created_at) VALUES (?, 'stage_changed', ?, ?, ?, ?)",
            (
                case_id, existing["stage"], stage,
                json_dumps({
                    "note": payload.get("note"),
                    "confirmed_by": payload.get("confirmed_by"),
                    "status": fields["status"],
                }),
                now,
            ),
        )
    return case_status(ws, {"case_id": case_id})


def _write_report(ws: Workspace, prefix: str, markdown: str) -> str:
    stamp = datetime.now(timezone.utc).strftime("%Y%m%d-%H%M%S")
    ws.reports_dir.mkdir(parents=True, exist_ok=True)
    path = ws.reports_dir / f"{prefix}-{stamp}.md"
    counter = 2
    while path.exists():
        path = ws.reports_dir / f"{prefix}-{stamp}-{counter}.md"
        counter += 1
    path.write_text(markdown, encoding="utf-8")
    return ws.relative(path)


def _active_revision(revisions: list[sqlite3.Row], today: date) -> sqlite3.Row | None:
    candidates = []
    for rev in revisions:
        if not rev["signed"]:
            continue
        start = date.fromisoformat(rev["effective_from"]) if rev["effective_from"] else None
        end = date.fromisoformat(rev["effective_to"]) if rev["effective_to"] else None
        if start and start > today:
            continue
        if end and end < today:
            continue
        candidates.append((start or date.min, rev["id"], rev))
    if not candidates:
        return None
    candidates.sort(key=lambda item: (item[0], item[1]))
    return candidates[-1][2]


def report_portfolio(ws: Workspace, payload: dict[str, Any] | None = None) -> dict[str, Any]:
    payload = payload or {}
    today = date.fromisoformat(today_iso(payload.get("today")))
    write = truthy(payload.get("write", True))
    items: list[dict[str, Any]] = []
    with db(ws) as conn:
        for cp in conn.execute("SELECT * FROM counterparties WHERE status='confirmed' ORDER BY name, id").fetchall():
            for contract in conn.execute("SELECT * FROM contracts WHERE counterparty_id=? ORDER BY id", (cp["id"],)).fetchall():
                revisions = conn.execute(
                    "SELECT * FROM contract_revisions WHERE contract_id=? ORDER BY COALESCE(effective_from,''), id",
                    (contract["id"],),
                ).fetchall()
                active = _active_revision(revisions, today)
                future = [
                    rev for rev in revisions
                    if rev["signed"] and rev["effective_from"] and date.fromisoformat(rev["effective_from"]) > today
                ]
                items.append(
                    {
                        "counterparty_id": cp["id"], "counterparty": cp["name"], "inn": cp["inn"],
                        "contract_id": contract["id"], "number": contract["number"], "contract_date": contract["contract_date"],
                        "title": contract["title"], "subject": contract["subject"], "contract_status": contract["status"],
                        "active_revision": None if active is None else {
                            "id": active["id"], "effective_from": active["effective_from"], "effective_to": active["effective_to"],
                            "price_total": active["price_total"], "currency": active["currency"], "vat_rate": active["vat_rate"],
                            "auto_renewal": None if active["auto_renewal"] is None else bool(active["auto_renewal"]),
                            "notice_days": active["notice_days"],
                        },
                        "future_signed_revisions": [
                            {"id": r["id"], "effective_from": r["effective_from"], "effective_to": r["effective_to"], "price_total": r["price_total"], "currency": r["currency"]}
                            for r in future
                        ],
                    }
                )
    lines = [f"# Портфель договоров на {today.isoformat()}", ""]
    if not items:
        lines.append("Подтверждённых договоров пока нет.")
    for item in items:
        active = item["active_revision"]
        lines.append(f"## {item['counterparty']} (ИНН {item['inn'] or '—'}) — договор {item['number'] or 'без номера'}")
        lines.append(f"- ID договора: {item['contract_id']}; статус: {item['contract_status']}; дата: {item['contract_date'] or '—'}")
        if item["title"] or item["subject"]:
            lines.append(f"- Предмет: {item['subject'] or item['title']}")
        if active:
            lines.append(
                f"- Действующая редакция id={active['id']}: {active['effective_from'] or '—'} — {active['effective_to'] or '—'}; "
                f"цена: {active['price_total'] or '—'} {active['currency'] or ''}; НДС: {active['vat_rate'] or '—'}; "
                f"автопролонгация: {'да' if active['auto_renewal'] else 'нет/не указано'}; уведомление за {active['notice_days'] if active['notice_days'] is not None else '—'} дн."
            )
        else:
            lines.append("- Действующая подписанная редакция на дату не определена")
        for future in item["future_signed_revisions"]:
            lines.append(f"- Будущая подписанная редакция id={future['id']}: с {future['effective_from']} по {future['effective_to'] or '—'}, цена {future['price_total'] or '—'} {future['currency'] or ''}")
        lines.append("")
    markdown = "\n".join(lines).strip() + "\n"
    path = _write_report(ws, "portfolio", markdown) if write else None
    return {"ok": True, "today": today.isoformat(), "items": items, "report_path": path, "markdown": markdown}


def report_due(ws: Workspace, payload: dict[str, Any] | None = None) -> dict[str, Any]:
    payload = payload or {}
    days = _opt_int(payload.get("days")) if payload.get("days") is not None else 90
    days = max(0, min(int(days or 90), 730))
    today = date.fromisoformat(today_iso(payload.get("today")))
    horizon = today + timedelta(days=days)
    write = truthy(payload.get("write", True))
    items: list[dict[str, Any]] = []
    with db(ws) as conn:
        for cp in conn.execute("SELECT * FROM counterparties WHERE status='confirmed' ORDER BY name, id").fetchall():
            for contract in conn.execute("SELECT * FROM contracts WHERE counterparty_id=? ORDER BY id", (cp["id"],)).fetchall():
                revisions = conn.execute(
                    "SELECT * FROM contract_revisions WHERE contract_id=? ORDER BY COALESCE(effective_from,''), id",
                    (contract["id"],),
                ).fetchall()
                active = _active_revision(revisions, today)
                if active is None:
                    continue
                end = date.fromisoformat(active["effective_to"]) if active["effective_to"] else None
                notice = None
                if end and active["auto_renewal"] and active["notice_days"] is not None:
                    notice = end - timedelta(days=int(active["notice_days"]))
                reasons = []
                if end and today <= end <= horizon:
                    reasons.append("end")
                if notice and today <= notice <= horizon:
                    reasons.append("notice")
                case = conn.execute(
                    "SELECT * FROM renewal_cases WHERE contract_id=? ORDER BY id DESC LIMIT 1", (contract["id"],)
                ).fetchone()
                if case and case["next_due"]:
                    next_due = date.fromisoformat(case["next_due"])
                    if today <= next_due <= horizon:
                        reasons.append("next_action")
                if not reasons:
                    continue
                items.append(
                    {
                        "counterparty_id": cp["id"], "counterparty": cp["name"], "inn": cp["inn"],
                        "contract_id": contract["id"], "number": contract["number"], "subject": contract["subject"],
                        "revision_id": active["id"], "effective_from": active["effective_from"], "effective_to": active["effective_to"],
                        "auto_renewal": bool(active["auto_renewal"]), "notice_days": active["notice_days"],
                        "notice_deadline": notice.isoformat() if notice else None,
                        "ends_in_days": (end - today).days if end else None,
                        "notice_in_days": (notice - today).days if notice else None,
                        "reasons": reasons,
                        "case": None if not case else {
                            "id": case["id"], "stage": case["stage"], "status": case["status"],
                            "responsible": case["responsible"], "next_action": case["next_action"], "next_due": case["next_due"],
                        },
                    }
                )
    items.sort(key=lambda item: min(
        [d for d in (
            item["ends_in_days"] if "end" in item["reasons"] else None,
            item["notice_in_days"] if "notice" in item["reasons"] else None,
        ) if d is not None] or [10**9]
    ))
    lines = [f"# Сводка сроков на {today.isoformat()} (горизонт {days} дн.)", ""]
    if not items:
        lines.append("Ближайших сроков по подтверждённым договорам нет.")
    for item in items:
        lines.append(f"## {item['counterparty']} — договор {item['number'] or 'без номера'} (id={item['contract_id']})")
        if item["subject"]:
            lines.append(f"- Предмет: {item['subject']}")
        lines.append(f"- Редакция id={item['revision_id']}: {item['effective_from'] or '—'} — {item['effective_to'] or '—'}")
        if "notice" in item["reasons"]:
            lines.append(f"- КРАЙНИЙ СРОК УВЕДОМЛЕНИЯ: {item['notice_deadline']} (через {item['notice_in_days']} дн.)")
        if "end" in item["reasons"]:
            lines.append(f"- Окончание действия: {item['effective_to']} (через {item['ends_in_days']} дн.)")
        case = item["case"]
        if case:
            lines.append(f"- Кампания id={case['id']}: этап «{case['stage']}», статус «{case['status']}», ответственный: {case['responsible'] or '—'}")
            if case["next_action"] or case["next_due"]:
                lines.append(f"- Следующий шаг: {case['next_action'] or '—'} до {case['next_due'] or '—'}")
        lines.append("")
    markdown = "\n".join(lines).strip() + "\n"
    path = _write_report(ws, "due", markdown) if write else None
    return {"ok": True, "today": today.isoformat(), "days": days, "items": items, "report_path": path, "markdown": markdown}


def report_history(ws: Workspace, payload: dict[str, Any]) -> dict[str, Any]:
    payload = payload or {}
    contract_id = _opt_int(payload.get("contract_id"))
    if contract_id is None:
        raise ContractKitError("contract_id обязателен")
    write = truthy(payload.get("write", True))
    with db(ws) as conn:
        contract = conn.execute(
            """SELECT c.*, cp.name AS counterparty_name, cp.inn AS counterparty_inn FROM contracts c
               JOIN counterparties cp ON cp.id=c.counterparty_id WHERE c.id=?""",
            (contract_id,),
        ).fetchone()
        if not contract:
            raise ContractKitError(f"Договор id={contract_id} не найден")
        revisions = []
        for rev in conn.execute(
            "SELECT * FROM contract_revisions WHERE contract_id=? ORDER BY COALESCE(effective_from,''), id",
            (contract_id,),
        ).fetchall():
            item = _decode_attrs(rev)
            item["auto_renewal"] = None if item.get("auto_renewal") is None else bool(item["auto_renewal"])
            item["signed"] = bool(item.get("signed"))
            item["services"] = [
                _decode_attrs(s) for s in conn.execute("SELECT * FROM revision_services WHERE revision_id=? ORDER BY line_no, id", (rev["id"],)).fetchall()
            ]
            revisions.append(item)
    lines = [
        f"# История договора {contract['number'] or 'без номера'} (id={contract_id})",
        f"Контрагент: {contract['counterparty_name']} (ИНН {contract['counterparty_inn'] or '—'})",
        f"Предмет: {contract['subject'] or contract['title'] or '—'}", "",
    ]
    if not revisions:
        lines.append("Редакции не внесены.")
    for rev in revisions:
        lines.append(f"## Редакция id={rev['id']} ({'подписана' if rev['signed'] else 'проект/не подписана'})")
        lines.append(f"- Период: {rev['effective_from'] or '—'} — {rev['effective_to'] or '—'}")
        lines.append(f"- Цена: {rev['price_total'] or '—'} {rev['currency'] or ''}; НДС: {rev['vat_rate'] or '—'}; автопролонгация: {'да' if rev['auto_renewal'] else 'нет/не указано'}; уведомление за {rev['notice_days'] if rev['notice_days'] is not None else '—'} дн.")
        if rev["services"]:
            for service in rev["services"]:
                lines.append(f"  - {service['name']}: кол-во {service['quantity'] or '—'} {service['unit'] or ''}, цена {service['unit_price'] or '—'}, сумма {service['amount'] or '—'}")
        lines.append("")
    markdown = "\n".join(lines).strip() + "\n"
    history_path = _write_report(ws, f"history-contract-{contract_id}", markdown) if write else None
    return {"ok": True, "contract": dict(contract), "revisions": revisions, "report_path": history_path, "markdown": markdown}
