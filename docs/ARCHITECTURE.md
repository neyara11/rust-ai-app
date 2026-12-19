# Архитектура ECO AIOps

**Статус:** as-built на 2026-12-08. Описывает текущую реализацию и явно помечает
целевые/нереализованные части. Источники: код `src-tauri/`, `src/`, `tools/`, а также
`README.md`, `PLAN.md`, `HANDOFF.md`, `docs/CORPORATE_DEPLOYMENT.md`,
`docs/LOCAL_AND_CORPORATE.md`.

## 1. Назначение и контекст

ECO AIOps — локальная платформа мини-приложений (ИИ-ассистентов) для Windows.
Пользователь устанавливает подписанные пакеты; каждое приложение — это отдельный
«ИИ-агент» со своим системным промптом, скилами, инструментами, рабочей папкой,
историей и правами.

Ключевые решения:

- **Пакет = агент.** Поведение и права задаются подписанным манифестом, а не
  пользовательскими настройками.
- **Один движок на приложение.** `opencode` запускается по требованию, живёт в
  Job Object и снимается вместе с платформой.
- **Все вызовы инструментов — через шлюз.** Движок не общается с пакетными exe,
  MCP и файлами напрямую; шлюз применяет права, подтверждения, лимиты и аудит.
- **LLM — только через gateway.** Движок ходит в OpenAI-совместимый LLM-gateway;
  ключ модели хранится в DPAPI и передаётся движку, но не пакетному коду.
- **Пользователь не расширяет права пакета.** Изменение набора tools/MCP/секретов
  требует новой подписанной версии.

## 2. Компонентная схема

```mermaid
flowchart TB
  subgraph Shell["Tauri shell (Rust) + WebView2"]
    UI["UI: каталог, чат, настройки, мастер пакета"]
    Reg["Реестр пакетов<br/>установка, версии, откат, allowlist, policy"]
    Broker["Подтверждения<br/>permissions / grants"]
    Proxy["Tool gateway<br/>eco-aiops --mcp-proxy app workspace"]
    Id["Идентичность агента<br/>capability-токен"]
    Sec["Секреты<br/>DPAPI, per-user"]
    Aud["Аудит<br/>audit/app.jsonl"]
    Art["Артефакты и дампы<br/>sessions, dumps.ndjson"]
    Mem["Память фактов<br/>scope: app + workspace"]
  end

  Engine["opencode sidecar<br/>один на приложение"]
  LLM["LLM gateway<br/>OpenAI-compatible"]
  Pkg["Пакетные exe<br/>bin/*.exe"]
  MCP["MCP-серверы<br/>MCP-Hub"]
  WS["Рабочая папка"]

  UI --> Reg
  Reg --> Engine
  Engine -->|stdio MCP| Proxy
  Engine -->|HTTP + SSE| LLM
  Proxy --> Pkg
  Proxy --> MCP
  Proxy --> WS
  Proxy --> Mem
  Proxy --> Art
  Proxy --> Aud
  Proxy --> Broker
  Proxy --> Id
  Proxy --> Sec
```

## 3. Компоненты

| Компонент | Ответственность | Основные файлы |
|---|---|---|
| Tauri shell / backend | команды UI, запуск движка, конфиг, аудит, работа с профилем | `src-tauri/src/lib.rs`, `commands.rs`, `config.rs` |
| UI | каталог, чат, настройки, инструменты, мастер пакета, подтверждения | `src/app.js`, `src/styles.css`, `design-next/` |
| Реестр пакетов | установка/обновление/откат, проверка подписи, версии, allowlist, режим | `registry.rs`, `manifest.rs`, `allowlist.rs`, `seal.rs` |
| Движок | оркестрация хода, вызовы LLM, вызовы tools через MCP | `engine.rs`, sidecar `opencode.exe` |
| Tool gateway | маршрутизация `files`/`memory`/`skills`/`artifacts`/`calculator`/`package`/`remote MCP`, проверки прав и токена, лимиты, дампы | `proxy.rs` |
| Права и подтверждения | карта tools и потоков, режимы `allow/ask/deny`, гранты | `permissions.rs`, UI-брокер |
| Идентичность | выпуск/продление/отзыв capability-токена, `token_id` | `identity.rs` |
| Секреты | DPAPI-хранилище, per-app неймспейс, запрет зарезервированных имён | `secrets.rs` |
| Аудит | JSONL-события `user`/`agent`/`tool`/`llm`/`token` с ротацией | `commands.rs`, `audit/` |
| Артефакты | крупный вывод tools, дампы сессий, read-only инструменты | `artifacts.rs` |
| Память | факты в скоупе «приложение + рабочая папка» | `memory.rs` |
| Калькулятор | безопасный разбор и вычисление выражений модели без побочных эффектов | `calculator.rs` |
| Поиск по workspace | ограниченный поиск по текстовым файлам в процессе, без внешнего ripgrep | `workspace_search.rs` |
| Структурированное чтение | JSON Pointer и постраничный CSV без загрузки файла целиком в ответ | `structured.rs` |
| Пакетирование | `eco-pack build/validate/sign`, импорт, проверка манифеста | `pack.rs`, `tools/pack/` |
| CLI | `--install`, `--verify`, `--revoke`, `--mcp-proxy`, диагностика | `src-tauri/src/main.rs` |

## 4. Границы доверия и режимы

| Зона | Расположение | Кто пишет | Доверие |
|---|---|---|---|
| Установленные пакеты | профиль пользователя (local) / Program Files (corporate) | установщик | подпись; в local — seal |
| Пользовательский конфиг | `%LOCALAPPDATA%\<Продукт>\config.json` | пользователь | не влияет на подпись пакета |
| Секреты | DPAPI | платформа | только процесс платформы |
| Состояние приложения | `apps\<app_id>\{engine,sessions,tmp,attachments}` | движок, платформа | runtime-каталоги вне seal |
| Рабочая папка | выбирается пользователем | агент через tools | ограничена `file_scopes` |
| LLM gateway | сеть/контур | внешний сервис | аутентификация, allowlist моделей |
| MCP-серверы | сеть/MCP-Hub | внешний сервис | токен + identity-заголовки |

Режимы:

| Свойство | local | corporate |
|---|---|---|
| Подпись пакета | не обязательна | обязательна (Ed25519, trust anchor) |
| Неизменность | seal по всем файлам, проверка при запуске | подпись + хэши манифеста |
| Allowlist/CRL | опционально | обязательны |
| Policy | локальная | подписанная machine policy |
| Режим установки | определяется профилем | пиннинг через ProgramData/HKLM |
| MCP | любые endpoint'ы | только разрешённые (MCP-Hub, маски хостов) |

## 5. Контракт пакета

```
package.zip
  manifest.json          # схема, app_id, версия, prompt, tools, connections, capabilities
  manifest.sig           # Ed25519, detached
  prompt/system.md       # системный промпт агента
  skills/<name>/SKILL.md # скилы (playbooks)
  bin/*.exe              # объявленные инструменты
  icon.svg               # опционально
```

Ключевые поля манифеста:

- `profile.system_prompt` — путь к промпту;
- `tools[]` — `tool`, `bin`, `io`, `argv`, `stream`, `secrets`;
- `connections[]` — `http-mcp` подключения;
- `capabilities.file_scopes` — доступ к рабочей папке;
- `capabilities.external_writes` — id MCP-подключений с правом записи;
- `hashes` — SHA-256 файлов.

Проверки:

- при установке требуется покрытие `hashes` для промпта, всех скилов, tool-бинарников
  и иконки;
- corporate: подпись + allowlist + запрет downgrade; local: seal по всем файлам;
- runtime-каталоги `engine/`, `sessions/`, `tmp/`, `attachments/` в seal не входят.

## 6. Потоки

### 6.1. Старт приложения

1. Реестр проверяет пакет (подпись/allowlist/seal) и открывает приложение.
2. Платформа собирает конфиг движка: модель, endpoint, системный промпт (пакетный
   промпт + скилы + описание платформенных tools).
3. Выпускается capability-токен (привязан к `app_id` и версии).
4. Запускается `opencode` (HTTP на localhost), помещается в Job Object.
5. Движок поднимает tool gateway через stdio MCP (`--mcp-proxy`).
6. UI открывает чат и историю сессии.

### 6.2. Ход чата и вызов инструмента

```mermaid
sequenceDiagram
  participant UI
  participant Engine as opencode
  participant Proxy as Tool gateway
  participant Broker as Подтверждения
  participant Tool as Package exe / MCP
  participant Aud as Audit

  UI->>Engine: сообщение пользователя (HTTP)
  Engine->>Engine: LLM-запрос через gateway
  Engine->>Proxy: tools/call (stdio MCP)
  Proxy->>Proxy: токен, allowlist, поток, путь, лимиты
  alt write / exec
    Proxy->>Broker: запрос подтверждения
    Broker-->>UI: диалог
    UI-->>Broker: разрешить / запретить
  end
  Proxy->>Tool: вызов (env_clear, cwd=workspace)
  Tool-->>Proxy: результат
  Proxy->>Aud: событие tool (метаданные)
  Proxy-->>Engine: результат (cap / спул в артефакты)
  Engine-->>UI: SSE-события хода
```

Особенности:

- пакетный exe получает очищенное окружение, `cwd = workspace`, только объявленные
  секреты; LLM-ключ и agent-токен ему не передаются;
- крупный вывод не теряется: спулится в `sessions/<id>/tool-output`, доступен через
  `platform_artifact_*`;
- в MCP добавляются `X-Agent-Id`, `X-Agent-Version`, `X-Agent-Token-Id`, `X-User`,
  `X-Request-Id`;
- к каждому исходящему запросу модели добавляется актуальная метка
  `[platform-time: <ISO-8601 со смещением>, <день недели>]`; это контекст запроса,
  а не отдельный инструмент;
- read-инструменты (включая всегда доступный `platform_calculate`) доступны без
  подтверждения, write/exec — по политике `ask`.

### 6.3. Установка и откат

1. Пакет распаковывается в staging (zip-slip и лимиты).
2. Проверка манифеста, хэшей, покрытия, подписи, allowlist, downgrade.
3. Runtime-каталоги текущей версии паркуются.
4. Каталог заменяется атомарно, runtime возвращается.
5. В local пишется seal; в аудит — событие `install`.
6. Откат использует те же проверки и сохраняет историю/артефакты.

## 7. Хранилище профиля

```
<home>/
  config.json                 # настройки, endpoint, модель, workspace
  trusted.pub                 # trust anchor
  allowlist.json / allowlist.sig   # allowlist; corporate — из ProgramData
  seals/<app_id>.json         # local seal
  apps/<app_id>/
    manifest.json, prompt/, skills/, bin/, icon.svg
    engine/                   # runtime: конфиг движка, pid, stderr
    sessions/                 # история, dumps.ndjson, tool-output
    tmp/, attachments/        # runtime-кэш
  audit/<app_id>.jsonl        # локальный аудит с ротацией
  versions/<app_id>/...       # предыдущие версии для отката
```

## 8. Безопасность: что обеспечивается архитектурой

- **Capability-модель.** Агент видит только объявленные tools/MCP; права задаются
  манифестом, расширение требует переподписи.
- **Единая точка контроля.** Все вызовы tools идут через proxy: токен, allowlist,
  поток, пути, лимиты, аудит, подтверждение.
- **Разделение секретов.** LLM-ключ — только у движка; токены MCP — только у proxy;
  пакетный код получает лишь объявленные секреты.
- **Отсутствие исполнения кода моделью.** Нет shell/интерпретатора; только
  подписанные exe с фиксированным `argv`.
- **Подтверждение критичных операций.** Write/exec — `ask`, гранты отзываются.
- **Аудит без аутентификационных данных.** Пишется `token_id`, не сам токен.

Ограничения и известные дефекты (важно для ИБ):

- **Нет OS-песочницы.** Пакетные exe работают с правами пользователя; принят
  risk-accept, capability-изоляция используется как альтернатива (см.
  `docs/AI_AGENT_REQUIREMENTS_RESPONSE.md`, п. 3.a).
- **Скилы фильтруются по манифесту.** Читаются только
  `skills/<name>/SKILL.md`, покрытые `manifest.hashes`; добавленный после установки
  файл игнорируется (исправлено 2026-12-09, `HANDOFF.md` §10). `platform_skill`
  отдаёт `SKILL.md` страницами по 40 КиБ с `next_offset`/`eof`, чтобы текст не
  обрезался лимитом вывода движка.
- **Нет hook-API** (`before_tool_call` и т.п.); есть только точка контроля proxy.
- **Аудит — метаданные**, без request/response LLM и аргументов tools; экспорта в
  Observability нет.
- **Нет CI/SAST/SCA/SBOM-гейтов.**
- **Нет мгновенного kill switch**; отзыв токена действует на следующем вызове, отзыв
  allowlist — при следующем запуске.
- **Централизованная доставка policy/конфигов** спроектирована, но не реализована.
- **Corporate не проверяет seal**; целостность — по подписи и хэшам манифеста.

## 9. Целевая архитектура и расхождения

`PLAN.md` и `docs/CORPORATE_DEPLOYMENT.md` описывают целевое состояние:

- единое хранилище пакетов и зависимостей на базе АС DevOps, SBOM/SCA/SAST в CI;
- подписанная machine policy и централизованная доставка allowlist/каталога MCP;
- MCP только через MCP-Hub, LLM только через gateway;
- экспорт аудита в Observability, ролевая модель АС;
- песочница исполняемой части (AppContainer/контейнер) как эшелон усиления.

Эти пункты помечены в ответе на требования как «Проект» или «Требует доработки» и не
являются частью as-built.

## 10. Карта документации

| Документ | Что описывает |
|---|---|
| `README.md` | обзор, быстрый старт, краткая архитектура |
| `PLAN.md` | целевая архитектура, зоны доверия, контракты, фазы |
| `HANDOFF.md` | фактическая реализация по подсистемам, известные баги |
| `docs/LOCAL_AND_CORPORATE.md` | режимы и границы доверия |
| `docs/CORPORATE_DEPLOYMENT.md` | корпоративный контур: подпись, policy, роли, пробелы |
| `docs/MINIAPP_AUTHORING.md` | контракт пакета и авторский процесс |
| `docs/REPACK_AGENT.md` | упаковка существующих агентов |
| `docs/AI_AGENT_REQUIREMENTS_RESPONSE.md` | маппинг на требования ИБ |
| `docs/CODE_REVIEW.md` | ревью безопасности и статусы исправлений |
