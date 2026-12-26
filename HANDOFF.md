# Handoff: ECO AIOps Platform

Дата: 2026-11-13. Актуализация: 2026-12-26. Состояние: рабочий прототип; собран и
проверен на машине разработчика, а также эксплуатируется в закрытом контуре (по
сообщению владельца продукта, установлен более чем на 12 машинах без Python и Node).
Назначение документа: передать сессию другому агенту без потери контекста.

Связанные документы:
- `PLAN.md` — целевая архитектура, фазы, риски, открытые вопросы.
- `dev-apps/doc-writer`, `dev-apps/office-writer`, `dev-apps/doc-lookup`, `dev-apps/agent-repacker` — примеры подписанных пакетов.

## 1. Что это

Desktop-платформа для мини-приложений на базе ИИ-агентов. Пользователь ставит один
инсталлятор и загружает подписанные пакеты: у каждого свой системный промпт, скилы,
MCP-подключения и набор инструментов. Агентский движок — opencode sidecar.

Текущий статус: платформа, реестр пакетов, MCP-клиент и stdio-шлюз, чат с движком,
история чатов, уровни reasoning, стриминг и статистика ответов. Демо-приложение
`doc-writer` работает в выбранной пользователем рабочей папке: агент читает и пишет
файлы, конвертирует markdown в Word через `docx-export.exe` из самого пакета.

## 2. Запуск (dev)

```powershell
$env:ECO_PLATFORM_HOME="D:\git\rust-ai-app\.data"   # профиль разработки
cargo run --manifest-path src-tauri/Cargo.toml
```

Собранный бинарь: `src-tauri\target\debug\eco-platform.exe`.

Если профиль не задан, данные идут в `%LOCALAPPDATA%\EcoAIOps`. Движок ищется в
`ECO_OPENCODE_BIN`, затем `<home>\engine\opencode.exe`, затем
`tools\oc\node_modules\opencode-ai\bin\opencode.exe` (dev-путь).

Установка пакета: UI «Приложения» → путь к папке или `.zip` → «Установить», либо
`eco-platform.exe --install <путь>`.

Перед первой установкой нужен trust anchor:

```powershell
eco-platform.exe --trust dev\keys\trusted.pub   # debug: dev-anchor в профиле
eco-platform.exe --anchor                       # проверить source/fingerprint/anchors
eco-platform.exe --allowlist                    # статус подписанного allowlist (если есть)
```

Allowlist (prod): `%ProgramData%\EcoAIOps\allowlist.json` + `allowlist.sig`,
подпись — от активного anchor; пример — `dev/allowlist.example.json`.

## 3. Карта репозитория

| Путь | Что там |
|---|---|
| `src-tauri/src/manifest.rs` | манифест пакета, Ed25519-подпись, sha256, schema |
| `src-tauri/src/allowlist.rs` | подписанный allowlist/CRL одобренных приложений и версий |
| `src-tauri/src/registry.rs` | установка/удаление, fail-closed, список, trust anchor |
| `src-tauri/src/pack.rs` | «Мастер пакета»: init/validate/build/sign, редактирование prompt/skills/manifest |
| `src-tauri/src/artifacts.rs` | сессии, NDJSON-дампы, grep, квоты, TTL, sweep |
| `src-tauri/src/identity.rs` | короткоживущие токены приложений, отзыв, псевдоним пользователя |
| `src-tauri/src/secrets.rs` | DPAPI (CryptProtectData) |
| `src-tauri/src/mcp.rs` | MCP-клиент (streamable HTTP + SSE), лимит 64 КиБ |
| `src-tauri/src/proxy.rs` | stdio-MCP шлюз: allow-list, file tools в рабочей папке, пакетные exe, аудит |
| `src-tauri/src/engine.rs` | opencode sidecar: конфиг, запуск, сессии, чат, варианты |
| `src-tauri/src/commands.rs` | Tauri-команды платформы и чата |
| `src-tauri/src/lib.rs` | сборка приложения, startup sweep, CLI |
| `src/app.js`, `src/index.html`, `src/styles.css` | интерфейс, без npm и сборки |
| `tools/signer` | genkey / sign / verify для пакетов |
| `tools/package.ps1` | одна команда: сборка конвертера → hashes → подпись → `--verify` → `--install` |
| `tools/vendor.ps1` | вендоринг движка в `vendor/engine` (opencode + models.json + хеши) с проверкой `tools/engine.lock.json` |
| `tools/engine.lock.json` | пин движка: точная версия opencode и sha256 `opencode.exe`/`models.json` |
| `tools/build-installer.ps1` | `cargo tauri build` + dev-подпись; сам собирает движок и `eco-pack` (если не `-SkipVendor`/`-SkipPack`) |
| `tools/pack` | `eco-pack`: офлайн-утилита автора мини-приложения (init/validate/build/sign/dev-install) |
| `tools/build-pack.ps1` | сборка `eco-pack.exe` и Authenticode-подпись в `vendor/pack` |
| `tools/docx-export` | Python-скрипт markdown → docx, PyInstaller-сборка, README |
| `tools/office-kit` | Python-инструменты `read_office`/`docx`/`xlsx`, PyInstaller-сборка, README |
| `tools/diagram-render` | офлайн-рендер Mermaid (`merman`) и графиков (`charts-rs`) в PNG/SVG |
| `tools/stub-llm/server.js` | локальная заглушка OpenAI-совместимого API (порт 4098) |
| `tools/e2e-docx.ps1` | e2e: агент создаёт markdown и конвертирует в `.docx` |
| `tools/e2e-office.ps1` | офлайн e2e `office-writer`: чтение, docx/xlsx, chart/mermaid |
| `tools/ui-smoke` | Playwright-прогон UI на встроенном browser-mock |
| `dev-apps/*` | подписанные пакеты-примеры: `doc-writer`, `office-writer`, `doc-lookup`, `agent-repacker` |
| `examples/file-notes` | исходники примера: навыки + работа с файлами |
| `examples/skill-only` | готовый dev-пример: `file_scopes: workspace`, hashes и подпись |
| `examples/skill-only-source` | только `AGENTS.md` + `SKILL.md` для проверки генерации манифеста |
| `docs/MINIAPP_AUTHORING.md` | требования к исходникам мини-приложения и порядок сборки/передачи |
| `docs/REPACK_AGENT.md` | runbook для агента: переупаковка скилов, MCP и `.env`-скриптов |
| `docs/APP_LIFECYCLE.md` | процесс: разработка, тесты, подпись ИБ, тиражирование, разграничение ролей |
| `.data/` (gitignored) | рабочий профиль: пакеты, секреты, аудит, конфиг |

## 4. Что реализовано

### Режимы: локальный и корпоративный
- Окружение выбирается **при установке**: NSIS-хук `src-tauri/windows/hooks.nsh`
  спрашивает режим и пишет `%ProgramData%\EcoAIOps\install-mode.json`
  (для `/S` — аргумент `/MODE=local|corporate`). Пока файл есть, `config::load`
  переопределяет `environment` и ставит `mode_chosen=true`.
- `config.json` → `environment: local|corporate`, `role: developer|user`,
  `mode_chosen`. Роль меняется в UI; окружение для установленной версии
  заблокировано: `--mode` и «Сменить режим…» возвращают ошибку до переустановки.
- Локальный режим ставит и подписанные, и неподписанные пакеты; trust anchor и
  allowlist не требуются. Неизменность после установки держит **seal**:
  `<home>/seals/<app_id>.json` (sha256 всех файлов, кроме `engine/`, `sessions/`,
  `tmp/`, `attachments/`), проверяется при каждом запуске и в шлюзе. Правка промта/скила/скрипта/
  манифеста или лишний файл → отказ. Подписанный пакет принимается по подписи,
  если anchor активен, и лениво покрывается seal.
- Корпоративный режим — прежний контур: подпись от активного anchor + allowlist,
  проверки при установке, запуске и откате.
- Роль `user` скрывает «Мастер пакета»; роль `developer` показывает его.
  Роль не блокируется установкой: Настройки → «Включить режим разработчика» или
  `--role developer` (обратно `--role user`).
- `--verify`/`--check` учитывают режим (в локальном проверяют целостность).

### Группа скилов
- Пакет может содержать несколько `skills/<name>/SKILL.md` (и ресурсы внутри
  каталога скила). `eco-pack build` рекурсивно хеширует `skills/**`.
- При одном скиле текст по-прежнему встраивается в промпт. При нескольких платформа
  добавляет индекс и инструмент `platform_skill` (`list`/`read`); модель загружает
  нужный скил и зависимости по мере необходимости. Вызовы пишутся в аудит.
- Несколько `tools[].bin` и MCP-подключения (`http-mcp`) работают как раньше;
  порядок работы со скилами и MCP описывается в `prompt/system.md` (AGENTS.md).

### Платформа и пакеты
- Tauri v2 + WebView2, статический фронтенд (`withGlobalTauri`), npm не нужен.
- Манифест `schema_version: 2`: `app_id`, `profile.system_prompt`, `tools[]`,
  `connections[]`, `capabilities`, `docs[]`, `artifacts`, `hashes`.
- Проверка при установке и при каждом запуске: подпись manifest.json, sha256 файлов,
  версия схемы. Любая проблема — отказ (fail-closed). В local-режиме запуск сверяет
  seal через кэш по снимку метаданных (путь/размер/mtime) и digest seal: неизменённый
  пакет не перехешируется, любое изменение метаданных форсирует полную проверку.
- Установка из папки и zip (защита от zip-slip), удаление, компактный переключатель
  приложений в шапке.
- Trust anchor: Machine-scope в `HKLM\SOFTWARE\EcoAIOps\TrustedPub` (пишет только
  администратор), dev-fallback — `<home>\trusted.pub` только в debug-сборке или при
  `ECO_PLATFORM_DEV=1`. В UI виден отпечаток и источник (`machine`/`dev`).
- `min_shell_version` проверяется при установке и при каждом запуске (формат `x.y.z`,
  префикс `-suffix` игнорируется). Понижение версии запрещено; установка той же версии
  разрешена как обновление контента.
- Реестр версий: перед заменой текущая версия архивируется в
  `<home>/versions/<app>/<version>__<ts>` (без `engine`/`sessions`, до 5 версий).
  Откат — явные `--rollback`/кнопка «↩ vX», с проверкой архива и записью в аудит;
  `--check <package>` показывает `new`/`update`/`same`/`downgrade`.
- Мульти-anchor (ротация): `HKLM\SOFTWARE\EcoAIOps\TrustedPub` и dev-`trusted.pub`
  хранят до 4 активных ключей (hex через запятую/перевод строки). Подпись пакета
  принимается любым из них; `--trust` добавляет ключ, `--untrust <fingerprint|pub|all>`
  убирает (последний ключ — только с `--force`); `--anchor` показывает все отпечатки.
  В UI виден `+N` при нескольких ключах.
- Подписанный allowlist/CRL: `%ProgramData%\EcoAIOps\allowlist.json` +
  `allowlist.sig` (в dev — `<home>\allowlist.json`; `ECO_ALLOWLIST_PATH` — только
  debug-сборка и никогда не перекрывает machine-документ). Формат:
  `apps: [{app_id, versions[]}]` (пустой `versions` — любая версия),
  `revoked: [app_id]`, опциональные `issued_at`/`expires_at`. Подпись Ed25519 от
  любого активного anchor; допускается несколько строк подписей для ротации.
  Проверяется при установке, запуске и откате (включая запись отказа в аудит);
  отсутствие файла не ограничивает (действует только подпись пакета), а
  битый/просроченный/неподписанный документ блокирует всё (fail-closed).
  Отдельный статус `incomplete` — доставлен `allowlist.json` без `.sig`.
  `--allowlist`, `--allowlist-verify <file>`, `--allowlist-check <app> [version]`.

### Мастер пакета (разработка мини-приложений)
- Вкладка «Мастер пакета» в платформе: папка автора, `app_id`/название/шаблон,
  «Создать манифест из исходников» (импорт `AGENTS.md`/навыка), «Создать каркас»
  (`eco-pack init`), «Проверить» (`validate`), «Собрать zip» (`build`), dev-подпись
  (`sign`) и установка папки в профиль через обычный `install_app` (нужен anchor).
- Импорт: `pack_scan` показывает `AGENTS.md`, навыки (`skills/<name>/SKILL.md` и
  корневой `SKILL.md`), `bin/*.exe` и наличие манифеста; `pack_import` создаёт
  `manifest.json` (schema 2, версия 0.1.0, `llm`, `file_scopes` для шаблона `files`,
  `artifacts`, пустые `hashes`), переносит `AGENTS.md` → `prompt/system.md` и
  `SKILL.md` → `skills/main/SKILL.md` (перенос, не копия), существующий манифест
  не перезаписывается, `bin`-tools нужно объявить вручную. Кнопка «Применить шаблон
  к манифесту» (`pack_apply_template`) меняет `capabilities.file_scopes` без
  пересоздания пакета; после этого нужны новый `build` и `sign`.
- MCP: импорт ищет `.mcp.json`, `mcp.json`, `.vscode/mcp.json`, `opencode.json(c)`
  и добавляет id как `http-mcp` (URL/токены не переносятся); в разделе
  «MCP-подключения» видно «сервер настроен / нет в настройках» и переключатель
  записи (`pack_set_mcp` → `capabilities.external_writes`). Endpoint и токен
  задаются в «Настройках приложения → MCP для приложения» (DPAPI); глобальный
  реестр из UI убран, уже сохранённые общие определения работают как fallback.
- Утилита ищется в `ECO_PACK_BIN`, `<home>\pack\eco-pack.exe`, рядом с платформой
  (`pack\`), затем dev-пути `tools\pack\target\{release,debug}` и `vendor\pack`.
  Статус и версия видны бейджем; если бинаря нет — подсказка про `build-pack.ps1`.
- Редактирование файлов пакета ограничено `manifest.json`, `prompt/**`, `skills/**`
  (и корневыми `*.md`): чтение/запись ≤256 КиБ, UTF-8, пути только относительные,
  выход за папку пакета (включая symlink) отклоняется. Файлы больше лимита и
  бинарники в редакторе не показываются.
- Дерево файлов, редактор, создание файла и лог вывода `eco-pack` — в одном экране.
  Команды: `pack_tool_info`, `pack_scan`, `pack_import`, `pack_apply_template`, `pack_set_mcp`, `pack_init`,
  `pack_validate`, `pack_build`, `pack_sign`, `pack_keygen`, `pack_files`,
  `pack_read_text`, `pack_write_text`, `pack_pick_folder`.
- Первый шаг app-forge: `dev-apps/agent-repacker` — мини-приложение на LLM+файловых
  инструментах, которое раскладывает `source/` (AGENTS.md, скилы, скрипты, MCP)
  в пакет по `docs/REPACK_AGENT.md`, пишет манифест, адаптеры, `SECRETS_REQUIRED.md`,
  `REPORT.md` и `build.ps1`. Компиляцию exe и `eco-pack validate/build` выполняет
  автор: у мини-приложения нет shell/сети. Осталось: `bin/pack-tool.exe` и общее
  ядро `pack-core` вместо вызова CLI; сейчас мастер использует `eco-pack.exe`.
- Проверочные примеры: `examples/file-notes` (готовые исходники с навыками и файлами)
  и `examples/skill-only` (собранный/подписанный пример с file access) / `examples/skill-only-source` (только `AGENTS.md` + `SKILL.md` для проверки генерации
  манифеста); инструкции — `docs/MINIAPP_AUTHORING.md` и `docs/REPACK_AGENT.md`.

### Рабочая папка и файлы
- У каждого приложения своя рабочая папка: `config.json` → `workspaces.<app_id>`.
  Если не задана — `<home>\workspaces\<app_id>`. В шапке UI есть путь и кнопка «Выбрать».
- Агент получает `list_files`, `read_file`, `write_file`, `append_file` только если
  манифест объявил `capabilities.file_scopes: ["workspace"]`.
- Все пути относительные; абсолютные, `..` и выход за папку (включая symlink/junction)
  отклоняются после канонизации. Чтение ≤ 256 КиБ, запись ≤ 1 МиБ, листинг ≤ 200 записей.
- Квоты/TTL артефактов сессии сохраняются; рабочая папка пользователя не удаляется.
- Каждый запуск движка открывает артефакт-сессию; tool-результаты ≥ 8 КиБ (и все
  усечённые) пишутся в `sessions/<id>/dumps.ndjson` с лимитом сессии. Дамп не
  ломает tool-вызов при превышении квоты. Поиск/список: `--artifacts <app>`,
  `--grep-artifacts <app> <query> [session]`, Tauri-команды `artifact_dumps`,
  `artifact_grep`, `export_artifacts`; в настройках есть панель «Артефакты сессий»
  (приложение/сессия, использование, поиск по дампам, экспорт выбранной сессии или
  всех дампов в выбранную папку, очистка).
- Типизированная docs-подсистема удалена (P6): нет `docs.rs`, doc-команд, поля `docs`
  в манифесте/реестре и UI документов. `doc-lookup` переведён на файловый сценарий.

### Пакетные инструменты и Word
- `tools[]` манифеста может указывать `bin` — исполняемый файл внутри подписанного
  пакета. Он проверяется по хешу вместе с остальными файлами.
- Шлюз вызывает `<package>\<bin>` с фиксированными аргументами; модель задаёт только
  относительные `input`/`output`.
- У `doc-writer` это `bin/docx-export.exe` (Python-скрипт, собранный PyInstaller) и
  инструмент `docx_export`: markdown из рабочей папки → `.docx` там же.
- Пакетный exe запускается с очищенным env (без `ECO_LLM_KEY`/`ECO_AGENT_TOKEN`),
  фиксированным cwd, таймаутом 60 с (override `ECO_PACKAGE_TOOL_TIMEOUT_SECS`),
  лимитом 64 КиБ на stdout/stderr и kill дерева процессов; причина ошибки
  пишется в аудит (`problem`).
- `tools[].io`: `files` (по умолчанию; `input`/`output` в рабочей папке) или
  `json` — аргументы модели уходят JSON-объектом в stdin, stdout возвращается как
  результат (JSON парсится, иначе текст); `parameters` задаёт JSON Schema
  аргументов. Режим `json` не принимает `{input}`/`{output}` в `argv`.
- `tools[].secrets` — карта `ENV_NAME -> имя секрета DPAPI`: значения
  подставляются только в env этого процесса на время вызова; отсутствующий секрет
  даёт fail-closed. Скрипты в `skills/` не исполняются, только читается текст
  `SKILL.md`; исполняемый код оформляется как `tools[].bin`.
- `.env`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `id_rsa*`, `credentials*` в пакете
  запрещены: `eco-pack validate/build` возвращает ошибку; секреты — только через
  DPAPI (`tools[].secrets` или MCP-подключение).
- Конвертер является частью мини-приложения, а не платформы. Платформа не ищет его
  по глобальным путям и не запускает свои экспорты.
- Пересборка и подпись пакета — `tools/package.ps1` (см. §7).

### Пакет `office-writer` (Word + Excel + схемы)
- Два бинарника в одном подписанном пакете:
  `bin/office-kit.exe` (`read_office`, `docx_export`, `xlsx_export`) и
  `bin/diagram-render.exe` (`render_chart`, `render_mermaid`).
- `read_office` разбирает только `.docx`/`.xlsx` (legacy `.doc`/`.xls` — отказ),
  пишет `<output-stem>.md` и `<output-stem>.assets/`, формулы сохраняет текстом,
  лист обрезает до 200×40 с пометкой.
- `docx_export` понимает markdown-подмножество `doc-writer` плюс картинки
  отдельной строкой; `xlsx_export` принимает markdown-таблицы или `workbook.json`
  (листы, ширины, форматы, merged, формулы, нативные графики openpyxl, картинки).
- Рендер офлайн, без браузера: Mermaid через `merman` (12.3, системные шрифты,
  `layout-cytoscape` без EPL-ELK), графики через `charts-rs` (JSON, PNG/SVG).
  Вход графика — тот же `chart`-блок, что в чате; поддерживаются bar/line/pie/
  doughnut/radar/scatter, bar+line mix, area (`line`+`fill`), горизонтальные
  столбцы (`indexAxis:"y"`), stack и вторая ось через `options.scales`.
- Пиксельного паритета с превью чата нет: экспорт рендерит тот же исходник
  нативными движками. Документы Office/PDF из чата теперь копируются в
  `<workspace>/inbox` (P18), поэтому `read_office` может их читать; отдельного
  PDF-экстрактора нет.
- Сборка: `tools/office-kit/build.ps1`, `tools/diagram-render/build.ps1`;
  `tools/package.ps1` теперь сам вызывает оба скрипта по `tools[].bin`.
  Офлайн-проверка — `tools/e2e-office.ps1` (`-Agent` добавляет `--chat-async`).

### Дистрибутив и закрытый контур
- `tools/vendor.ps1` собирает `vendor/engine` (`opencode.exe` + `models.json`),
  Tauri-бандл кладёт его в `engine/` рядом с `eco-platform.exe`.
- `bundle.active: true`: NSIS `perMachine`, WebView2 `skip` — рантайм ставится
  на машину отдельным пререквизитом (Evergreen Standalone Installer x64,
  GPO/Intune/SCCM), поэтому установщик ~150 МБ и не растёт вместе с пакетом
  Microsoft.
- Движок запускается с `OPENCODE_DISABLE_MODELS_FETCH`, `..._DEFAULT_PLUGINS`,
  `..._LSP_DOWNLOAD`; провайдер встроен в бинарь, npm в рантайме не нужен.
- Установщик подписывается dev self-signed сертификатом (`tools/build-installer.ps1`);
  для поставки нужен сертификат УЦ/ИБ.
- Фактическая эксплуатация (по сообщению владельца продукта, 2026-12-26): установлен
  более чем на 12 машинах в закрытом контуре без Python и Node; на всех машинах
  работает. Повторная установка поверх существующей — как с предварительным удалением,
  так и без него — работает корректно. При установке Windows предупреждает о
  неизвестном издателе — это следствие dev self-signed сертификата. Установка требует
  прав локального администратора (`perMachine`).

### Секреты
- DPAPI (per-user) в `<home>\secrets\<name>.bin`, в конфиг не попадают.
- UI: «Ключ модели (DPAPI)» + произвольные секреты; CLI `--secret-add`, `--import-auth`.

### Идентичность агента и аудит LLM
- При старте движка платформа выпускает короткоживущий токен приложения
  (12 ч, `identity/tokens.json` хранит только sha256). Сырой токен не пишется
  на диск: он передаётся через env движка и подставляется в конфиг как
  `{env:ECO_AGENT_TOKEN}` (и в provider headers, и в environment MCP-сервера).
- Запись хранилища атомарная (temp + rename) и под межпроцессным lock-файлом;
  повреждённый `tokens.json` — ошибка (fail-closed), а не пустой store.
- Каждый вызов LLM маркируется `X-Agent-Id`, `X-Agent-Version`, `X-User`
  (стабильный псевдоним `u_<hex>`), `X-Request-Id`, `X-Agent-Token-Id`.
  Сам токен на внешний LLM-gateway не отправляется.
- Шлюз проверяет токен при старте и на каждом вызове инструмента; отозванный или
  истёкший токен — отказ. Remote MCP-вызовы получают `X-Agent-Id`, `X-User`,
  свежий `X-Request-Id` и `X-Agent-Token-Id`.
- Аудит: `action: llm` на каждый ход (app/version, token_id, request_id, модель,
  tokens in/out/reasoning, ms, ok) и `action: tool`/`tool_denied`; содержимое
  сообщений не пишется. `token_issue`, `token_revoke`, `app_revoke`,
  `app_unrevoke` — в `audit/<app>.jsonl`.
- `--revoke <token-id>` отзывает один токен; `--revoke <app-id>` ставит durable
  маркер: перезапуск приложения не выпустит новый токен до `--unrevoke <app-id>`.
  Обе формы останавливают движок; `--tokens` показывает токены и отозванные app.
- `engine.pid` хранит JSON `{pid,image,created}`; kill выполняется только если
  процесс совпадает по образу/времени создания, а `taskkill` подтвердил успех.
  `Engine::Drop` удаляет pid-файл только если тот всё ещё принадлежит ему.

### MCP
- Клиент: `initialize` → `tools/list` → `tools/call`, JSON или SSE, `Mcp-Session-Id`,
  Bearer-токен, лимит ответа 64 КиБ, таймауты.
- Определения серверов (URL может содержать секретный путь) лежат в DPAPI.
- Ручной вызов из UI: сервер + инструмент + JSON-аргументы, с проверкой allow-list
  по подписанному манифесту и записью в `audit/<app>.jsonl`.
- **TLS: используется native-tls (Schannel), не rustls.** В этом контуре rustls
  упирается в таймаут на `mcp.context7.com`, Schannel работает (см. раздел 7).

### Движок и чат
- opencode 1.19.5 как sidecar, один инстанс на открытое приложение.
- Конфиг генерируется платформой: провайдер `gw` (`@ai-sdk/openai-compatible`),
  единственный local MCP-сервер `platform` (`eco-platform.exe --mcp-proxy <app> <session>`),
  `permission: {"*":"deny"}` + точечные allow на `platform_*`, все встроенные tools
  выключены, автообновление и sharing off.
- Подменённые `HOME`/`USERPROFILE`/`XDG_*`, случайный пароль сервера + Basic auth.
- Секреты передаются через env: в конфиге `{env:ECO_LLM_KEY_<PROVIDER>}`, значения
  в DPAPI (`llm.<provider>`; для `gw` поддерживается legacy `llm_api_key`).
- Запуск движка — в `spawn_blocking`, UI не блокируется. Осиротевший движок после
  жёсткого падения прибирается при старте платформы по `engine.pid` (pid/образ/время
  создания), а также перед повторным запуском того же приложения.
- Переключение приложения не останавливает движок: незавершённый ход продолжается и
  при возврате подтягивается финальная история + busy. Возврат в каталог
  (`close_all_apps`) останавливает все движки; смена рабочей папки — только движок
  этого приложения.
- Провайдеры и модели — из настроек: `llm_providers` (endpoint + ключ + набор
  моделей), глобальный `llm_default`, per-app `llm_models`. Возможности каждой
  модели задаются явно в её `capabilities` (`vision`, `reasoning`,
  `reasoning_efforts`, `context_tokens`, `output_tokens`) и попадают в
  model-блок провайдера (`attachment`, `reasoning`, `tool_call`, `modalities`,
  `limit`, `variants`). Legacy `llm_endpoint/llm_model/llm_capabilities` при
  сохранении мигрируют в провайдера `gw`. Селектор Reasoning строится из
  capabilities выбранной модели и скрывается для модели без рассуждений;
  неизвестный/выключенный вариант отклоняется до вызова движка (и в CLI
  `--chat`).
- Сжатие контекста: ручная кнопка в чипе контекста (`POST /session/{id}/compact`,
  затем перечитывание истории) и авто-компакция после завершённого хода, если
  `compaction_auto` включён и занято ≥ `compaction_threshold_percent` (по умолчанию
  выключено, 80%). После авто-компакции — cooldown 2 минуты на сессию.
- Если у пакета нет ни `file_scopes`, ни `bin`-tools, ни `http-mcp`, движок
  добавляет в системный промпт явное ограничение «инструменты недоступны». Сырая
  разметка вызова инструмента (DSML) в ответе модели заменяется предупреждением,
  а не отображается как текст.
- Вложения в промпт: до 3 файлов. Изображения (`png/jpeg/webp/gif`, ≤4 МиБ,
  проверка магических байтов) уходят `file`-part'ом с data URL и требуют
  `vision` у выбранной модели; текстовые файлы (`text/*`, json/yaml/toml/xml/js,
  ≤256 КиБ, UTF-8) вставляются text-part'ом с маркером `[attachment: name]`;
  документы (PDF/docx/xlsx/pptx/odt/ods/odp, ≤25 МиБ, ≤50 МиБ на ход) не
  отправляются телом, а копируются в `<workspace>/inbox` и доступны инструментам
  (P18). UI: кнопка выбора файла, drag&drop, чипы с удалением; история показывает
  вложения чипами, тело текстового файла и путь inbox в чат не выводятся.
- Чаты: список, создание, переключение, удаление; заголовок из первого сообщения;
  сессии сохраняются между запусками (проверено 11 → 12 при создании нового).
- Прогресс: SSE `/global/event`, события `chat://stream|update|busy|error|retry` с id сессии.
  Стрим показывает reasoning и текст по мере генерации (троттлинг 80 мс), финальная
  история приходит из `GET /session/{id}/message` после завершения хода.
  «Занят» — на уровне сессии, можно работать в другом чате параллельно.
- Стоп: `/session/{id}/abort`; таймер «думает… N с».
- Рендер: markdown (заголовки, списки, GFM-таблицы, код, жирный), блок «Размышления» (свёрнут),
  блоки кода с языком и кнопкой «Копировать», офлайн-подсветка синтаксиса
  (`src/vendor/highlight.min.js`), статистика (вход/выход/reasoning, tok/s, время, модель),
  кнопка «Копировать».
- Ссылки из ответов: `http(s)://` и `mailto:` рендерятся ссылками и открываются через
  системный обработчик (`open_external` → `ShellExecuteW`), а не навигацией внутри
  webview; остальные схемы (`file:`, `javascript:`, `data:`, кастомные) отклоняются и
  на бэкенде (`src-tauri/src/workspace.rs`, `url_allowed`). Клик по ссылке не уводит
  приложение, средний клик тоже перехвачен.
- Файлы из чата: упоминания артефактов рабочей папки (`report.md`, `out/report.docx`)
  рендерятся чипами — клик открывает файл в обработчике по умолчанию, иконки дают
  «показать в папке» и «сохранить копию…». Открываются только документы, изображения
  и текст (`src-tauri/src/workspace.rs`): скрипты, исполняемые файлы, а также HTML/SVG
  (могут исполнить скрипт в браузере) отказаны, путь проходит ту же проверку на выход
  из рабочей папки, что и файловые инструменты агента, а каждое действие пишется в аудит
  с `source: "user"`. В шапке рабочей папки есть кнопка «Открыть».
- Перед открытием в оболочку снимается verbatim-префикс `\\?\` (его возвращает
  `canonicalize`, а ShellExecute/Explorer такие пути молча игнорируют). Для текстовых
  форматов (md/txt/json/yaml/…), если расширение ассоциировано со скриптовым хостом
  (node, powershell, python, wscript), файл открывается в Блокноте, а не исполняется.
- При старте приложение удаляет из своего окружения `ELECTRON_RUN_AS_NODE` и
  `ELECTRON_NO_ATTACH_CONSOLE`: терминал редактора выставляет их детям, и унаследованный
  флаг заставляет VS Code открывать файл как Node-скрипт (`node:electron/js2c/...`).
- Аудит ручных MCP-вызовов: `audit/<app>.jsonl`.

### Оболочка (design-next) и сессии
- Единый сайдбар: карточка агента с переключением приложения, «Новый диалог» (Ctrl+N),
  поиск по истории, список сессий с группами «Сегодня / Вчера / На этой неделе / Ранее»,
  нижняя навигация и тема. Сворачивание в рельс — Ctrl+B; в рельсе история открывается
  иконкой часов или Ctrl+K и закрывается кликом мимо/Escape.
- Переименование сессии: двойной щёлчок по элементу истории → Enter сохраняет
  (`chat_rename` → `PATCH /session/{id}`), Escape отменяет.
- Тосты складываются в стек справа сверху (до 4, клик скрывает). Деструктивные действия
  (удаление чата, удаление/откат пакета, очистка артефактов) спрашивают через собственный
  диалог `#confirm-overlay`, а не `window.confirm`.
- Настройки контура открываются выезжающей панелью справа со скримом
  (`#tab-settings.active`, закрытие — крестик, клик по скриму, Escape).

### Шлюз инструментов (MCP-прокси)
- Тот же бинарь в режиме `--mcp-proxy <app_id> <workspace>`; открывается по stdio.
- Движок видит один сервер `platform`:
  - файловые инструменты, если у пакета `file_scopes: ["workspace"]`;
  - пакетные инструменты из `tools[].bin` (например, `docx_export`);
  - remote MCP-инструменты объявленных `http-mcp` подключений (`<connection>_<tool>`).
- Write-инструменты remote MCP не выдаются без `capabilities.external_writes`; файловые
  и пакетные инструменты управляются `file_scopes` и подписью пакета.
- Каждый вызов: проверка манифеста (fail-closed), allow-list, лимиты вывода, запись в
  `audit/<app>.jsonl` с `source: "agent"`, `failed`, `took_ms`.
- Файловые пути канонизируются и обязаны остаться внутри рабочей папки; `..`, абсолютные
  пути и symlink-выходы отклоняются.
- `docx_export` запускает `<package>\bin\docx-export.exe --input <abs> --output <abs>`;
  вход и выход — относительные пути рабочей папки.
- URL и токены MCP-серверов не попадают в конфиг движка: прокси берёт их из DPAPI.
- Проверено: `opencode mcp list` → `platform connected`; модель вызвала
  `platform_write_file` и `platform_docx_export`; файлы появились в рабочей папке.

### Подтверждения инструментов (брокер)
- Политика `defaults.write` / `defaults.exec`: `ask` по умолчанию, плюс per-app
  переопределение (`permissions.apps`). Незаданное поле пакета наследует глобальное
  значение, а не копирует его на момент сохранения.
- Любой инструмент с `tools[].bin` — это **exec**, независимо от `stream` в манифесте:
  иначе `.exe`, объявленный как `write`, обходил бы подтверждение запуска. Постоянный
  грант для пакетного бинаря возможен только при покрытии хешем.
- Решения: «разрешить один раз», «на чат», «всегда для пакета» (грант привязан к
  версии пакета, рабочей папке, режиму и хешу бинаря), «отклонить» (отклоняет и
  остальные ожидающие запросы сессии, каждому отправляя ответ движку).
- Таймаут 30 минут: по истечении все ожидающие запросы сессии отклоняются с
  аудитом `timeout`/`timeout_cascade`.
- Недоступный `/global/event` в UI-режиме — fail-closed до отправки сообщения;
  headless (`--chat`, `--chat-async`) по умолчанию разрешает инструменты и
  переключается на политику профиля при `ECO_PLATFORM_TOOL_POLICY=ask`.
- Гранты меняются только брокером: `save_config` не принимает их из UI, поэтому
  сохранение настроек не воскрешает отозванные разрешения.
- События: `chat://permission`, `chat://permission_resolved`; аудит — `type: "permission"`
  в `audit/<app>.jsonl`.
- Карточка показывает цель вызова (`metadata.target`): движок присылает аргументы
  только в tool-части (`state.input`), поэтому `engine.rs` запоминает `callID` и
  короткую цель — `path`/`filePath`/`file`/`target`, для `docx_export`
  `input → output`; значения обрезаны (160 символов на значение, 240 на всю цель),
  содержимое файлов в metadata не попадает.
- Если `permission.asked` пришёл раньше tool-части, запрос остаётся в ожидании и
  поздняя часть досылает цель событием `PermissionBusEvent::Updated`: брокер
  заменяет запись в `pending_permissions` и повторно эмитит `chat://permission`,
  карточка обновляется без повторной политики и без аудита (очередь ограничена
  16 записями и чистится по `permission.replied`).

### CLI
`--mode`, `--verify`, `--install`, `--list`, `--trust`, `--untrust`, `--anchor`,
`--allowlist`, `--allowlist-verify`, `--allowlist-check`, `--artifacts`,
`--grep-artifacts`, `--secret-add`,
`--import-auth`, `--mcp-probe`, `--mcp-call`, `--mcp-add`, `--mcp-call-app`,
`--chat <app> <text> [low|medium|high]`, `--chat-async`, `--chat-sessions`,
`--tokens [app]`, `--issue-token <app> [ttl-hours]`, `--revoke <token-id|app-id>`,
`--unrevoke <app-id>`.

### Тесты
`cargo test --manifest-path src-tauri/Cargo.toml` — 61 тест: подпись/хеши/схема,
path traversal, sweep артефактов, разбор MCP (JSON/SSE),
лимит ответа, разбор endpoint, allow-list, file tools и path escape шлюза,
allowlist (версии/revoked/TTL/две подписи) и ротация anchor.
- `tools/ui-smoke` статически сверяет все id из `$("...")` в `src/app.js` с DOM, плюс проверки плотности шапки, высоты лога, отсутствия горизонтального переполнения и видимости контролов настроек.

## 5. Что проверено вживую

- Установка из папки и zip; подмена файла в пакете → `hash mismatch`, отказ.
- Пакет без `manifest.sig` → отказ.
- Версии: установка 0.1.0 → повторная 0.0.9 отклонена (`downgrade rejected`);
  пакет с `min_shell_version: 99.0.0` отклонён fail-closed.
- Реальный шлюз `https://routerai.ru/api/v1`, модель `~deepseek/deepseek-v4-flash-latest`:
  чат отвечает за 4–10 с.
- Вызов context7 через платформу: `resolve-library-id` 1929 байт, запись в аудит.
- Шлюз: `opencode mcp list` → `platform connected`; модель вызвала
  `platform_write_file` и `platform_docx_export`; файлы появились в рабочей папке.
- Рабочая папка: `read_file("../secret.txt")` отклонён шлюзом
  (`path must stay inside the workspace`); write/read/append работают.
- Разные уровни reasoning дают разное поведение модели.
- Стриминг: `--chat-async` печатает растущий reasoning/текст до завершения хода;
  UI-события `chat://stream` проверены через Playwright с моками Tauri (частичный
  текст, замена, финальный update, игнор позднего стрима).
- UI: список чатов, переключение, удаление, скролл списка, markdown, статистика,
  копирование — проверено через Playwright с моками Tauri.
- doc-writer: агент создал `note.md` в выбранной папке и сконвертировал в `note.docx`;
  обратное чтение Word совпало с markdown. `--chat-async` использует ту же папку.
- Отсутствие осиротевших движков после перезапуска.
- Офлайн-движок: vendored `opencode.exe` + `models.json`, мёртвый прокси, чат через
  `--chat-async` завершился (`prompt finished`), внешних TCP-соединений у движка нет,
  npm/node_modules в профиле не создаются.
- Инсталляторы собраны `cargo tauri build`: MSI 285.5 МБ и NSIS 267 МБ.
  Административное извлечение MSI (`msiexec /a`) дало раскладку
  `eco-platform.exe` + `engine\opencode.exe` + `engine\models.json`; чат из этой
  раскладки без `ECO_OPENCODE_BIN` и с мёртвым прокси работает.
- Версии: установка 0.1.0 → 0.2.0 архивирует 0.1.0; повторная установка 0.1.0
  отклонена; `--rollback` вернул 0.1.0, `--history` показывает 0.2.0/0.1.0,
  в `audit/doc-writer.jsonl` появилось событие `rollback` с `source: admin`.
- Authenticode: self-signed `CN=ECO AIOps Dev`; `Get-AuthenticodeSignature` даёт
  `Valid` для `eco-platform.exe`, MSI и NSIS (сертификат добавлен в
  `CurrentUser\Root`/`TrustedPublisher`). В MSI-раскладке exe тоже подписан.
- Доверие: release-сборка игнорирует `<home>\trusted.pub` (`--anchor` → `ok:false`),
  `--trust` без прав администратора отклоняется, `ECO_PLATFORM_DEV=1` включает
  dev-anchor; установка и отказ по хешам пишутся в `audit/<app>.jsonl`.
- P10: два активных anchor (dev-key + второй ключ), `--trust` добавил второй
  (`added:1`), пакет прошёл проверку; allowlist, подписанный **вторым** ключом,
  дал `status:valid`, `--allowlist-check` — `allowed`; запрет чужого приложения и
  версии `0.2.0` отклонён, установка отклонена с `reason:allowlist`; revoked
  заблокировал `--chat-async` до старта движка (`action:open`, `reason:allowlist`);
  подмена `allowlist.json` без переподписи дала `status:invalid`; `--untrust`
  по отпечатку оставил один anchor.
- P7: `tools\e2e-docx.ps1` на реальном LLM создал `note.md` и `note.docx`
  (37 КБ, ZIP-заголовок), аудит `platform_write_file` + `platform_docx_export`;
  `tools/ui-smoke` (`npm test`) прошёл: каталог, allowlist-бейдж, disabled у
  недоверенного пакета, markdown/статистика чата, переключение приложения.
- P11: `read_file` на 14 КБ через `--mcp-proxy` создал
  `sessions/s-test-artifacts/dumps.ndjson` (14486 байт); `--artifacts` и
  `--grep-artifacts doc-writer ARTIFACTNEEDLE` нашли запись, токены/тестовые
  файлы после проверки удалены.
- `cargo test` — 54 теста, включая detection/derive старых заголовков и схему
  пакетного инструмента с `input`/`output`.
- `eco-pack` (release, Authenticode `Valid`): `init` → `validate` (до build падает на
  непокрытых hashes) → `build` (zip) → `keygen` → `sign` → `verify` → `dev-install`
  в отдельный профиль через debug-платформу; пакет виден в `--list` как trusted,
  установка попала в аудит.
- Идентичность (P4): `--issue-token` → `--tokens` → `--revoke <app>` (durable
  маркер: `--issue-token` и `--chat-async` отказывают до `--unrevoke`);
  `--mcp-proxy` с отозванным токеном завершается `agent token ... is revoked`,
  с валидным — `initialize` отвечает; токен не пишется на диск (tool-вызов
  работает только через env-подстановку); `--revoke` с чужим pid отказывается
  убивать процесс; `agent.token` больше нет, `engine.pid` удаляется после
  остановки; в аудите `action: tool` с `token_id`/`request_id`/`agent_id`,
  затем `action: llm` с токенами и `request_id`.
- P5: `docx_export` в живом ходе сконвертировал markdown в `.docx` при очищенном
  env; unit-тест `package_runner_enforces_timeout_and_captures_output` прерывает
  зависший процесс по таймауту.
- Полевая эксплуатация (по сообщению владельца продукта, 2026-12-26): более 12
  установок в закрытом контуре без Python и Node, всё работает. При установке Windows
  предупреждает о неизвестном издателе; требуются права локального администратора.
  Повторная установка поверх существующей — с предварительным удалением и без — также
  работает корректно.

## 6. Что НЕ реализовано (важно)

> **Актуализация 2026-11-19.** Актуальный читаемый roadmap: `docs/ROADMAP_CURRENT.md`.
> Ниже — только оставшиеся пробелы. Уже есть и не
> считается пробелом: Word/Excel в пакете `office-writer` (`docx-export`/`office-kit`),
> Mermaid/Chart.js и экспорт SVG/PNG, drag-and-drop и вставка изображений из буфера,
> поиск/переименование чатов, token-контекст-чип, MCP-probe, артефакты
> (`artifact_list/search/read`), allowlist/токены/подпись, офлайн-npm (seed lockfile),
> WebView2 preflight и single-instance.
>
> - **draw.io:** отдельного `.drawio` нет; `office-writer` сохраняет по одной схеме в
>   `.mmd`, draw.io 31+ его импортирует, draw.io 30 — нет. Нативный `.drawio` и
>   многолистовая книга — только если нужна совместимость с 30 или один файл на сессию.
> - **MCP stdio:** не требуется; поддерживается только HTTP-MCP.
> - **OS-песочница:** для прототипа не внедряется. Если sandbox распространить на
>   движок, MCP-прокси наследует контейнер: нужен ACL на `sessions`/`audit`/workspace
>   или вынос прокси, иначе `artifact_*` и запись дампов/аудита блокируются. Sandbox
>   только `bin/*.exe` артефакты не ломает: файлы пишет/читает прокси, а не exe.

### Блокеры для «настоящего» продукта
1. **Подпись есть, но dev-сертификатом.** `bundle.active: true`, NSIS `perMachine`,
   WebView2 `skip` (рантайм — отдельный пререквизит машины); MSI/NSIS собираются.
   `tools/build-installer.ps1` создаёт self-signed `CN=ECO AIOps Dev` и подписывает
   exe/MSI/NSIS (SHA-256). Для поставки нужен сертификат УЦ/ИБ (thumbprint или
   `signCommand` для HSM), CI, SBOM, SAST/SCA. Базовая установка и работа в закрытом
   контуре уже подтверждены более чем на 12 машинах без Python и Node (по сообщению
   владельца продукта, 2026-12-26); до production-сертификата остаётся предупреждение
   Windows о неизвестном издателе, установка требует прав локального администратора.
   Повторная установка поверх существующей (с предварительным удалением и без) также
   работает корректно. Для офлайн-сборки нужны кеши Tauri
   `%LOCALAPPDATA%\tauri\{NSIS,WixTools314}`; вариант `fixedRuntime` с локальной
   папкой рантайма остаётся альтернативой.
2. **opencode вендорен скриптом, а не артефактом в git.** `opencode.exe` — 198 МиБ,
   выше жёсткого лимита GitHub в 100 МБ на файл, а LFS в проекте не используется;
   коммитить бинарь в git нельзя. `tools/vendor.ps1` кладёт `opencode.exe` и
   `models.json` в `vendor/engine` (gitignored) и **сверяет источник с
   `tools/engine.lock.json`** (точная версия + sha256 exe/models, npm-зависимость
   закреплена как `1.19.5`); расхождение — отказ. Платформа ищет бинарь
   в `<home>/engine`, рядом с exe (`engine/opencode.exe`) и `tools/oc`. С флагами
   `OPENCODE_DISABLE_MODELS_FETCH`/`DEFAULT_PLUGINS`/`LSP_DOWNLOAD` движок не ходит
   в сеть и не требует npm: провайдер `@ai-sdk/openai-compatible` встроен в бинарь.
   Исключение — фоновый install `@opencode-ai/plugin` в config dir; закрыт seed-файлами
   `package.json`/`package-lock.json`/`node_modules` (2026-11-19).
   Поставка самого бинаря — через CI/артефакт-хранилище (часть отложенного P2), а не
   через git: в git лежат только lock, версия npm-пакета и скрипт вендоринга.

### Функциональные пробелы (актуально на 2026-11-21)

- **Чат.** Нет виртуализации истории/«загрузить раньше», цитирования, цитат и
  чекбоксов в markdown. Стоимость — оценка по ценам моделей; фактические данные
  шлюза не требуются.
- **Аудит.** Tail и ротация журнала есть; нет viewer/фильтров/экспорта.
- **Квоты и лимиты.** `profile.max_steps`, tool-call/мин и сериализация MCP
  применяются; нет общего лимита одновременных движков и очереди запуска.
- **Данные.** Backup/restore не требуется (профиль — папка `.data`); политика
  хранения артефактов остаётся в конфиге, UI не нужен.
- **Локализация и доступность.** i18n нет (только RU); ARIA частично, focus-trap в
  диалогах нет.
- **Пакеты и производительность.** Проверка seal кэшируется по метаданным.
  `eco-pack --dry-run/--reproducible/SBOM` сняты как оверинжиниринг: подписи и
  `hashes` достаточно, SBOM — только по требованию ИБ. Матрица совместимости
  платформа × пакет отложена.
- **Обновления и поставка.** Нет канала обновления платформы/движка/пакетов (кольца,
  откат платформы, runtime-проверка хеша `opencode.exe`); production Authenticode, CI,
  SBOM/SAST/SCA не закрыты. Базовая установка и работа в закрытом контуре без Python
  и Node подтверждены на 12+ машинах (по сообщению владельца продукта, 2026-12-26);
  автоматические CI-прогоны установки на чистой машине по-прежнему отсутствуют.
  Observability LLM-аудита отложена.
- **Движки.** Нет общего лимита одновременных движков и очереди запуска.
- **Песочница.** Движок и инструменты работают с правами пользователя. Пакетные exe
  получают очищенный env, таймаут, лимит вывода и kill дерева, но это не изоляция
  ФС/сети. Решение 2026-11-14: для прототипа не внедрять; при возврате — сначала
  `bin/*.exe`, затем движок, с матрицей совместимости и ACL (см. актуализацию выше).
- **ПДн/псевдонимизация.** Не требуются на текущем этапе.

### Решения по объёму (2026-11-13)

- **Разбор логов удалён.** `eco-logs` и его инструменты убраны из репозитория и профиля.
- **`doc-writer` — файловый агент.** Пользователь выбирает рабочую папку; агент получает
  `list_files`/`read_file`/`write_file`/`append_file` и не может выйти за папку.
- **Конвертер принадлежит мини-приложению.** `docx-export.exe` лежит в
  `dev-apps/doc-writer/bin`, включён в `hashes` и подпись пакета. `tools/docx-export`
  — исходник и сборка PyInstaller; платформа не ищет конвертер по глобальным путям.
- **Отправка в Observability отложена** — пока не на чем настраивать; остаётся локальный
  аудит `audit/<app>.jsonl`.
- **Маскирование ПДн/псевдонимизация не требуются** на данном этапе.
- **Платформенного Python-рантайма не будет (2026-11-19).** Python-инструменты
  задумывались как способ авторам собирать exe; часть библиотек уже на Rust, отдельный
  runtime/venv/wheelhouse больше не нужен. Автор собирает exe сам (например,
  PyInstaller), платформа запускает только готовые `bin/*.exe` из подписанного пакета.

## 7. Окружение и особенности

- Windows 10/11, rustc/cargo 1.97.1, MSVC Build Tools 2022, WebView2 157,
  Node 22 (npm работает только через `npm.cmd`; `npm.ps1` блокируется
  ExecutionPolicy), Python не требуется.
- Tauri CLI 2 установлен (`cargo install tauri-cli --version "^2"`); `cargo tauri build`
  в `src-tauri` собирает MSI и NSIS. NSIS/WiX/WebView2-bootstrapper скачиваются при
  первой сборке и кешируются в `%LOCALAPPDATA%\tauri`.
- `signtool.exe` есть в Windows Kits 10.0.26100 (Tauri находит сам).
  Dev-подпись: `CN=ECO AIOps Dev`, self-signed, `Cert:\CurrentUser\My`,
  thumbprint `FE1D3554E6A62D645A94E77D9E7D437827B45F05` (до 2029-11-14, ключ
  non-exportable). `tools/build-installer.ps1 -Trust` дополнительно кладёт его в
  `CurrentUser\Root`/`TrustedPublisher` — только для локальной проверки.
  Tauri после бандлинга оставляет `target\release\eco-platform.exe` без подписи,
  поэтому скрипт подписывает его повторно; подписанные копии внутри MSI/NSIS.
- crates.io и registry.npmjs.org доступны **на этой машине**. В целевом контуре —
  нет, нужен vendor/mirror.
- **rustls не проходит** к `mcp.context7.com` (таймаут 60 с), Schannel проходит.
  Поэтому `ureq` собран с `native-tls`.
- opencode **не требует npm на старте**, если заданы офлайн-флаги: провайдер
  `@ai-sdk/openai-compatible` и его зависимости встроены в бинарь. Проверено: чат через
  vendored `opencode.exe` при мёртвом прокси и нулевых внешних соединениях.
- Дистрибутив движка: `tools/vendor.ps1` → `vendor/engine` (`opencode.exe`,
  `models.json`, `VERSION.txt`, `sha256.json`). Скрипт сверяет версию и sha256
  источника с `tools/engine.lock.json` и падает при расхождении; намеренное
  обновление движка — `-UpdateLock` (пишет lock), `-VersionOverride` нужен, если
  версия не читается из `tools/oc`. Платформа передаёт
  `OPENCODE_MODELS_PATH`, если `models.json` лежит рядом с бинарём; иначе модели
  берутся встроенные, без похода на models.dev.
- Шлюз инструментов — тот же `eco-platform.exe` с `--mcp-proxy <app> <workspace>`; у
  движка подменены `HOME`/`XDG_*`, поэтому рабочая папка и home передаются абсолютными
  (`canonicalize`, на Windows с префиксом `\\?\`).
- Файловые инструменты работают только в рабочей папке приложения; путь проверяется
  канонизацией. Пакетный exe запускается из каталога установленного пакета.
- Стриминг идёт через `/global/event` (не `/event`): per-instance поток не видит
  события сессии, если её каталог отличается от `cwd` движка. В `/global/event`
  событие лежит в `payload`, сверху — `directory`/`project`; синк-события (`sync`)
  игнорируются.
- Пакет собирается и подписывается одной командой:
  `powershell -File tools\package.ps1` (сборка `docx-export.exe` через PyInstaller,
  пересчёт `hashes` для prompt/skills/bin, подпись `dev/keys/dev.key`, `--verify`,
  `--install` в `ECO_PLATFORM_HOME` или `.data`). Ключи: `-SkipConverter` — не
  пересобирать exe; `-Wheelhouse <dir>` — офлайн-зависимости PyInstaller;
  `-NoInstall` — только собрать и проверить; `-PackageDir` — другой пакет.
  Офлайн-сборка конвертера: wheelhouse (см. `tools/docx-export/README.md`).
- PowerShell 5.1: не использовать `Get-Content`/`Set-Content` на UTF-8 файлах без
  явной кодировки — уже приводило к mojibake в `app.js`.
- `dev-apps/**/manifest.json` и `manifest.sig` помечены `-text` в `.gitattributes`:
  подпись считается по байтам, и CRLF-конверсия Git делает её невалидной. Не убирать
  эти правила и не пересохранять манифест с другим переводом строк.

## 8. Данные в dev-профиле (`.data`, gitignored)

- `trusted.pub` — dev-anchor, отпечаток `48efcf9d72861a68`; действует только в
  debug-сборке или при `ECO_PLATFORM_DEV=1`. Release-сборка его игнорирует.
- `config.json` — `llm_providers` (routerai endpoint + модели с capabilities),
  глобальный `llm_default` и per-app `llm_models`; legacy-поля сохранены для
  миграции, `workspaces` (рабочие папки приложений).
- `secrets/llm_api_key.bin` — ключ шлюза, импортирован из `auth.json` Kilo,
  значение в репозиторий и логи не попадало.
- `apps/doc-writer`, `apps/doc-lookup` — установленные пакеты; у каждого свой
  `engine/` (конфиг, сессии, pid). `apps/doc-writer/bin/docx-export.exe` — конвертер
  из подписанного пакета.
- `audit/doc-lookup.jsonl`, `audit/doc-writer.jsonl`.
- `dev/keys/dev.key` + `dev/keys/trusted.pub` — dev-ключ подписи (gitignored).
- `workspaces/doc-writer` — рабочая папка по умолчанию (если пользователь не выбрал свою).
- `tools/docx-export/dist/docx-export.exe` — локальная сборка конвертера (gitignored).

## 9. Рекомендуемые следующие шаги

Подробный backlog с критериями приёмки — §11. Краткий порядок:

1. ~~Скрипт сборки/подписи пакета~~ — сделано: `tools/package.ps1` (P1).
2. Инсталлятор и вендоринг opencode/npm/WebView2 для закрытого контура (P2) —
   сделано: бандл, офлайн-движок и dev-подпись; для поставки нужен сертификат УЦ.
   Установка и работа без Python и Node подтверждены более чем на 12 машинах в
   закрытом контуре (по сообщению владельца продукта, 2026-12-26).
3. Реестр версий и управляемый откат (P3) — сделано: `--history`, `--rollback`,
   `--check`, архив `versions/`, аудит отката.
4. ~~Идентичность агента и аудит вызовов LLM~~ — сделано (P4): токены, отзыв,
   маркировка вызовов, локальный аудит LLM; Observability по-прежнему отложена.
5. ~~Таймауты/лимиты пакетных инструментов и изоляция процессов~~ — сделано (P5):
   таймаут 60 с, лимит 64 КиБ на поток, kill дерева, очищенный env, причина в
   аудите. Полной OS-песочницы по-прежнему нет.
6. ~~Чистка мёртвой docs-подсистемы, `doc-lookup` и вкладки ручных MCP-вызовов~~ —
   сделано (P6): docs-модуль/команды/поле удалены, `doc-lookup` переведён на файлы,
   вкладка MCP скрывается без `http-mcp`.
7. ~~Standalone `eco-pack` для авторов мини-приложений~~ — сделано: `tools/pack`,
   сборка/подпись `tools/build-pack.ps1` (P8).
8. Ужесточение доверия (P9) — сделано: Machine-scope anchor, release игнорирует
   пользовательский anchor, `--trust` только с elevation, аудит установок.

## 10. Известные баги/шероховатости

- `stub-llm` оставлен в репозитории как тестовый инструмент; им легко случайно
  воспользоваться, если указать его endpoint в настройках. UI предупреждает бейджем
  «локальная заглушка».
- `--chat` переиспользует последнюю сессию приложения, поэтому повторные запуски
  дописывают историю в тот же чат.
- Часть текстов в БД движка и в старых сессиях — на английском/служебная (`chat`).
- Приложение показывает каталог приложений только когда ничего не открыто; это
  ожидаемое поведение, но легко принять за пропажу списка.
- Рабочая папка по умолчанию — `<home>\workspaces\<app_id>`; её можно сменить кнопкой
  «Выбрать» в шапке (нативный диалог), после чего приложение переоткрывается.
- `docx_export` работает только если в пакете есть `bin/docx-export.exe`; иначе
  инструмента нет в списке или вызов вернёт ошибку. Платформа сама ничего не конвертирует.
- `--install`/`tools/package.ps1` падают с `os error 32`, если запущено приложение или
  остался осиротевший движок opencode: он держит `apps/<app>/engine/data/opencode.db`.
  Скрипт в этом случае подсказывает закрыть приложение; при необходимости остановить
  процесс `opencode.exe` из `tools\oc` вручную.

### Найдено 2026-12-08 (чтение скилов вне манифеста)

> **Статус:** исправлено 2026-12-09. `engine::skill_texts`, `proxy::has_skills` и
> `proxy::skill_call` теперь читают только `skills/<name>/SKILL.md`, которые есть в
> `manifest.hashes`; всё непокрытое игнорируется, `platform_skill` не листает и не
> отдаёт такой файл. Тесты: `skills_keep_their_names_and_order`,
> `skills_are_exposed_and_loaded_by_name` (непокрытый `skills/evil`). Связано с
> `docs/CODE_REVIEW.md` п. 4.

- **Скилы читаются по каталогу, а не по подписанному манифесту.** `engine::skill_texts`
  (`src-tauri/src/engine.rs:1784`) и `proxy::has_skills`/`skill_call` обходят
  `skills/*/SKILL.md` и не сверяются с `manifest.hashes`. При установке покрытие
  проверяется: `verify_*_install` отклоняет непокрытый скил, заложенный в пакет.
  Но файл, добавленный в каталог установленного пакета **после** установки, этой
  проверкой не отлавливается: в local его ловит seal (`seal.rs:279-365`), а в
  corporate `registry::verify_for` уходит в `manifest::verify_package` без seal
  (`registry.rs:414`), поэтому добавленный `skills/evil/SKILL.md` попадёт в
  системный промпт/`platform_skill`, хотя подписью не покрыт. Это противоречит
  утверждению «системный промпт неизменяем».
- **Целевое исправление:** читать только скилы, для которых
  `skills/<name>/SKILL.md` есть в `manifest.hashes` (фильтр в `skill_texts` и в
  `proxy`); всё непокрытое игнорировать. Дополнительно (опционально) проверять
  seal и в corporate либо ставить пакеты в недоступный пользователю на запись
  каталог. Тесты: добавленный/непокрытый скил не попадает в промпт и не читается
  через `platform_skill`; corporate-проверка не зависит от seal после фильтрации.

### Найдено 2026-11-19 (WebView2 и осиротевший движок)

> **Статус 2026-11-19 (после ревью):** пункты ниже исправлены. `cargo test` —
> 118 passed, `node tools/ui-smoke/smoke.mjs` — ok. Дополнительно после ревью:
> «процесс жив» определяется только через `ProcessState::Missing` (+ проверка
> `GetExitCodeProcess`), а не по коду `taskkill`; остановка движка идёт через Job
> Object (`KILL_ON_JOB_CLOSE`), `taskkill /T` остался только для осиротевших
> движков; single-instance — кросс-сессионный lock-файл `<home>\.platform.lock`
> (GUI и CLI-режимы, поднимающие движок); preflight учитывает `fixedRuntime`;
> UI не отправляет turn в приложение, на которое переключились во время старта.
> По WebView2 per-machine уже задан в `tauri.conf.json:41`, битность наследуется
> от целевой архитектуры; режим `fixedRuntime` не включён, но preflight его не
> блокирует. Номера строк в описании ниже — на состояние до правок.

- **Гонка при снятии движка: `taskkill` по уже завершившемуся pid.**
  Разбор инцидента 2026-11-19: к моменту kill процесс уже завершился сам, и
  `taskkill /PID … /F` вернул «не удаётся найти процесс»; `kill_leftover` считает
  любой ненулевой код фатальным (`src-tauri/src/engine.rs:1415-1419`). В текущем
  коде это сообщение приходит из `kill_leftover` — он вызывается при **старте**
  движка (`engine.rs:1495`) и в CLI `--revoke`, а не из штатного `close_app`
  (там `Engine::drop` → `child.kill()`, `engine.rs:650-660`). Побочный эффект:
  в ветке ошибки `engine.pid` не удаляется, поэтому после переиспользования pid
  возможен ложный отказ «pid … is not the recorded engine process; refusing to
  kill it» (`engine.rs:1392-1398`) и блокировка следующего старта.
  Причина не видна в UI: stdout/stderr `taskkill` отброшены (`engine.rs:1404-1406`).
- **`kill_leftover` не убивает дерево процессов.** Используется `taskkill /PID <pid> /F`
  без `/T` (`src-tauri/src/engine.rs:1403`), в отличие от `proxy.rs:1097-1102`;
  дочерние процессы движка (MCP-прокси, процессы инструментов) могут пережить
  остановку движка. То же относится к `Child::kill()` в `ChildGuard`/`Engine::drop`
  (`engine.rs:637-660`).
- **Индикатор модели зависает на «запуск движка…».** `ensureChat` ставит текст до
  `invoke("chat_open")` (`src/app.js:2276`); при ошибке старта никто его не сбрасывает.
- **Одна и та же ошибка старта движка дублируется в чате.** `openApp` вызывает
  `ensureChat().catch(chatError)` (`src/app.js:755`), `dispatchTurn` снова вызывает
  `ensureChat` и тоже печатает `chatError` (`src/app.js:2514`) — на каждый неудачный
  старт добавляется новый красный баннер.
- **Ошибка снятия осиротевшего движка при старте проглатывается.** `lib.rs:41-43`
  вызывает `let _ = engine::kill_leftover(...)`: приложение стартует «успешно», а
  падает позже при открытии app'а, что маскирует причину.
- **Нет single-instance guard на home.** Два экземпляра платформы делят
  `apps/<app>/engine/engine.pid` и engine home; второй пытается убить движок первого.
  В инциденте 2026-11-19 не подтвердилось (живых `opencode.exe` не было), но
  смешение elevated/обычного запуска остаётся риском «Access denied» в `taskkill`.
- **У шелла нет fallback высоты (старый WebView2 < Chromium 108).** `.app` имеет
  только `height: 100dvh` (`src/styles.css:352-357`); если `dvh` не поддерживается,
  высота становится auto и грид растёт по контенту. Прокрутки при этом нет, потому
  что у `body` стоит `overflow: hidden` (`src/styles.css:319-321`): контент и окно
  уходят вниз за границу экрана, композер и история чата становятся недоступны —
  чатом нельзя пользоваться. `html, body { height: 100% }` не спасает: у `.app` нет
  `height: 100vh`/`100%`. Наблюдалось на старом WebView2; после установки
  актуального рантайма ушло. Исправление: `height: 100vh; height: 100dvh;` плюс
  проверить `min-height: 0`/`overflow` у grid-детей.
- **Отсутствие WebView2 показывается сырым диалогом загрузчика** («Could not find the
  WebView2 Runtime») без инструкции и без предварительной проверки. Установщик
  использует `offlineInstaller` (`src-tauri/tauri.conf.json:35-44`), но не контролирует
  per-user/per-machine и битность рантайма; варианта `fixedRuntime` для закрытого
  контура нет.
- **Движок пытается ставить npm-плагины в офлайн-контуре.** В `engine.stderr.log`
  office-writer: `background dependency install failed — registry.npmjs.org
  ENOTFOUND` для `@opencode-ai/plugin`. В генерируемом конфиге плагинов нет
  (`build_config`, `engine.rs:931-1014`), но opencode при старте всё равно лезет
  в npm; `OPENCODE_DISABLE_DEFAULT_PLUGINS=1` (`engine.rs:1535`) это не покрывает.
  Противоречит заявленному инварианту «движок не ходит в сеть» (`README.md:293-295`,
  `HANDOFF.md:536-538`): в закрытом контуре это шум в логе, попытка внешнего
  соединения и потенциально нерабочие функции плагинов. Нужно найти правильный
  флаг/конфиг для opencode 1.19.5 или завендорить пакет в engine home.

## 11. Backlog для следующего агента

### Контекст и инварианты

- Платформа Tauri v2, движок opencode sidecar; агент видит один MCP-сервер `platform`.
- Процесс разработки/тестов/подписи/тиражирования — `docs/APP_LIFECYCLE.md`;
  prod-подпись только у ИБ, у пользователя и разработчика prod-ключа быть не должно.
- Рабочая папка задаётся на приложение (`config.json` → `workspaces`), файловые
  инструменты не выходят за неё. Не возвращай файловый доступ без scope-проверки.
- `docx-export.exe` — часть подписанного пакета `dev-apps/doc-writer/bin`, а не
  платформы. Платформа не ищет конвертер по глобальным путям.
- UI документов и платформенный экспорт удалены вместе с `docs.rs` (P6); не возвращать
  их без явной задачи. `doc-lookup` теперь файловый пакет (`file_scopes: ["workspace"]`)
  и сохраняет выжимку в `findings.md`.
- Контур закрытый: нельзя рассчитывать на crates.io, npm и PyPI. Всё внешнее нужно
  вендорить; сборка конвертера офлайн — через wheelhouse.
- Перед изменениями: `cargo test --manifest-path src-tauri/Cargo.toml`, затем
  `cargo build`. Не коммитить `.data`, `dev/keys`, `.venv`, `dist`, `target`.
- E2E-проверка агента: `--chat-async doc-writer "создай note.md и сконвертируй в note.docx"`,
  затем проверить файлы в рабочей папке. Проверка escape: `read_file("../x")` должен
  вернуть `path must stay inside the workspace`.

### P1. Пайплайн пакета — сделано (2026-11-14)

- `tools/package.ps1`: сборка `docx-export.exe` → пересчёт `hashes` (prompt,
  `skills/**`, `tools[].bin`) → подпись `dev.key` → `--verify` → `--install`.
- Хеши считаются по фактическим файлам, новые файлы скилов добавляются сами;
  форматирование и порядок ключей манифеста сохраняются (минимальный diff).
- Проверено: полный прогон пересобрал exe, обновил хеш и `manifest.sig`, `--verify`
  вернул `ok: true`, установка прошла; повторный прогон без изменений не меняет
  манифест; подмена хеша в копии пакета исправляется прогоном.

### P2. Инсталлятор и вендоринг — сделано (2026-11-14, dev-подпись)

- `bundle.active: true`: NSIS `perMachine`, WebView2 `offlineInstaller`, ресурс
  `vendor/engine` → `engine/`, `vendor/pack` → `pack/` рядом с `eco-platform.exe`;
- `tools/vendor.ps1` собирает вендоренный движок (`opencode.exe`, `models.json`,
  `VERSION.txt`, `sha256.json`); `vendor/` gitignored. Версия и хеши источника
  закреплены в `tools/engine.lock.json` (npm-зависимость — точная `1.19.5`), поэтому
  повторный вендоринг воспроизводим; бинарь поставляется артефактом CI, не через git.
- Рантайм без сети и npm: флаги `OPENCODE_DISABLE_MODELS_FETCH`,
  `..._DEFAULT_PLUGINS`, `..._LSP_DOWNLOAD`, `OPENCODE_MODELS_PATH`. Провайдер
  `@ai-sdk/openai-compatible` встроен в бинарь opencode.
- Проверено: `--chat-async` с vendored бинарём и мёртвым прокси завершился успешно,
  внешних соединений 0, `node_modules`/`package.json` в профиле не создаются;
  MSI/NSIS собраны, MSI-раскладка содержит `engine\opencode.exe` и работает офлайн.
- Осталось: для поставки заменить self-signed сертификат на сертификат УЦ/ИБ
  (`-Thumbprint` или `signCommand` для HSM); для офлайн-сборки — кеши Tauri
  (NSIS/WiX/WebView2) или `fixedRuntime`; CI, SBOM, SAST/SCA. Установка на целевых
  машинах закрытого контура подтверждена 2026-12-26 (12+ машин без Python и Node,
  по сообщению владельца продукта), включая повторную установку поверх существующей с
  предварительным удалением и без; до замены сертификата сохраняется предупреждение
  о неизвестном издателе.

### P3. Реестр версий и откат — сделано (2026-11-14)

- Перед заменой установленной версии пакет копируется в
  `<home>/versions/<app>/<version>__<ts>` без `engine`/`sessions`; хранится до 5
  версий. `--history <app>` и поле `history` в `--list` показывают архив.
- Обычный `--install` по-прежнему отклоняет downgrade. Откат — только явный
  `--rollback <app> [version]` (или кнопка «↩ vX» в UI): архив проверяется
  fail-closed, текущая версия архивируется, событие пишется в
  `audit/<app>.jsonl` (`source: admin`, `action: rollback`, from/to).
- `--check <package>` показывает `new`/`update`/`same`/`downgrade` относительно
  установленной версии.
- Проверено вживую: 0.1.0 → 0.2.0 архивирует 0.1.0; повторная установка 0.1.0
  отклонена; `--rollback` вернул 0.1.0 и записал аудит; `--check` дал `same`.
- Матрица совместимости платформа × пакет пока не формализована.

### P4. Идентичность агента и аудит LLM — сделано (2026-11-14)

- `identity.rs`: токен на приложение/версию, TTL 12 ч (CLI может задать часы),
  в `identity/tokens.json` только sha256; атомарная запись под lock-файлом;
  повреждённый store — fail-closed. Выпуск/отзыв пишутся в аудит.
- Сырой токен не персистится: env движка → `{env:ECO_AGENT_TOKEN}` в provider
  headers и в environment MCP-сервера. На внешний LLM-gateway уходит только
  `X-Agent-Token-Id`, не сам токен.
- Шлюз проверяет токен при старте и на каждом вызове; remote MCP-вызовы
  маркируются `X-Agent-Id`/`X-User`/`X-Request-Id`/`X-Agent-Token-Id`.
- Аудит LLM: `action: llm` на каждый ход; текст сообщений не пишется.
  Observability-отправка отложена.
- CLI: `--tokens [app]`, `--issue-token <app> [ttl-hours]`,
  `--revoke <token-id|app-id>`, `--unrevoke <app-id>`. App-отзыв durable:
  перезапуск не выдаёт новый токен. Некорректный TTL и неизвестная цель дают
  ошибку.
- `engine.pid` — JSON с pid/image/created; kill только при совпадении процесса и
  успешном `taskkill`; `--revoke` не рапортует успех, если движок не остановлен.
- **Приёмка:** выполнена — отозванный токен отклоняется шлюзом, app-отзыв
  переживает перезапуск, аудит содержит app/version и операцию, raw-токен не
  попадает ни в конфиг, ни в аудит.
- Осталось: токен локальный, не от централизованной системы ключей; в целевой
  модели нужен выпуск/отзыв на стороне ИБ-контура.

### P5. Изоляция и лимиты — сделано (2026-11-14)

- `run_with_limits` в шлюзе: таймаут 60 с (`ECO_PACKAGE_TOOL_TIMEOUT_SECS`),
  лимит 64 КиБ на stdout/stderr с постоянным дренажом труб, kill дерева
  процессов (`taskkill /T /F`), понятная ошибка и `problem` в
  `audit/<app>.jsonl`.
- Пакетный exe запускается с `env_clear` (не видит `ECO_LLM_KEY`/`ECO_AGENT_TOKEN`),
  фиксированным cwd рабочей папки и `CREATE_NO_WINDOW`; `TEMP/TMP/SystemRoot`
  пробрасываются для PyInstaller.
- Проверено: `docx_export` конвертирует `p5-check.md` → `.docx` (аудит:
  `took_ms`, `problem:null`); unit-тест прерывает зависший процесс по 200 мс
  таймауту и захватывает вывод.
- **Приёмка:** выполнена — зависший/бесконечно пишущий exe прерывается,
  платформа не блокируется, причина видна в аудите.
- Осталось: нет OS-песочницы (job object/AppContainer), пакетный exe всё ещё с
  правами пользователя и доступом к ФС вне рабочей папки.

### P6. Чистка после смены курса — сделано (2026-11-14)

- Удалены `docs.rs`, все doc-команды Tauri, `DocStore`, `Session`/`state.sessions`,
  поле `docs` из манифеста и `InstalledApp`, создание документов в `open_app`.
  `cargo test` — 23 теста (минус 5 тестов docs).
- `doc-lookup` переведён на файловый сценарий: версия `0.1.1`,
  `file_scopes: ["workspace"]`, skill пишет `findings.md` через `write_file`,
  манифест пересчитан и подписан dev-ключом. Вживую: context7 → `findings.md`.
- Вкладка «MCP-инструменты» показывается только пакетам с `http-mcp`; у
  `doc-writer` она скрыта, у `doc-lookup` доступна.
- `dev-apps/doc-writer/bin/docx-export.exe` оставлен в git как dev-артефакт для
  воспроизводимого локального теста (13.4 МБ); для поставки exe собирается в CI
  и входит в подписанный пакет. LFS не вводим.

### P7. Мелочи — сделано (2026-11-14)

- При старте платформа прибирает осиротевшие `opencode.exe` по
  `apps/<app>/engine/engine.pid` (kill только при совпадении pid/образа/времени),
  до запуска UI и новых движков.
- Переключение приложения больше не закрывает движок: ход продолжается в фоне,
  а при возврате история и busy-статус подтягиваются из сессии. Возврат в каталог
  (`close_all_apps`) останавливает все движки; смена рабочей папки — только движок
  этого приложения.
- Старые чаты с заголовком по имени приложения/`chat`/`Диалог` переименовываются
  в фоне из первой строки первого сообщения при старте движка.
- `tools[].argv` задействован: аргументы пакетного exe задаются в манифесте с
  плейсхолдерами `{input}`/`{output}` (по умолчанию — `--input/--output`); при
  отсутствии плейсхолдеров вызов отклоняется. Схема пакетного инструмента всегда
  объявляет `input`/`output`.
- Добавлены `tools/e2e-docx.ps1` (реальный поток «файл → docx» через
  `--chat-async`, проверка PK-заголовка) и `tools/ui-smoke` (Playwright + встроенный
  browser-mock: каталог, allowlist-бейдж, запрет недоверенного пакета, рендер чата,
  переключение приложения).
- Проверено: e2e создал `note.md` → `note.docx` (37 КБ, real LLM); `npm test` в
  `tools/ui-smoke` — `ui smoke ok`; `cargo test` — 54 теста.

### P8. Standalone-утилита `eco-pack` — сделано (2026-11-14)

- Крейт `tools/pack` (бинарник `eco-pack`): `init` (шаблоны `minimal|files`),
  `validate`, `build` (пересчёт `hashes` + zip), `keygen`, `sign` (dev),
  `verify`, `trust`, `dev-install`. Офлайн, без внешних зависимостей; платформу и
  exe-инструменты не собирает, prod-ключей не содержит.
- `validate` проверяет схему, `app_id`, semver, пути/`..`, покрытие `hashes`,
  наличие `tools[].bin`, размеры и эвристики на секреты; `build` пересчитывает
  `hashes` по фактическим файлам и сохраняет форматирование манифеста.
- `dev-install` пересчитывает hashes, подписывает dev-ключом, кладёт anchor в
  указанный профиль и вызывает установленную платформу с `ECO_PLATFORM_DEV=1`;
  Machine-scope anchor prod-машины имеет приоритет и блокирует такой запуск.
- Сборка/подпись: `powershell -File tools\build-pack.ps1` → `vendor/pack/eco-pack.exe`
  (Authenticode dev-сертификатом, статус `Valid`).
- Проверено: init → validate (до build падает на непокрытых hashes) → build →
  validate ok → keygen/sign/verify → dev-install в отдельный профиль; пакет виден
  в `--list` как `trusted`, запись установки в аудите; `cargo test` — 10/10.
- Осталось: положить подписанный `eco-pack.exe` в доверенное хранилище и проверить
  на машине без Rust/Node/Python (сейчас проверено на dev-машине). Встроенный
  «Мастер пакета» (вкладка платформы) использует этот же exe; общее ядро `pack-core`
  и app-forge пока не выделены.

### P9. Ужесточение доверия — сделано (2026-11-14)

- Anchor в Machine-scope: `HKLM\SOFTWARE\EcoAIOps\TrustedPub` (hex ключа);
  пользовательский `<home>\trusted.pub` — только dev-fallback.
- Release-сборка игнорирует пользовательский anchor; `--trust` без elevation
  возвращает ошибку и ничего не пишет.
- dev-режим: debug-сборка или явный `ECO_PLATFORM_DEV=1`; `--anchor` показывает
  `source` (`machine`/`dev`), отпечаток, `elevated`, `dev_mode`; UI показывает
  источник anchor (dev — жёлтый бейдж).
- Аудит: `action: install` (`ok:true/false`, `reason: verification|downgrade|allowlist`)
  и `action: open` при отказе в проверке пакета или allowlist.

### P10. Подписанный allowlist/CRL и ротация ключей — сделано (2026-11-14)

- `allowlist.rs`: `%ProgramData%\EcoAIOps\allowlist.json` + `allowlist.sig`
  (Machine scope, доставка GPO/Intune/SCCM; путь ProgramData читается из HKLM, а не
  из пользовательской env); dev-fallback `<home>\allowlist.json`, а
  `ECO_ALLOWLIST_PATH` работает только в debug-сборке и не перекрывает machine.
- Формат: `schema_version:1`, `apps:[{app_id, versions[]}]` (пустой список — любая
  версия), `revoked:[app_id]`, `issued_at`/`expires_at`. Документ подписывается
  Ed25519-ключом ИБ; `allowlist.sig` может содержать несколько подписей (по строке),
  чтобы ротация ключей не блокировала тиражирование.
- Enforcement: одна загрузка/проверка (`AllowlistGuard`) на установку, запуск
  (`verified_manifest`), откат и `list()`; нет файла — ограничения нет;
  битый/просроченный/неподписанный/частично доставленный документ — fail-closed.
  Отказы: `reason: allowlist` в `audit/<app>.jsonl`, включая rollback.
- CLI: `--allowlist` (статус/source/fingerprint), `--allowlist-verify <file>`,
  `--allowlist-check <app> [version]`; `--check` показывает `allowlist_ok`.
  Отзыв (`--revoke`) не зависит от allowlist: использует установленный пакет.
- Ротация anchor: `TrustedPub`/`trusted.pub` хранят до 4 ключей; `--trust` добавляет
  (`added`), `--untrust <fingerprint|pub|all> [--force]` убирает (без `--force`
  последний ключ не удаляется), `--anchor` выдаёт `anchors[]`/`fingerprints[]`.
  Значение HKLM пишется в legacy-совместимом ANSI-hex (старые сборки читают),
  читатель принимает ANSI/UTF-16/REG_MULTI_SZ; усечения набора больше нет.
- Проверено вживую в отдельном профиле: 2 anchor, подпись пакета и allowlist вторым
  ключом, версия/revoked/подмена документа, отказ установки и запуска, `--untrust`.
- После ревью добавлены регрессионные тесты: `incomplete` allowlist, запрет
  удаления последнего anchor, отказ >4 ключей, аудит отказа rollback.
- Попутно исправлено: `dev-apps/doc-writer/manifest.sig` был рассинхронизирован после
  P6 (поле `docs` удалили без переподписи); переподписан dev-ключом, `signer verify`
  для `doc-writer` и `doc-lookup` проходит.
- Осталось: доставка allowlist по GPO/HTTPS и его аудит на стороне ИБ; подпись
  allowlist сейчас через `tools/signer sign <file> --key ... --out allowlist.sig`.

### P11. Артефакты, NDJSON-дампы и grep — сделано (2026-11-14)

- `artifacts.rs`: `append_dump` (NDJSON, лимит `session_quota_bytes`, отказ не
  ломает tool-вызов), `list_dumps`, `grep` (case-insensitive, лимит 100/500,
  фильтр по сессии); квоты/TTL/sweep переиспользуются.
- Движок при старте открывает артефакт-сессию (`ArtifactGuard` закрывает маркер
  при ошибке старта, `Drop` — при остановке) и передаёт её путь шлюзу.
- Шлюз (`--mcp-proxy <app> <workspace> <artifact-dir>`) пишет результат в
  `dumps.ndjson`, если он ≥ 8 КиБ или усечён; квота сессии не влияет на ответ
  модели и аудит.
- CLI: `--artifacts <app>`, `--grep-artifacts <app> <query> [session]`;
  Tauri-команды `artifact_dumps`, `artifact_grep`, `export_artifacts`,
  `artifacts_usage`/`cleanup_artifacts`. В настройках — панель «Артефакты сессий»:
  выбор приложения и сессии, использование, поиск по дампам с подсветкой номера
  строки, экспорт выбранной сессии или всех дампов в выбранную папку
  (`<session>-dumps.ndjson`), очистка с отчётом.
- `artifacts::export` копирует дампы в выбранную папку и отклоняет имя сессии с
  разделителями/`..` (read-only по отношению к профилю); unit-тест покрывает
  копирование, экспорт всех сессий и отказ на плохом имени.
- UI-smoke (`tools/ui-smoke`) проверяет панель: 2 mock-дампа, поиск и рендер
  совпадений.
- Осталось: подсветка самого совпадения в строке и потоковая выгрузка очень
  больших дампов (сейчас файл копируется целиком).

### P12. Кэш вложений вне пломбы — сделано (2026-11-20)

- Симптом: после первого отправленного изображения приложение падало с
  `package content changed since install: added attachments/<sha256>.json` и
  больше не открывалось. Причина: `chat_send` кладёт кэш картинок в
  `apps/<app_id>/attachments`, а local-пломба (`seal.rs`) считала sha256 всех
  файлов пакета и исключала только `engine/`, `sessions/`, `tmp/`.
- `seal.rs`/`registry.rs`: `attachments` добавлен в runtime-исключения, поэтому
  кэш не входит в пломбу, не копируется в архив версий и теперь переживает
  install/rollback (`park_runtime`/`recover_runtime`).
- `seal::verify` игнорирует `attachments/*` и в самом файле пломбы: профили,
  где пломба успела записать кэш, чинятся без переустановки пакета.
- Регрессионные тесты: `seal_ignores_runtime_state`,
  `seal_written_with_cached_attachments_still_verifies`,
  `attachment_cache_is_runtime_state_and_survives_updates` (всего 120 тестов).

### P13. WebView2 вне установщика — сделано (2026-11-20)

- Установщик раздулся до 426 МиБ, потому что `offlineInstaller` вшивал полный
  офлайн-пакет WebView2 (в 0.4.3 — 294 МБ, прирост +75 МБ против 0.4.2 только
  из-за обновления пакета Microsoft).
- `tauri.conf.json`: `webviewInstallMode` переключён на `skip`. WebView2
  раскатывается один раз отдельным Evergreen Standalone Installer x64
  (per-machine, GPO/Intune/SCCM), дальше обновляется Edge Update.
- Размер NSIS-установщика: 148 912 608 байт (~142 МиБ) вместо 446 889 656.
- Требование к машине — WebView2 с Chromium 108+; preflight
  (`support.rs`) по-прежнему показывает понятную ошибку, если рантайма нет.
- Обновлены README, HANDOFF, `docs/APP_LIFECYCLE.md`,
  `docs/CORPORATE_DEPLOYMENT.md`, `docs/ROADMAP_CURRENT.md`.

### P14. UA приложения и мини-аппа в LLM-запросах — сделано (2026-12-01)

- Проблема: на стороне LLM-шлюза приложение не идентифицируется — в `user_agent`
  видно только `opencode/1.19.5 ai-sdk/provider-utils/4.0.23 runtime/bun/1.4.4`,
  а `X-Agent-Id`/`X-Agent-Version`/`X-User` шлюз в своей таблице не показывает.
- Формат согласован (2026-11-28): `ECO-AIOps/<platform_version> <app_id>/<app_version>` —
  два product-токена через пробел (валидно по RFC 9110). Мини-апп указывается
  парой `app_id`/`app_version` из его манифеста; суффиксы `ai-sdk/provider-utils`
  и `runtime/bun` остаются как есть.
- Как: в `build_config` (`src-tauri/src/engine.rs:1452`) в объект `headers` рядом
  с `X-Agent-*` добавить
  `"User-Agent": format!("ECO-AIOps/{} {}/{}", env!("CARGO_PKG_VERSION"), app.app_id, app.version)`.
  Версия платформы — только `env!("CARGO_PKG_VERSION")` (в `build_config` `app` —
  это `manifest::Manifest` мини-аппа, его `app.version` версией платформы не является).
  Важно: только `provider.<id>.options.headers` недостаточно. opencode на каждый
  запрос сам ставит `User-Agent: opencode/<ver>` и он перекрывает provider-level;
  итог — `opencode/<ver> ai-sdk/provider-utils/<v> runtime/bun/<v>` (так и было на
  стенде). Наши заголовки должны лежать в `provider.<id>.models.<model>.headers`:
  opencode мержит model-level headers уже после своего `User-Agent`, поэтому наш
  UA выигрывает, а `@ai-sdk/provider-utils` дописывает свои суффиксы.
- Ожидаемо для платформы 0.9.1 и пакета `file-notes` 0.1.0:
  `ECO-AIOps/0.9.1 file-notes/0.1.0 ai-sdk/provider-utils/4.0.23 runtime/bun/1.4.4`.
  Хвост `ai-sdk/provider-utils/... runtime/bun/...` задаётся сборкой opencode 1.19.5
  и меняется только при апгрейде движка (`tools/engine.lock.json`).
- Почему пробел, а не `/miniapp/`: строка вида
  `ECO-AIOps/0.9.1/miniapp/file-notes/0.1.0` кладёт слэши внутрь version, а это не
  token-символы — часть парсеров её отклонит. Валидная альтернатива при желании
  шлюза — comment: `ECO-AIOps/0.9.1 (file-notes/0.1.0)`.
- UA не является подписью: `app_id`/`version` — честный отчёт платформы, локально
  проверившей подпись пакета, но любой клиент может прислать произвольные
  значения. Это разметка для аудита/аналитики, не аутентификация мини-аппа.
  Не класть в UA `X-User`, рабочую папку и пути: UA утекает в логи и ограничен
  по длине.
- Требования: версии не хардкодить; проверить, что шлюз не срезает кастомный UA;
  unit-тест на `build_config` (UA содержит `ECO-AIOps/<platform_version>` и
  `<app_id>/<app_version>`) и e2e-запрос с проверкой `user_agent` в логах шлюза.
- Сделано: `user_agent()` в `engine.rs` собирает строку из
  `env!("CARGO_PKG_VERSION")`, `app.app_id` и `app.version`; заголовки продублированы
  в `provider.<id>.options.headers` и в `provider.<id>.models.<model>.headers`
  (`build_config`). Проверено на движке 1.19.5 локальным эхо-сервером: provider-only
  даёт `opencode/1.19.5 ...`, model-level — ожидаемый `ECO-AIOps/<ver> <app>/<ver> ...`.
  Unit-тест `provider_headers_carry_platform_and_app_user_agent` проверяет оба места.
- Осталось для эксплуатации: e2e-проверка, что шлюз не срезает UA и корректно
  парсит `<app_id>/<app_version>` (вне кода платформы).

### P15. Память фактов — сделано (2026-11-27)

- Платформенные инструменты `memory_save/search/recent/forget` резервируются gateway
  (в манифесте приложения их нет) и включаются per-app через `config.memory_apps`;
  по умолчанию выключено.
- Скоуп — `app_id` + digest рабочей папки, параметров scope у модели нет. Хранение:
  `<home>/memory/<app_id>/<sha>.jsonl` вне пакета (пломба не ломается), JSONL + lock;
  дедуп по нормализованному тексту, лимит 1000 фактов, текст ≤2000 символов,
  keywords ≤12, поиск keyword + recency без эмбеддингов, fail-open.
- UI: панель «Память агента» в настройках приложения — тумблер, статус (папка/факты/
  размер), поиск, список с пагинацией по 50 и «Показать ещё», удаление факта,
  «Очистить всё» с подтверждением. Список виден и при выключенной памяти; тумблер
  скрывает только инструменты.
- Тумблер: при простое движок перезапускается сразу; во время хода — после завершения
  (`AppState.pending_restart`), `ctx.chat` инвалидируется. Промпт платформы и
  permissions обновляются по флагу.
- Саммари диалогов не пишутся, кнопки в чате нет. Dify-MCP — по-прежнему опциональный
  вариант на будущее.
- Проверено: `cargo test` — 147 тестов (`memory_is_scoped_deduplicated_and_paginated`,
  `memory_tools_are_optional_platform_tools`), `node tools/ui-smoke/smoke.mjs` — ok.

### P16. Мигающее окно `eco-pack` при старте — сделано (2026-11-27)

- Причина: `init()` всегда вызывал `refreshPackTool(true)` (`src/app.js`) →
  `pack_tool_info` → `tool_info()` (`pack.rs`), а тот запускал `eco-pack.exe --version`.
  `eco-pack` — консольный бинарь, и `pack.rs` не ставил `CREATE_NO_WINDOW`; то же окно
  мигало на действиях мастера пакета через `run()`.
- Сделано: `pack_command()` в `pack.rs` ставит `creation_flags(0x0800_0000)` для обоих
  спавнов; `refreshPackTool(true)` убран из `init()`. Проверка `eco-pack` теперь ленивая:
  при первом открытии вкладки «Разработка» (обработчик вкладки уже вызывает её).
- Проверено: `cargo test` — 144 теста, `node --check src/app.js` — ok; запуск приложения
  больше не создаёт процесс `eco-pack` на старте.

### P17. Устойчивость LLM (retry/backoff) — сделано (2026-11-27)

- `engine.rs`: `prompt_with_retry` + `RetryPolicy` — до 3 повторов с задержками
  3/10/30 с (или `Retry-After` из ответа, 250 мс–60 с). Ретраятся
  408/425/429/500/502/503/504/529 и транспортные таймауты/обрывы; прочие 4xx,
  неверный ключ, неизвестная модель, переполнение контекста и биллинг — сразу ошибка.
- Перед повтором проверяется `tool_calls_after`: ход, где уже был tool-вызов, не
  повторяется. Неудачное user-сообщение откатывается через `revert` (как ручной
  regenerate), чтобы промпт не задвоился; если историю/откат прочитать нельзя —
  повтора нет (fail-safe).
- Важно: движок отдаёт `200 OK` даже при ошибке модели, ошибка лежит в
  `info.error`. `engine_turn_error` превращает её в `engine HTTP <code>: …` с
  `statusCode`/`retry-after`, иначе платформенный retry не срабатывал бы вовсе.
- UI: событие `chat://retry` → тост «повторяю n/m через X с» (`src/app.js`).
  Аудит: `action: llm_retry` (`attempt`, `max_attempts`, `delay_ms`, `reason`).
  Автопереключения моделей нет — как договорились, модель меняется вручную.
- Проверено: `cargo test` — 139 тестов, включая интеграционные на фейковом движке
  `transient_failures_are_retried_and_failed_turns_reverted` (200 OK с `info.error`),
  `a_turn_that_ran_a_tool_is_not_retried`, `retry_delay_classifies_transient_and_fatal_errors`.
- Живой прогон с реальным opencode 1.19.5 и stub (6×429): движок сам ретраит 6 раз
  (~5,7 с), затем платформа делает один retry (1 с по `Retry-After`) и ход
  завершается успешно; в истории одно user-сообщение, в аудите — `llm_retry`.
- Ручная проверка: `tools/stub-llm` умеет инжектить сбои:
  `$env:STUB_FAILS="2"; $env:STUB_FAIL_STATUS="429"; node tools/stub-llm/server.js`,
  endpoint `http://127.0.0.1:4098/v1` в настройках, отправить сообщение. Ожидаемо:
  тосты о повторе, затем ответ; в истории одно user-сообщение; в `audit/<app>.jsonl`
  есть `llm_retry`. opencode сам ретраит часть ошибок — чтобы увидеть именно
  платформенный ретрай, увеличьте `STUB_FAILS` (например, до 6).

### P18. Вложения → `<workspace>/inbox` — сделано (2026-11-27)

- `engine.rs`: все вложения (paste/upload; image, text, PDF/docx/xlsx/pptx/odt/ods/odp)
  копируются в `<workspace>/inbox` при отправке хода. Имя content-addressed:
  `<stem>-<sha8>.<ext>` (сантайз, без `..`/разделителей, reserved-имена Windows);
  одинаковые байты переиспользуют один файл.
- Модель получает путь в хвосте `[inbox: inbox/a.png, …]`; `parse_history` вырезает
  эту строку, поэтому в чате её не видно. UI: чипы вложений; для документов —
  text-part `[attachment: name]`, тело не отправляется.
- Vision и inline-текст сохранены как раньше; документы читаются инструментами:
  `platform_read_file` извлекает текст из `.docx` и отдаёт `.xlsx` постранично
  (`sheet`, `offset`, `limit`; `next_offset`/`eof`). `.xls` не поддержан; PDF пока
  только сохраняется.
- Лимиты: image 4 МиБ, text 256 КиБ, документ 25 МиБ, 50 МиБ на ход; magic-check для
  image/PDF/ZIP; `application/octet-stream` определяется по расширению.
- Fail-open: read-only workspace не ломает ход — вложения остаются inline/в кэше,
  ошибка пишется в `eprintln` и аудит (`attachment_inbox`, `ok:false`).
- Аудит успеха: `attachment_inbox` с именем, относительным путём и размером.
- UI: `accept` и лимиты расширены на PDF/docx/xlsx/pptx/odt/ods/odp.
- Проверено: `cargo test` — 144 теста (включая `documents_are_accepted_without_vision_and_staged_in_inbox`,
  `document_type_falls_back_to_extension_and_checks_magic`, `read_file_extracts_docx_text`,
  `read_file_pages_xlsx_rows_and_sheets`, `read_file_pages_a_1500_row_sheet`),
  `node tools/ui-smoke/smoke.mjs` — ok.

### P19. Постраничное чтение `.xlsx` на платформе — сделано (2026-11-27)

- `platform_read_file` для `.xlsx` принимает `sheet`, `offset` (0-based строка данных,
  заголовок не считается), `limit` (1…500, по умолчанию 200) и возвращает
  `next_offset` / `eof` / `total_rows` / `total_cols`; заголовок повторяется на каждой
  странице, строки идут TSV с номером строки Excel.
- Парсинг в платформе (`proxy.rs`): `workbook.xml` + rels, `sharedStrings.xml`,
  worksheet XML; формулы берутся как кэшированные значения, даты остаются серийными
  числами (форматы ячеек не разворачиваются). Колонок не больше 100, ячейка до 4000
  символов, лист до 100 000 строк, XML-энтри до 16 МиБ.
- Вывод ограничен `MAX_READ_BYTES` (256 КиБ): если страница не влезла, `truncated` +
  корректный `next_offset`, чтобы модель продолжила без пропусков.
- Платформенный промпт обновлён: `.xlsx` читается постранично, дочитывать пока `eof`
  не станет true. MCP-описание `read_file` тоже перечисляет `sheet/offset/limit`.
- Проверено: `cargo test` — 144 теста, включая страницы/листы и лист на 1500 строк;
  старый `.xls` даёт явную ошибку с советом сохранить в `.xlsx`/`.csv`.

### P20. Продление capability-токена — сделано (2026-11-27)

- TTL 12 ч (`identity::DEFAULT_TTL_SECS`) выдаётся один раз при старте движка; после
  истечения tool-вызовы падали до перезапуска приложения.
- `identity::renew_if_expired`: если токен истёк и не отозван (и приложение не revoked),
  выпускается новый на 12 ч; отозванный токен/приложение по-прежнему fail-closed.
- Gateway обновляет identity на каждом tool-вызове и пишет аудит `token_renew`
  (`previous_token_id`, новый `token_id`, `expires_at`), затем валидирует новый токен.
- Проверено: `identity::expired_but_unrevoked_token_is_renewed` (renew; revoked не
  продлевается), всего 147 тестов.

### С чего начать

1. Прочитать §1–§8, запустить приложение по §2.
2. Проверить `--list`, `--verify dev-apps/doc-writer`, `--chat-async doc-writer ...`.
3. Пересобрать пакет через `powershell -File tools\package.ps1` (P1 сделано).
4. Собрать дистрибутив: `powershell -File tools\vendor.ps1`, затем
   `powershell -File tools\build-installer.ps1 -Trust` (P2 сделано с dev-подписью;
   для поставки — сертификат УЦ, см. §6 и §7).
5. Доверие: `eco-platform.exe --anchor`; для prod — установить anchor из-под
   администратора (HKLM), для dev — debug-сборка или `ECO_PLATFORM_DEV=1`.
   Ротация: `--trust <new.pub>` → обновить парк → `--untrust <old-fingerprint>`.
   Allowlist: подписать `dev/allowlist.example.json` (`tools/signer sign ... --out
   allowlist.sig`) и положить в `%ProgramData%\EcoAIOps\`; проверить `--allowlist`.
6. Для разработки мини-приложений внешними авторами: `tools\build-pack.ps1` →
   `vendor/pack/eco-pack.exe` (P8 сделано); проверить на машине без Rust/Node/Python.
7. P7 и P11 сделаны. Актуальный список функциональных пробелов — §6 (профили
   моделей, квоты/`max_steps`, аудит-viewer, виртуализация чата и т.д.); матрица
   совместимости платформа × пакет и OS-песочница — только часть списка.
   Платформенный Python-рантайм снят: авторы собирают exe сами, часть библиотек на Rust.
   P2/P10-эксплуатация (сертификат УЦ, GPO/HTTPS) отложены как нереализуемые в
   текущем контуре.
8. Проверить идентичность: `--issue-token doc-writer 1` → `--tokens` →
   `--revoke <token_id>`; для app-отзыва: `--revoke doc-writer` →
   `--issue-token doc-writer` (должен отказать) → `--unrevoke doc-writer`;
   в `audit/doc-writer.jsonl` должны быть `token_issue`, `token_revoke`,
   `app_revoke`, `action: llm` и `action: tool`.
