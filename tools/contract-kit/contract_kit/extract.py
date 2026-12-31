from __future__ import annotations

import csv
import io
import json
import re
import zipfile
from dataclasses import dataclass, field
from datetime import date, datetime
from email import policy
from email.parser import BytesParser
from html.parser import HTMLParser
from pathlib import Path
from typing import Any

from .errors import ContractKitError
from .util import clean_text


SUPPORTED_EXTENSIONS = (".docx", ".xlsx", ".msg", ".eml", ".txt", ".md", ".csv", ".json", ".zip")
PLATFORM_PDF_EXTENSIONS = (".pdf",)
MAX_DEPTH = 4
MAX_ZIP_ENTRIES = 300
MAX_ZIP_UNCOMPRESSED = 128 * 1024 * 1024


@dataclass
class Extraction:
    filename: str
    format: str
    text: str = ""
    tables: list[list[list[str]]] = field(default_factory=list)
    table_info: list[dict[str, Any]] = field(default_factory=list)
    metadata: dict[str, Any] = field(default_factory=dict)
    attachments: list["Extraction"] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)
    saved_path: Path | None = None

    def to_jsonable(self) -> dict[str, Any]:
        return {
            "filename": self.filename,
            "format": self.format,
            "text": self.text,
            "tables": self.tables,
            "table_info": self.table_info,
            "metadata": self.metadata,
            "warnings": self.warnings,
        }


class ExtractionError(ContractKitError):
    pass


def safe_filename(name: str) -> str:
    base = Path(str(name or "attachment")).name
    base = re.sub(r'[<>:"/\\|?*\x00-\x1f]', "_", base).strip(" .")
    return base[:150] or "attachment"


def _iso(value: Any) -> str | None:
    if value is None:
        return None
    if isinstance(value, datetime):
        return value.isoformat(timespec="seconds")
    if isinstance(value, date):
        return value.isoformat()
    return str(value)


def _cell_text(value: Any) -> str:
    if value is None:
        return ""
    if isinstance(value, (datetime, date)):
        return _iso(value) or ""
    if isinstance(value, bool):
        return "да" if value else "нет"
    if isinstance(value, float):
        if value.is_integer():
            return str(int(value))
        return format(value, ".15g")
    return str(value).strip()


class _HtmlText(HTMLParser):
    BLOCKS = {"p", "div", "li", "tr", "h1", "h2", "h3", "h4", "h5", "h6", "table", "section"}
    SKIP = {"script", "style", "head", "title"}

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.parts: list[str] = []
        self._skip = 0
        self._cells: list[str] | None = None

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        tag = tag.lower()
        if tag in self.SKIP:
            self._skip += 1
            return
        if tag == "br":
            self.parts.append("\n")
        elif tag == "tr":
            self._cells = []
        elif tag in {"td", "th"} and self._cells is not None:
            self._cells.append("")
        elif tag in self.BLOCKS:
            self.parts.append("\n")

    def handle_endtag(self, tag: str) -> None:
        tag = tag.lower()
        if tag in self.SKIP:
            self._skip = max(0, self._skip - 1)
            return
        if tag == "tr" and self._cells is not None:
            if any(cell.strip() for cell in self._cells):
                self.parts.append("\n" + " | ".join(cell.strip() for cell in self._cells) + "\n")
            self._cells = None
        elif tag in self.BLOCKS:
            self.parts.append("\n")

    def handle_data(self, data: str) -> None:
        if self._skip:
            return
        if self._cells is not None:
            if self._cells:
                self._cells[-1] += data
            else:
                self._cells.append(data)
        else:
            self.parts.append(data)

    def text(self) -> str:
        return clean_text("".join(self.parts))


def html_to_text(raw: bytes | str) -> str:
    if isinstance(raw, (bytes, bytearray)):
        for encoding in ("utf-8", "cp1251", "koi8-r"):
            try:
                text = bytes(raw).decode(encoding)
                break
            except UnicodeDecodeError:
                continue
        else:
            text = bytes(raw).decode("utf-8", errors="replace")
    else:
        text = str(raw)
    parser = _HtmlText()
    try:
        parser.feed(text)
        parser.close()
    except Exception:
        return clean_text(re.sub(r"<[^>]+>", " ", text))
    return parser.text()


def extract_file(
    path: str | Path,
    work_dir: str | Path | None = None,
    *,
    depth: int = 0,
) -> Extraction:
    """Extract DOCX/XLSX/text/EML/MSG deterministically (no AI, no OCR, no PDF parser)."""
    path = Path(path)
    if not path.is_file():
        raise ExtractionError(f"Файл не найден: {path}")
    if path.stat().st_size == 0:
        raise ExtractionError(
            "Файл нулевого размера (0 байт): содержимое отсутствует. Сохраните файл заново из исходного письма/источника."
        )
    if depth > MAX_DEPTH:
        raise ExtractionError("Слишком глубокая вложенность писем/архивов (лимит 4 уровня)")
    suffix = path.suffix.lower()
    work = Path(work_dir) if work_dir else None
    if suffix == ".docx":
        return _extract_docx(path)
    if suffix == ".xlsx":
        return _extract_xlsx(path)
    if suffix == ".msg":
        return _extract_msg(path, work, depth)
    if suffix == ".eml":
        return _extract_eml(path, work, depth)
    if suffix in {".txt", ".md", ".csv", ".json"}:
        return _extract_text(path, suffix)
    if suffix == ".zip":
        return _extract_zip(path, work, depth)
    if suffix == ".pdf":
        return Extraction(
            filename=path.name,
            format="pdf",
            metadata={"requires_platform": True, "note": "PDF разбирается платформенными platform_pdf_*"},
            saved_path=path,
        )
    raise ExtractionError(
        f"Формат {suffix or '(без расширения)'} не поддерживается. Поддерживаются DOCX, XLSX, EML, MSG, TXT/MD/CSV/JSON, ZIP; PDF — через платформенные инструменты."
    )


def _extract_docx(path: Path) -> Extraction:
    try:
        from docx import Document
    except ImportError as exc:  # pragma: no cover
        raise ExtractionError("Не установлен python-docx") from exc
    try:
        doc = Document(str(path))
    except Exception as exc:
        raise ExtractionError(f"Не удалось открыть DOCX {path.name}: {exc}") from exc
    paragraphs = [p.text.strip() for p in doc.paragraphs if p.text.strip()]
    # Paragraphs inside tables are excluded from the plain list above only if python-docx does not expose them; tables are included separately.
    tables: list[list[list[str]]] = []
    table_info: list[dict[str, Any]] = []
    for table in doc.tables:
        rows: list[list[str]] = []
        for row in table.rows:
            cells = [clean_text(cell.text) for cell in row.cells]
            if any(cells):
                rows.append(cells)
        if rows:
            tables.append(rows)
            table_info.append(
                {
                    "index": len(tables),
                    "label": f"Таблица {len(tables)}",
                    "rows": len(rows),
                    "cols": max(len(r) for r in rows),
                }
            )
    chunks = ["\n".join(paragraphs)]
    for index, rows in enumerate(tables, start=1):
        chunks.append(f"[Таблица {index}]")
        chunks.extend(" | ".join(row) for row in rows)
    text = clean_text("\n\n".join(chunks))
    if not text:
        raise ExtractionError(f"DOCX {path.name} не содержит текста")
    props = doc.core_properties
    return Extraction(
        filename=path.name,
        format="docx",
        text=text,
        tables=tables,
        table_info=table_info,
        metadata={
            "title": props.title or None,
            "author": props.author or None,
            "paragraphs": len(paragraphs),
            "tables": len(tables),
        },
        saved_path=path,
    )


def _extract_xlsx(path: Path) -> Extraction:
    try:
        from openpyxl import load_workbook
    except ImportError as exc:  # pragma: no cover
        raise ExtractionError("Не установлен openpyxl") from exc
    try:
        workbook = load_workbook(filename=str(path), read_only=True, data_only=True)
    except Exception as exc:
        raise ExtractionError(f"Не удалось открыть XLSX {path.name}: {exc}") from exc
    tables: list[list[list[str]]] = []
    table_info: list[dict[str, Any]] = []
    chunks: list[str] = []
    warnings: list[str] = []
    try:
        for sheet in workbook.worksheets:
            rows: list[list[str]] = []
            for raw_row in sheet.iter_rows(values_only=True):
                cells = [_cell_text(v) for v in raw_row]
                while cells and cells[-1] == "":
                    cells.pop()
                if any(cells):
                    rows.append(cells)
            if rows:
                tables.append(rows)
                table_info.append(
                    {
                        "index": len(tables),
                        "label": f"Лист: {sheet.title}",
                        "sheet": sheet.title,
                        "rows": len(rows),
                        "cols": max(len(r) for r in rows),
                    }
                )
                chunks.append(f"Лист: {sheet.title}")
                chunks.extend(" | ".join(r) for r in rows)
            else:
                warnings.append(f"Лист «{sheet.title}» пуст")
    finally:
        workbook.close()
    if not chunks:
        raise ExtractionError(f"XLSX {path.name} не содержит данных")
    return Extraction(
        filename=path.name,
        format="xlsx",
        text=clean_text("\n\n".join(chunks)),
        tables=tables,
        table_info=table_info,
        metadata={"sheets": len(tables)},
        warnings=warnings,
        saved_path=path,
    )


def _extract_text(path: Path, suffix: str) -> Extraction:
    raw = path.read_bytes()
    text = None
    for encoding in ("utf-8-sig", "utf-16", "cp1251"):
        try:
            candidate = raw.decode(encoding)
            if "\x00" not in candidate:
                text = candidate
                break
        except UnicodeDecodeError:
            continue
    if text is None:
        raise ExtractionError(f"Не удалось определить кодировку текста {path.name}")
    cleaned = clean_text(text)
    if not cleaned:
        raise ExtractionError(f"Файл {path.name} не содержит текста")
    tables: list[list[list[str]]] = []
    if suffix == ".csv":
        try:
            rows = [[cell.strip() for cell in row] for row in csv.reader(io.StringIO(cleaned), delimiter=";" if cleaned.count(";") > cleaned.count(",") else ",")]
            rows = [row for row in rows if any(row)]
            if rows:
                tables.append(rows)
        except Exception:
            pass
    return Extraction(
        filename=path.name,
        format=suffix.lstrip("."),
        text=cleaned,
        tables=tables,
        table_info=[{"index": 1, "label": "CSV", "rows": len(tables[0]), "cols": max(len(r) for r in tables[0])}] if tables else [],
        metadata={"chars": len(cleaned)},
        saved_path=path,
    )


def _store_attachment(target_dir: Path, name: str, data: bytes) -> Path:
    target_dir.mkdir(parents=True, exist_ok=True)
    base = safe_filename(name)
    target = target_dir / base
    counter = 2
    while target.exists():
        target = target_dir / f"{Path(base).stem}_{counter}{Path(base).suffix}"
        counter += 1
    target.write_bytes(bytes(data))
    return target


def _extract_attachments(
    items: list[tuple[str, bytes]],
    parent: Path,
    work: Path | None,
    depth: int,
) -> tuple[list[Extraction], list[str]]:
    attachments: list[Extraction] = []
    warnings: list[str] = []
    target_dir = (work or parent.parent) / f"{parent.stem}_attachments"
    for name, data in items:
        safe = safe_filename(name)
        if work is None:
            warnings.append(f"Вложение «{safe}» не сохранено: не задан каталог извлечения")
            continue
        target = _store_attachment(target_dir, safe, data)
        try:
            child = extract_file(target, target_dir, depth=depth + 1)
            attachments.append(child)
            warnings.extend(f"Вложение «{safe}»: {w}" for w in child.warnings)
        except ExtractionError as exc:
            attachments.append(
                Extraction(
                    filename=safe,
                    format=target.suffix.lower().lstrip("."),
                    metadata={"error": str(exc)},
                    warnings=[str(exc)],
                    saved_path=target,
                )
            )
            warnings.append(f"Вложение «{safe}» не разобрано: {exc}")
    return attachments, warnings


def _extract_msg(path: Path, work: Path | None, depth: int) -> Extraction:
    try:
        import extract_msg
    except ImportError as exc:  # pragma: no cover
        raise ExtractionError("Не установлен extract-msg") from exc
    try:
        msg = extract_msg.openMsg(str(path))
    except Exception as exc:
        raise ExtractionError(f"Не удалось открыть MSG {path.name}: {exc}") from exc
    warnings: list[str] = []
    items: list[tuple[str, bytes]] = []
    try:
        subject = (getattr(msg, "subject", None) or "").strip()
        sender = (getattr(msg, "sender", None) or "").strip()
        to = (getattr(msg, "to", None) or "").strip()
        cc = (getattr(msg, "cc", None) or "").strip()
        sent_at = _iso(getattr(msg, "date", None))
        body = getattr(msg, "body", None)
        if isinstance(body, (bytes, bytearray)):
            body = body.decode("utf-8", errors="replace")
        body_text = clean_text(str(body or ""))
        if not body_text:
            html_body = getattr(msg, "htmlBody", None)
            if html_body:
                body_text = html_to_text(html_body)
        lines = []
        for label, value in (("Тема", subject), ("От", sender), ("Кому", to), ("Копия", cc), ("Дата", sent_at)):
            if value:
                lines.append(f"{label}: {value}")
        if body_text:
            lines.extend(["", body_text])
        text = clean_text("\n".join(lines))
        for index, attachment in enumerate(getattr(msg, "attachments", []) or [], start=1):
            name = (
                getattr(attachment, "longFilename", None)
                or getattr(attachment, "shortFilename", None)
                or getattr(attachment, "name", None)
                or f"attachment_{index}"
            )
            data = getattr(attachment, "data", None)
            if not isinstance(data, (bytes, bytearray)):
                saved = None
                try:
                    saved = attachment.save(customPath=str(work or path.parent))
                except Exception:
                    pass
                if saved and Path(saved).is_file():
                    data = Path(saved).read_bytes()
                    name = Path(saved).name
                else:
                    warnings.append(f"Вложение «{safe_filename(name)}» является вложенным письмом или объектом и пропущено")
                    continue
            items.append((safe_filename(name), bytes(data)))
    finally:
        try:
            msg.close()
        except Exception:
            pass
    attachments, attach_warnings = _extract_attachments(items, path, work, depth)
    warnings.extend(attach_warnings)
    return Extraction(
        filename=path.name,
        format="msg",
        text=text,
        attachments=attachments,
        metadata={
            "subject": subject,
            "sender": sender,
            "to": to,
            "cc": cc,
            "date": sent_at,
            "attachment_count": len(attachments),
        },
        warnings=warnings,
        saved_path=path,
    )


def _decode_mime_part(part: Any) -> str:
    payload = part.get_payload(decode=True)
    if payload is None:
        payload = str(part.get_payload() or "").encode("utf-8", errors="replace")
    charset = part.get_content_charset() or "utf-8"
    for encoding in (charset, "utf-8", "cp1251", "koi8-r"):
        try:
            return bytes(payload).decode(encoding)
        except (LookupError, UnicodeDecodeError):
            continue
    return bytes(payload).decode("utf-8", errors="replace")


def _extract_eml(path: Path, work: Path | None, depth: int) -> Extraction:
    try:
        message = BytesParser(policy=policy.default).parsebytes(path.read_bytes())
    except Exception as exc:
        raise ExtractionError(f"Не удалось открыть EML {path.name}: {exc}") from exc
    subject = str(message.get("Subject", "") or "").strip()
    sender = str(message.get("From", "") or "").strip()
    to = str(message.get("To", "") or "").strip()
    cc = str(message.get("Cc", "") or "").strip()
    sent_at = str(message.get("Date", "") or "").strip() or None
    message_id = str(message.get("Message-ID", "") or "").strip() or None
    plain: list[str] = []
    html: list[str] = []
    items: list[tuple[str, bytes]] = []
    warnings: list[str] = []
    for part in message.walk():
        if part.is_multipart():
            continue
        disposition = (part.get_content_disposition() or "").lower()
        filename = part.get_filename()
        ctype = part.get_content_type()
        if disposition == "attachment" or filename:
            payload = part.get_payload(decode=True) or b""
            name = safe_filename(filename or f"attachment_{len(items) + 1}")
            items.append((name, bytes(payload)))
            if ctype == "message/rfc822":
                warnings.append(f"Вложенное письмо «{name}» сохранено как вложение; связка с .eml не выполнена")
            continue
        if ctype == "text/plain":
            plain.append(_decode_mime_part(part))
        elif ctype == "text/html":
            html.append(_decode_mime_part(part))
    body_text = clean_text("\n".join(plain))
    if not body_text and html:
        body_text = html_to_text("\n".join(html))
    lines = []
    for label, value in (("Тема", subject), ("От", sender), ("Кому", to), ("Копия", cc), ("Дата", sent_at)):
        if value:
            lines.append(f"{label}: {value}")
    if body_text:
        lines.extend(["", body_text])
    text = clean_text("\n".join(lines))
    attachments, attach_warnings = _extract_attachments(items, path, work, depth)
    warnings.extend(attach_warnings)
    return Extraction(
        filename=path.name,
        format="eml",
        text=text,
        attachments=attachments,
        metadata={
            "subject": subject,
            "sender": sender,
            "to": to,
            "cc": cc,
            "date": sent_at,
            "message_id": message_id,
            "attachment_count": len(attachments),
        },
        warnings=warnings,
        saved_path=path,
    )


def _extract_zip(path: Path, work: Path | None, depth: int) -> Extraction:
    warnings: list[str] = []
    items: list[tuple[str, bytes]] = []
    try:
        with zipfile.ZipFile(path) as archive:
            infos = [info for info in archive.infolist() if not info.is_dir()]
            if len(infos) > MAX_ZIP_ENTRIES:
                raise ExtractionError(f"ZIP {path.name}: слишком много файлов ({len(infos)}, лимит {MAX_ZIP_ENTRIES})")
            total = sum(info.file_size for info in infos)
            if total > MAX_ZIP_UNCOMPRESSED:
                raise ExtractionError(f"ZIP {path.name}: слишком большой суммарный размер распаковки")
            for info in infos:
                if info.flag_bits & 0x1:
                    warnings.append(f"Запись «{info.filename}» зашифрована и пропущена")
                    continue
                name = safe_filename(info.filename)
                if not name or name in {".", ".."}:
                    continue
                items.append((name, archive.read(info)))
    except zipfile.BadZipFile as exc:
        raise ExtractionError(f"Не удалось открыть ZIP {path.name}: {exc}") from exc
    attachments, attach_warnings = _extract_attachments(items, path, work, depth)
    warnings.extend(attach_warnings)
    lines = [f"Архив: {path.name}", f"Файлов внутри: {len(items)}"]
    for child in attachments:
        lines.append(f"- {child.filename}: {child.format}")
    text = clean_text("\n".join(lines))
    return Extraction(
        filename=path.name,
        format="zip",
        text=text,
        attachments=attachments,
        metadata={"entries": len(items)},
        warnings=warnings,
        saved_path=path,
    )
