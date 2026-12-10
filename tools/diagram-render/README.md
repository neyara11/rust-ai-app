# diagram-render

Offline Mermaid, chart and draw.io renderer for the `office-writer` mini-app.
Pure Rust, no browser, no Node and no bundled Chromium.

```powershell
diagram-render.exe mermaid --input diagram.mmd --output diagram.png
diagram-render.exe chart --input chart.json --output chart.png
diagram-render.exe drawio --input diagram.json --output diagram.drawio
```

The output extension selects PNG or SVG for Mermaid. `drawio` writes uncompressed
`.drawio` XML and, when it does not already exist, an `.mmd` Mermaid preview next
to the input spec (packages keep it under `temp/`). An existing preview is never
overwritten.

## Mermaid

Uses `merman`, a headless Rust implementation that targets Mermaid 12.3 and
produces SVG/PNG. Text is measured and painted with system fonts, so Cyrillic
labels work without extra assets. Layout starts with the Cytoscape engine and
does not pull the EPL-2.0 ELK dependency.

## Charts

Uses `charts-rs` (Apache-2.0), which renders SVG/PNG without a browser and
accepts a JSON document. The input is the same Chat-style chart block used in
the platform UI:

```json
{
  "type": "bar",
  "title": "Calls",
  "labels": ["jan", "feb"],
  "datasets": [
    { "label": "plan", "data": [10, 12] },
    { "label": "fact", "data": [9, 13] }
  ]
}
```

Supported: `bar`, `line`, `pie`, `doughnut`, `radar`, `scatter`, bar/line mix
(`type` per dataset), area (`line` + `fill`), horizontal bars (`indexAxis: "y"`),
stacked series (`options.scales.*.stacked`) and a second axis (`yAxisID: "y1"`).
The legacy aliases `area` and `hbar` are accepted for export but are not valid
Chart.js types in the chat, so the documented format uses the canonical form. Unsupported chart types fail with an explicit message.

## draw.io

`drawio` takes a JSON graph and writes uncompressed `.drawio` XML suitable for
`app.diagrams.net` and the draw.io editor. It also writes a Mermaid preview next
to the input spec, replacing its extension with `.mmd`, unless that preview
already exists.

```json
{
  "title": "Monitoring",
  "direction": "LR",
  "nodes": [
    {"id": "users", "label": "Users", "x": 40, "y": 80, "w": 200, "h": 60},
    {"id": "lane", "label": "DPSIT", "shape": "swimlane", "x": 320, "y": 40, "w": 720, "h": 320},
    {"id": "payments", "label": "Payments", "parent": "lane", "x": 40, "y": 60}
  ],
  "edges": [{"from": "users", "to": "payments", "label": "API"}]
}
```

Multi-page files use `pages` instead of the flat `nodes`/`edges` (using both is
an error). Each page may override `name`, `width`, `height` and `direction`;
anything omitted falls back to the top-level values, an empty name becomes
`Page N` (page 1 also accepts the top-level `title`), and up to 100 pages are
allowed. Node and edge IDs are validated per page, so the same ID may appear on
different pages. The whole file still shares one budget of 1000 nodes and 2000
edges, and the `.mmd` preview describes page 1 only.

```json
{
  "title": "Monitoring",
  "width": 1600,
  "height": 900,
  "pages": [
    {
      "name": "Context",
      "nodes": [{"id": "users", "label": "Users"}]
    },
    {
      "name": "Deploy",
      "width": 1200,
      "height": 800,
      "direction": "TD",
      "nodes": [
        {"id": "api", "label": "API"},
        {"id": "db", "label": "DB", "shape": "cylinder"}
      ],
      "edges": [{"from": "api", "to": "db"}]
    }
  ]
}
```

Nodes support `rect`, `rounded`, `ellipse`, `diamond`, `cylinder`, `cloud`,
`note`, `swimlane`, `group`, `text`, `actor`, `server`, `document`, `folder`,
`process`, `decision`, `terminator`, `data`, `manual`, `preparation` and
`image`; optional `fill`, `stroke`, `fontColor`, `fontSize`, `parent` (relative
coordinates) and raw `style`. Edges support `label`, `solid`/`dashed`/`dotted`,
`color`, `arrow`, `exitX`/`exitY`/`entryX`/`entryY` and `points`; when exit and
entry points are omitted, the nearest sides are selected automatically. IDs
must be unique; unknown parents, shapes, colors and edge endpoints are rejected
before writing.

The generated XML follows the draw.io AI generation rules: uncompressed
`mxfile`/`mxGraphModel`, mandatory cells `0`/`1`, escaped attributes and no XML
comments. Validate with `mxfile.xsd` from draw.io before shipping changes.

BPMN shapes use the draw.io BPMN stencils: `bpmn.task` with `taskMarker` and
`bpmnShapeType`, `bpmn.event` with `eventType`/`eventSymbol`, `bpmn.gateway`
with `gatewayType`, plus `bpmn.pool`, `bpmn.lane`, `bpmn.dataObject` and
`bpmn.dataStore`.

UML supports `uml.class` with `attributes`/`methods` compartments, `uml.actor`,
`uml.usecase`, `uml.package`, `uml.component` and `uml.note`. Relationship
markers include `hollowTriangle`, `hollowDiamond`, `filledDiamond` and
`openArrow` via `arrow`/`startArrow`.

These are visual shapes, not semantic BPMN 2.0 or UML models. Sequence
lifelines/activations are not generated; use Mermaid for sequence diagrams.

## Build

```powershell
powershell -ExecutionPolicy Bypass -File .\build.ps1
```

The build copies `diagram-render.exe` into `dev-apps\office-writer\bin`. Re-sign
the package after rebuilding.
