from __future__ import annotations

import shutil
import sys
from email.message import EmailMessage
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from contract_kit.cli import dispatch
from contract_kit.store import (
    Workspace,
    card_confirm,
    card_get,
    card_save_draft,
    case_advance,
    case_start,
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


def make_docx(path: Path, body: list[str], table: list[list[str]] | None = None) -> None:
    from docx import Document

    doc = Document()
    for line in body:
        doc.add_paragraph(line)
    if table:
        t = doc.add_table(rows=len(table), cols=len(table[0]))
        for i, row in enumerate(table):
            for j, value in enumerate(row):
                t.cell(i, j).text = value
    path.parent.mkdir(parents=True, exist_ok=True)
    doc.save(str(path))


def make_xlsx(path: Path) -> None:
    from openpyxl import Workbook

    wb = Workbook()
    ws = wb.active
    ws.title = "Тарифы"
    for row in [
        ["Услуга", "Ед.", "Январь", "Февраль"],
        ["Лицензия", "шт", 1000, 1200],
        ["Поддержка", "час", 500, 550],
    ]:
        ws.append(row)
    wb.save(str(path))


def make_eml(path: Path, attachment: Path) -> None:
    msg = EmailMessage()
    msg["Subject"] = "Новый прайс и КП на 2027 год"
    msg["From"] = "Иван Петров <sales@romashka.example>"
    msg["To"] = "Руководитель <boss@example.local>"
    msg["Date"] = "Mon, 14 Dec 2026 10:00:00 +0300"
    msg["Message-ID"] = "<demo-1@romashka.example>"
    msg.set_content("Добрый день!\n\nНаправляем коммерческое предложение во вложении.\nС уважением, Иван")
    msg.add_alternative("<html><body><p>Добрый день!</p><p><b>Направляем КП во вложении.</b></p></body></html>", subtype="html")
    msg.add_attachment(
        attachment.read_bytes(),
        maintype="application",
        subtype="vnd.openxmlformats-officedocument.wordprocessingml.document",
        filename="КП_Ромашка_2027.docx",
    )
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(bytes(msg))


def make_ws(tmp_path: Path) -> tuple[Path, Workspace, Path]:
    root = tmp_path / "ws"
    inbox = root / "inbox" / "ООО Ромашка"
    inbox.mkdir(parents=True)
    make_docx(
        inbox / "a_Договор_1.docx",
        ["ДОГОВОР № Д-1/2026", "г. Москва, 01.01.2026", "ООО «Ромашка», ИНН 7701234567, именуемое Поставщик", "Предмет: лицензия на систему X.", "Цена: 120 000 руб., НДС 20%."],
        [["Услуга", "Цена"], ["Лицензия", "100000"], ["Поддержка", "20000"]],
    )
    make_xlsx(inbox / "b_Тарифы.xlsx")
    kp_docx = inbox.parent.parent / "kp_attachment_source.docx"
    make_docx(kp_docx, ["КОММЕРЧЕСКОЕ ПРЕДЛОЖЕНИЕ", "Тарифы на 2027 год: лицензия 110 000 руб."])
    make_eml(inbox / "c_Письмо_КП.eml", kp_docx)
    kp_docx.unlink()
    msg_fixture = ROOT.parents[1] / "plans" / "contract-registry" / "mvp" / "demo" / "incoming_quote" / "Письмо_КП_Ромашка.msg"
    if msg_fixture.is_file():
        shutil.copyfile(msg_fixture, inbox / "d_Письмо_КП.msg")
    (inbox / "e_Скан.pdf").write_bytes(b"%PDF-1.4\n% synthetic scan placeholder\n")
    (inbox / "f_Пустой.docx").write_bytes(b"")
    (inbox / "g_Картинка.tiff").write_bytes(b"not a supported document")
    shutil.copyfile(inbox / "a_Договор_1.docx", inbox / "h_Копия_договора.docx")
    import zipfile

    with zipfile.ZipFile(inbox / "i_Архив.zip", "w") as archive:
        archive.writestr("записка.txt", "Пояснительная записка к договору")
    return root, Workspace.open(root), inbox


def by_name(scan: dict, name: str) -> dict:
    return next(item for item in scan["files"] if item["original_path"].endswith(name))


def test_inventory_extracts_documents_emails_zip_and_platform_pdf(tmp_path: Path):
    root, ws, inbox = make_ws(tmp_path)
    scan = inbox_scan(ws, {})
    assert scan["ok"] is True
    counts = scan["counts"]
    assert counts["new"] >= 8
    assert counts["errors"] == 1  # zero-byte file
    assert counts["unsupported"] == 1  # tiff
    assert counts["duplicate"] == 1
    assert counts["platform_pdf"] == 1
    assert counts["extracted"] >= 5  # docx, xlsx, eml, zip, maybe msg

    contract = by_name(scan, "a_Договор_1.docx")
    assert contract["status"] == "extracted"
    got = document_get(ws, {"file_id": contract["id"], "include_tables": True})
    assert got["ok"] and "ДОГОВОР № Д-1/2026" in got["text"]
    assert got["tables"] and got["tables"][0][0] == ["Услуга", "Цена"]
    assert got["eof"] is True

    xlsx = by_name(scan, "b_Тарифы.xlsx")
    xlsx_doc = document_get(ws, {"file_id": xlsx["id"]})
    assert "Лист: Тарифы" in xlsx_doc["text"]
    assert "1200" in xlsx_doc["text"]

    eml = by_name(scan, "c_Письмо_КП.eml")
    assert eml["status"] == "extracted"
    eml_doc = document_get(ws, {"file_id": eml["id"]})
    assert "Тема: Новый прайс" in eml_doc["text"]
    assert "коммерческое предложение" in eml_doc["text"].lower()
    children = [f for f in scan["files"] if f.get("parent_file_id") == eml["id"]]
    assert len(children) == 1
    attachment = children[0]
    assert attachment["status"] == "extracted"
    attachment_doc = document_get(ws, {"file_id": attachment["id"]})
    assert "КОММЕРЧЕСКОЕ ПРЕДЛОЖЕНИЕ" in attachment_doc["text"]

    pdf = by_name(scan, "e_Скан.pdf")
    assert pdf["status"] == "platform_pdf_required"
    pdf_doc = document_get(ws, {"file_id": pdf["id"]})
    assert pdf_doc["platform_pdf"] is True
    assert "platform_pdf_info" in pdf_doc["instruction"]

    empty = by_name(scan, "f_Пустой.docx")
    assert empty["status"] == "error" and "нулевого размера" in empty["reason"]
    unsupported = by_name(scan, "g_Картинка.tiff")
    assert unsupported["status"] == "unsupported"
    duplicate = by_name(scan, "h_Копия_договора.docx")
    assert duplicate["status"] == "duplicate" and duplicate["duplicate_of"] == contract["id"]

    zip_file = by_name(scan, "i_Архив.zip")
    assert zip_file["status"] == "extracted"
    zip_children = [f for f in scan["files"] if f.get("parent_file_id") == zip_file["id"]]
    assert len(zip_children) == 1
    note_doc = document_get(ws, {"file_id": zip_children[0]["id"]})
    assert "Пояснительная записка" in note_doc["text"]

    if any(f["original_path"].endswith(".msg") for f in scan["files"]):
        msg = by_name(scan, "d_Письмо_КП.msg")
        assert msg["status"] == "extracted"
        msg_doc = document_get(ws, {"file_id": msg["id"]})
        assert "Тема:" in msg_doc["text"]

    again = inbox_scan(ws, {})
    assert again["counts"]["new"] == 0
    assert again["counts"]["existing"] == len(scan["files"]) - sum(1 for f in scan["files"] if f.get("parent_file_id"))

    status = inbox_status(ws, {})
    assert status["files_total"] == len(scan["files"])
    assert any(p["status"] == "error" for p in status["problems"])

    nxt = document_next(ws, {})
    assert nxt["ok"] and "done" in nxt
    assert not (root / "inbox" / "ООО Ромашка" / "x.txt").exists()


def test_passport_flexible_fields_card_confirm_archive_and_reports(tmp_path: Path):
    root, ws, inbox = make_ws(tmp_path)
    scan = inbox_scan(ws, {})
    contract_file = by_name(scan, "a_Договор_1.docx")
    passport = document_save_passport(
        ws,
        {
            "file_id": contract_file["id"],
            "kind": "основной договор",
            "title": "Договор № Д-1/2026",
            "number": "Д-1/2026",
            "doc_date": "2026-01-01",
            "signed": True,
            "fields": {
                "subject": "Лицензия на систему X",
                "unusual_clause": "Пункт 7.3 — нестандартная оговорка о штрафе",
                "price_total": "120000.00",
            },
            "sources": [{"file": contract_file["original_path"], "page": 1, "quote": "Цена: 120 000 руб."}],
            "confidence": {"unusual_clause": "medium"},
        },
    )
    assert passport["ok"]
    document_id = passport["document"]["id"]
    assert passport["document"]["fields"]["unusual_clause"].startswith("Пункт 7.3")

    saved = card_save_draft(
        ws,
        {
            "counterparty": {
                "name": "ООО «Ромашка»",
                "inn": "7701234567",
                "attributes": {"group": "demo-group", "custom_requisite": "значение"},
            },
            "source_folder": "inbox/ООО Ромашка",
            "contracts": [
                {
                    "number": "Д-1/2026",
                    "contract_date": "2026-01-01",
                    "title": "Договор № Д-1/2026",
                    "subject": "Лицензия на систему X",
                    "our_entity": "ООО «Заказчик»",
                    "status": "active",
                    "attributes": {"special_termination": "уведомление за 45 дней"},
                    "revisions": [
                        {
                            "effective_from": "2026-01-01",
                            "effective_to": "2026-12-31",
                            "signed": True,
                            "source_document_id": document_id,
                            "price_total": "120000.00",
                            "currency": "RUB",
                            "vat_rate": "20%",
                            "auto_renewal": True,
                            "notice_days": 30,
                            "status": "active",
                            "attributes": {"indexation": "не более 5%"},
                            "services": [
                                {"name": "Лицензия", "unit": "шт", "quantity": "1", "unit_price": "100000", "amount": "100000"},
                                {"name": "Поддержка", "unit": "мес", "quantity": "12", "unit_price": "1666.67", "amount": "20000"},
                            ],
                        }
                    ],
                }
            ],
            "questions": [{"text": "Подтвердить реквизиты и период действия?"}],
        },
    )
    assert saved["ok"] and saved["saved"]
    card = saved["card"]
    cp_id = card["counterparty"]["id"]
    contract_id = card["contracts"][0]["id"]
    assert card["counterparty"]["status"] == "draft"
    assert card["contracts"][0]["attributes"]["special_termination"].startswith("уведомление")
    assert card["contracts"][0]["revisions"][0]["services"][1]["name"] == "Поддержка"
    assert len(card["questions"]) == 1

    got = card_get(ws, {"counterparty_id": cp_id})
    assert got["ok"] and got["card"]["contracts"][0]["number"] == "Д-1/2026"

    refused = dispatch("card_confirm", {"counterparty_id": cp_id}, root)
    assert refused["ok"] is False and "открытые вопросы" in refused["error"]
    confirmed = card_confirm(ws, {"counterparty_id": cp_id, "resolve_questions": True, "comment": "Проверено руководителем"})
    assert confirmed["ok"] and confirmed["confirmed"]
    assert confirmed["archive"]["moved"] is True
    assert not inbox.exists()
    archived = root / confirmed["archive"]["to"]
    assert archived.is_dir()
    assert confirmed["archive"]["to"].startswith("archive/7701234567_")
    after = card_get(ws, {"counterparty_id": cp_id})["card"]
    assert after["counterparty"]["status"] == "confirmed"
    assert after["counterparty"]["source_folder"] == confirmed["archive"]["to"]
    assert after["questions"][0]["status"] == "resolved"

    portfolio = report_portfolio(ws, {"today": "2026-06-01"})
    assert portfolio["ok"] and len(portfolio["items"]) == 1
    assert portfolio["items"][0]["active_revision"]["price_total"] == "120000.00"
    due = report_due(ws, {"today": "2026-12-01", "days": 90})
    assert due["ok"] and due["items"]
    assert due["items"][0]["notice_deadline"] == "2026-12-01"
    assert due["items"][0]["ends_in_days"] == 30
    history = report_history(ws, {"contract_id": contract_id})
    assert history["ok"] and "120000.00" in history["markdown"]
    for rel in (portfolio["report_path"], due["report_path"], history["report_path"]):
        assert (root / rel).is_file()

    # Confirmed card is immutable as a draft; a new unknown field on a fresh draft still works.
    blocked = dispatch("card_save_draft", {"counterparty": {"id": cp_id}, "contracts": []}, root)
    assert blocked["ok"] is False and "уже подтверждена" in blocked["error"]


def test_playbook_snapshot_and_renewal_case_history(tmp_path: Path):
    root, ws, _inbox = make_ws(tmp_path)
    scan = inbox_scan(ws, {})
    contract_file = by_name(scan, "a_Договор_1.docx")
    saved = card_save_draft(
        ws,
        {
            "counterparty": {"name": "ООО Ромашка", "inn": "7701234567"},
            "contracts": [
                {
                    "number": "1",
                    "revisions": [
                        {"effective_from": "2026-01-01", "effective_to": "2026-12-31", "signed": True, "auto_renewal": True, "notice_days": 30, "price_total": "100", "currency": "RUB"}
                    ],
                }
            ],
        },
    )
    assert saved["ok"]
    contract_id = saved["card"]["contracts"][0]["id"]
    confirmed = card_confirm(ws, {"counterparty_id": saved["card"]["counterparty"]["id"]})
    assert confirmed["ok"] and confirmed["confirmed"]
    (root / "AGENTS.md").write_text("# Регламент\n\n1. Запросить КП.\n2. Получить КП.\n3. Сформировать форму продления.\n", encoding="utf-8")
    snap = playbook_save(ws, {})
    assert snap["ok"] and snap["sha256"]
    assert (root / snap["snapshot"]["snapshot_path"]).is_file()
    got = playbook_get(ws, {})
    assert got["ok"] and got["exists"] and "форму продления" in got["content"]

    without_confirm = dispatch("playbook_save", {"content": "# Регламент\nНовый порядок."}, root)
    assert without_confirm["ok"] is False and "подтверждения" in without_confirm["error"]
    changed = playbook_save(ws, {"content": "# Регламент\nНовый порядок: сначала согласование цены.", "confirmed": True})
    assert changed["ok"] and changed["changed"] is True
    assert changed["sha256"] != snap["sha256"]
    assert len(playbook_get(ws, {})["snapshots"]) == 2

    started = case_start(ws, {"contract_id": contract_id, "stage": "запросить КП", "status": "в работе", "responsible": "Руководитель", "next_action": "Отправить запрос поставщику", "next_due": "2026-12-20"})
    assert started["ok"] and started["case"]["stage"] == "запросить КП"
    case_id = started["case"]["id"]
    advanced = case_advance(ws, {"case_id": case_id, "stage": "проверить КП", "status": "на проверке", "next_action": "Сверить цены", "next_due": "2026-12-05", "note": "КП получено", "confirmed_by": "руководитель"})
    assert advanced["ok"] and advanced["case"]["stage"] == "проверить КП"
    status = dispatch("case_status", {"case_id": case_id}, root)
    assert status["ok"] and len(status["events"]) == 2
    assert status["events"][0]["event"] == "case_started"
    assert status["events"][1]["details"]["confirmed_by"] == "руководитель"

    due = report_due(ws, {"today": "2026-11-25", "days": 15})
    assert due["ok"]
    reasons = [item["reasons"] for item in due["items"]]
    assert any("notice" in r for r in reasons)
    assert any("next_action" in r for r in reasons)

    (root / "inbox" / "x.txt").write_text("hello", encoding="utf-8")
    bad = dispatch("inbox_scan", {"folder": "../outside"}, root)
    assert bad["ok"] is False
