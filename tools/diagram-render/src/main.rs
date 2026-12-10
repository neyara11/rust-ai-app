use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use charts_rs::{
    svg_to_png, BarChart, HorizontalBarChart, LineChart, PieChart, RadarChart, ScatterChart,
};
use merman::svg::export::{NativeFontContext, NativeFontOptions, RasterOptions};
use merman::{
    MermaidEngine, OperationControl, PngRequest, RenderOutput, RenderRequest, Renderer,
    SourcePresentationConfig, SvgEnvironment, SvgRequest,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};

fn usage() -> String {
    "usage: diagram-render <mermaid|chart|drawio> --input <path> --output <path>".to_string()
}

struct Args {
    kind: String,
    input: PathBuf,
    output: PathBuf,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let kind = args.next().ok_or_else(usage)?;
    if kind != "mermaid" && kind != "chart" && kind != "drawio" {
        return Err(usage());
    }
    let mut input = None;
    let mut output = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--input" => input = args.next().map(PathBuf::from),
            "--output" => output = args.next().map(PathBuf::from),
            other => return Err(format!("unknown argument: {other}\n{}", usage())),
        }
    }
    Ok(Args {
        kind,
        input: input.ok_or_else(|| format!("missing --input\n{}", usage()))?,
        output: output.ok_or_else(|| format!("missing --output\n{}", usage()))?,
    })
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::from(2);
        }
    };
    let source = match std::fs::read_to_string(&args.input) {
        Ok(source) => source.trim_start_matches('\u{feff}').to_string(),
        Err(error) => {
            eprintln!("cannot read {}: {error}", args.input.display());
            return ExitCode::from(2);
        }
    };
    if let Some(parent) = args.output.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Err(error) = std::fs::create_dir_all(parent) {
            eprintln!("cannot create {}: {error}", parent.display());
            return ExitCode::from(1);
        }
    }
    let result = match args.kind.as_str() {
        "mermaid" => render_mermaid(&source, &args.output),
        "chart" => render_chart(&source, &args.output),
        "drawio" => write_drawio(&source, &args.input),
        _ => unreachable!(),
    };
    match result {
        Ok(bytes) => {
            if let Err(error) = std::fs::write(&args.output, bytes) {
                eprintln!("cannot write {}: {error}", args.output.display());
                return ExitCode::from(1);
            }
            println!("ok: {}", args.output.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(1)
        }
    }
}

fn wants_svg(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("svg"))
        .unwrap_or(false)
}

fn load_fonts(control: &OperationControl) -> Option<NativeFontContext> {
    NativeFontOptions::default()
        .with_system_fonts(true)
        .load(control)
        .ok()
}

fn svg_environment(control: &OperationControl) -> SvgEnvironment {
    let environment = SvgEnvironment::deterministic();
    match load_fonts(control) {
        Some(fonts) => match environment.with_native_font_context(fonts) {
            Ok(environment) => environment,
            Err(_) => SvgEnvironment::deterministic(),
        },
        None => environment,
    }
}

fn mermaid_renderer() -> Renderer {
    let config = SourcePresentationConfig::from_value(json!({
        "theme": "base",
        "fontFamily": "Segoe UI, Arial, sans-serif",
        "themeVariables": {
            "fontFamily": "Segoe UI, Arial, sans-serif",
            "fontSize": "16px",
            "primaryColor": "#e8eefc",
            "primaryBorderColor": "#5b8ff9",
            "primaryTextColor": "#1f2937",
            "lineColor": "#6b7280",
            "secondaryColor": "#f3f4f6",
            "tertiaryColor": "#ffffff"
        }
    }));
    Renderer::new().with_presentation_engine(MermaidEngine::new().with_site_config(config))
}

fn render_mermaid(source: &str, output: &Path) -> Result<Vec<u8>, String> {
    let renderer = mermaid_renderer();
    let control = OperationControl::new();
    if wants_svg(output) {
        let result = renderer
            .render(RenderRequest::svg(source, control, SvgRequest::default()))
            .map_err(|error| format!("mermaid: {error}"))?;
        let RenderOutput::Svg(Some(svg)) = result else {
            return Err("mermaid: source did not contain a diagram".to_string());
        };
        return Ok(svg.svg().as_bytes().to_vec());
    }
    let raster = RasterOptions::default().with_scale(2.0).with_matte("white");
    let result = renderer
        .render(RenderRequest::png(
            source,
            control.clone(),
            PngRequest {
                svg: SvgRequest {
                    environment: svg_environment(&control),
                    ..Default::default()
                },
                options: raster,
            },
        ))
        .map_err(|error| format!("mermaid: {error}"))?;
    let RenderOutput::Png(Some(png)) = result else {
        return Err("mermaid: source did not contain a diagram".to_string());
    };
    Ok(png.bytes().to_vec())
}

fn render_chart(source: &str, output: &Path) -> Result<Vec<u8>, String> {
    let spec: Value =
        serde_json::from_str(source).map_err(|error| format!("chart: invalid JSON ({error})"))?;
    let kind = spec
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("bar")
        .to_ascii_lowercase();
    let chart_json = build_chart_json(&kind, &spec)?;
    let svg = chart_svg(&kind, &spec, &chart_json)?;
    if wants_svg(output) {
        return Ok(svg.into_bytes());
    }
    svg_to_png(&svg).map_err(|error| format!("chart: PNG render failed ({error})"))
}

fn chart_svg(kind: &str, spec: &Value, chart_json: &Value) -> Result<String, String> {
    let text = chart_json.to_string();
    let index_axis = spec
        .get("indexAxis")
        .and_then(Value::as_str)
        .map(|value| value.eq_ignore_ascii_case("y"))
        .unwrap_or(false);
    let error = |error: charts_rs::Error| format!("chart: {error}");
    let svg = match kind {
        "pie" => PieChart::from_json(&text).map_err(error)?.svg().map_err(error)?,
        "doughnut" => PieChart::from_json(&text).map_err(error)?.svg().map_err(error)?,
        "radar" => RadarChart::from_json(&text).map_err(error)?.svg().map_err(error)?,
        "scatter" => ScatterChart::from_json(&text).map_err(error)?.svg().map_err(error)?,
        "bar" if index_axis => HorizontalBarChart::from_json(&text)
            .map_err(error)?
            .svg()
            .map_err(error)?,
        "bar" => BarChart::from_json(&text).map_err(error)?.svg().map_err(error)?,
        "line" | "area" => LineChart::from_json(&text).map_err(error)?.svg().map_err(error)?,
        "hbar" => HorizontalBarChart::from_json(&text)
            .map_err(error)?
            .svg()
            .map_err(error)?,
        other => {
            return Err(format!(
                "chart: unsupported type '{other}'. Supported: bar, line, area, pie, doughnut, radar, scatter, hbar"
            ))
        }
    };
    Ok(svg)
}

fn number(value: &Value) -> Option<f32> {
    match value {
        Value::Number(number) => number.as_f64().map(|value| value as f32),
        Value::String(text) => text.trim().replace(',', "").parse::<f32>().ok(),
        _ => None,
    }
}

fn chart_horizontal(spec: &Value) -> bool {
    spec.get("indexAxis")
        .and_then(Value::as_str)
        .map(|axis| axis.eq_ignore_ascii_case("y"))
        .unwrap_or(false)
}

fn chart_title(spec: &Value) -> String {
    if let Some(title) = spec.get("title").and_then(Value::as_str) {
        if !title.trim().is_empty() {
            return title.trim().to_string();
        }
    }
    spec.get("options")
        .and_then(|options| options.get("plugins"))
        .and_then(|plugins| plugins.get("title"))
        .and_then(|title| title.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

fn chart_stacked(spec: &Value) -> bool {
    if spec
        .get("stacked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    ["x", "y"].iter().any(|axis| {
        spec.get("options")
            .and_then(|options| options.get("scales"))
            .and_then(|scales| scales.get(*axis))
            .and_then(|scale| scale.get("stacked"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    })
}

fn build_chart_json(kind: &str, spec: &Value) -> Result<Value, String> {
    let title = chart_title(spec);
    let mut labels: Vec<String> = spec
        .get("labels")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| match item {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    let datasets = spec
        .get("datasets")
        .and_then(Value::as_array)
        .ok_or_else(|| "chart: 'datasets' must be an array".to_string())?;
    if datasets.is_empty() {
        return Err("chart: 'datasets' is empty".to_string());
    }

    if kind == "pie" || kind == "doughnut" {
        return build_pie_json(kind, spec, &title, &labels, datasets);
    }
    if kind == "radar" {
        return build_radar_json(spec, &title, &labels, datasets);
    }

    let mut series = Vec::new();
    let stacked = chart_stacked(spec);
    let horizontal = chart_horizontal(spec);
    for (index, dataset) in datasets.iter().enumerate() {
        let dataset_kind = dataset
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(kind)
            .to_ascii_lowercase();
        let mut data: Vec<Value> = dataset
            .get("data")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .map(|value| match value {
                        Value::Object(point) => point
                            .get("y")
                            .and_then(number)
                            .map(|value| json!(value))
                            .unwrap_or(Value::Null),
                        other => number(other)
                            .map(|value| json!(value))
                            .unwrap_or(Value::Null),
                    })
                    .collect()
            })
            .unwrap_or_default();
        if horizontal {
            data.reverse();
        }
        let mut item = Map::new();
        item.insert(
            "name".to_string(),
            json!(dataset
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or(&format!("Series {}", index + 1))),
        );
        item.insert("data".to_string(), Value::Array(data));
        if dataset_kind == "line" && kind != "line" {
            item.insert("category".to_string(), json!("line"));
        }
        if dataset_kind == "bar" && (kind == "line" || kind == "area") {
            item.insert("category".to_string(), json!("bar"));
        }
        if stacked || dataset.get("stack").is_some() {
            item.insert("stack".to_string(), json!("total"));
        }
        let axis = dataset
            .get("yAxisID")
            .and_then(Value::as_str)
            .map(|axis| axis.eq_ignore_ascii_case("y1") || axis == "1")
            .unwrap_or(false);
        if axis {
            item.insert("y_axis_index".to_string(), json!(1));
        }
        let filled = kind == "area"
            || dataset_kind == "area"
            || dataset
                .get("fill")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        if filled {
            item.insert("fill".to_string(), json!(true));
        }
        let smooth = dataset
            .get("smooth")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || dataset
                .get("tension")
                .and_then(Value::as_f64)
                .map(|tension| tension > 0.0)
                .unwrap_or(false);
        if smooth {
            item.insert("smooth".to_string(), json!(true));
        }
        series.push(Value::Object(item));
    }

    let mut chart = Map::new();
    chart.insert("width".to_string(), json!(1200));
    chart.insert("height".to_string(), json!(720));
    chart.insert("font_family".to_string(), json!("Roboto"));
    if !title.is_empty() {
        chart.insert("title_text".to_string(), json!(title));
        chart.insert("title_align".to_string(), json!("center"));
    }
    chart.insert("series_list".to_string(), Value::Array(series));
    if horizontal {
        labels.reverse();
    }
    if !labels.is_empty() {
        chart.insert("x_axis_data".to_string(), json!(labels));
    }
    if spec.get("y_axis").is_some() || spec.get("yTitle").is_some() {
        if let Some(y_title) = spec.get("yTitle").and_then(Value::as_str) {
            chart.insert(
                "y_axis_configs".to_string(),
                json!([{ "axis_title": y_title }]),
            );
        }
    }
    if spec.get("y2Title").is_some() {
        let y2 = spec.get("y2Title").and_then(Value::as_str).unwrap_or("");
        chart.insert(
            "y_axis_configs".to_string(),
            json!([
                { "axis_title": spec.get("yTitle").and_then(Value::as_str).unwrap_or("") },
                { "axis_title": y2 }
            ]),
        );
    }
    Ok(Value::Object(chart))
}

fn build_pie_json(
    kind: &str,
    _spec: &Value,
    title: &str,
    labels: &[String],
    datasets: &[Value],
) -> Result<Value, String> {
    let dataset = &datasets[0];
    let values = dataset
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "chart: pie dataset must contain 'data'".to_string())?;
    let mut series = Vec::new();
    for (index, value) in values.iter().enumerate() {
        let name = labels
            .get(index)
            .cloned()
            .unwrap_or_else(|| format!("Item {}", index + 1));
        series.push(json!({ "name": name, "data": [number(value).unwrap_or(0.0)] }));
    }
    let mut chart = Map::new();
    chart.insert("width".to_string(), json!(1200));
    chart.insert("height".to_string(), json!(720));
    chart.insert("font_family".to_string(), json!("Roboto"));
    chart.insert("series_list".to_string(), Value::Array(series));
    chart.insert("legend_align".to_string(), json!("right"));
    chart.insert("rose_type".to_string(), json!(false));
    chart.insert("border_radius".to_string(), json!(0));
    let heading = if title.is_empty() {
        dataset.get("label").and_then(Value::as_str).unwrap_or("")
    } else {
        title
    };
    if !heading.is_empty() {
        chart.insert("title_text".to_string(), json!(heading));
        chart.insert("title_align".to_string(), json!("center"));
    }
    if kind == "doughnut" {
        chart.insert("inner_radius".to_string(), json!(0.55));
    }
    Ok(Value::Object(chart))
}

fn build_radar_json(
    _spec: &Value,
    title: &str,
    labels: &[String],
    datasets: &[Value],
) -> Result<Value, String> {
    if labels.is_empty() {
        return Err("chart: radar requires 'labels'".to_string());
    }
    let mut max = 0.0_f32;
    for dataset in datasets {
        if let Some(values) = dataset.get("data").and_then(Value::as_array) {
            for value in values {
                if let Some(value) = number(value) {
                    max = max.max(value);
                }
            }
        }
    }
    let limit = if max <= 0.0 { 1.0 } else { max * 1.1 };
    let indicators: Vec<Value> = labels
        .iter()
        .map(|label| json!({ "name": label, "max": limit }))
        .collect();
    let mut series = Vec::new();
    for (index, dataset) in datasets.iter().enumerate() {
        let data: Vec<f32> = dataset
            .get("data")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .map(|value| number(value).unwrap_or(0.0))
                    .collect()
            })
            .unwrap_or_default();
        series.push(json!({
            "name": dataset.get("label").and_then(Value::as_str).unwrap_or(&format!("Series {}", index + 1)),
            "data": data
        }));
    }
    let mut chart = Map::new();
    chart.insert("width".to_string(), json!(1000));
    chart.insert("height".to_string(), json!(900));
    chart.insert("font_family".to_string(), json!("Roboto"));
    chart.insert("indicators".to_string(), Value::Array(indicators));
    chart.insert("series_list".to_string(), Value::Array(series));
    if !title.is_empty() {
        chart.insert("title_text".to_string(), json!(title));
        chart.insert("title_align".to_string(), json!("center"));
    }
    Ok(Value::Object(chart))
}

#[derive(Debug, Deserialize, Clone)]
struct DrawioNode {
    id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
    #[serde(default)]
    w: Option<f64>,
    #[serde(default)]
    h: Option<f64>,
    #[serde(default = "default_shape")]
    shape: String,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    fill: Option<String>,
    #[serde(default)]
    stroke: Option<String>,
    #[serde(rename = "fontColor", default)]
    font_color: Option<String>,
    #[serde(rename = "fontSize", default)]
    font_size: Option<f64>,
    #[serde(default)]
    style: Option<String>,
    #[serde(rename = "taskMarker", default)]
    task_marker: Option<String>,
    #[serde(rename = "bpmnShapeType", default)]
    bpmn_shape_type: Option<String>,
    #[serde(rename = "eventType", default)]
    event_type: Option<String>,
    #[serde(rename = "eventSymbol", default)]
    event_symbol: Option<String>,
    #[serde(rename = "eventInterrupting", default)]
    event_interrupting: Option<bool>,
    #[serde(rename = "gatewayType", default)]
    gateway_type: Option<String>,
    #[serde(default)]
    attributes: Vec<String>,
    #[serde(default)]
    methods: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
struct DrawioPoint {
    x: f64,
    y: f64,
}

#[derive(Debug, Deserialize, Clone)]
struct DrawioEdge {
    #[serde(default)]
    id: Option<String>,
    from: String,
    to: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    style: Option<String>,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    arrow: Option<String>,
    #[serde(rename = "startArrow", default)]
    start_arrow: Option<String>,
    #[serde(rename = "exitX", default)]
    exit_x: Option<f64>,
    #[serde(rename = "exitY", default)]
    exit_y: Option<f64>,
    #[serde(rename = "entryX", default)]
    entry_x: Option<f64>,
    #[serde(rename = "entryY", default)]
    entry_y: Option<f64>,
    #[serde(default)]
    points: Vec<DrawioPoint>,
}

#[derive(Debug, Deserialize)]
struct DrawioSpec {
    #[serde(default)]
    title: String,
    #[serde(default = "default_page_width")]
    width: f64,
    #[serde(default = "default_page_height")]
    height: f64,
    #[serde(default = "default_direction")]
    direction: String,
    #[serde(default)]
    nodes: Vec<DrawioNode>,
    #[serde(default)]
    edges: Vec<DrawioEdge>,
    #[serde(default)]
    pages: Vec<DrawioPage>,
}

/// One draw.io page (tab). `name`, `width`, `height` and `direction` fall back
/// to the top-level spec values; nodes and edges are validated per page.
#[derive(Debug, Deserialize)]
struct DrawioPage {
    #[serde(default)]
    name: String,
    #[serde(default)]
    width: Option<f64>,
    #[serde(default)]
    height: Option<f64>,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    nodes: Vec<DrawioNode>,
    #[serde(default)]
    edges: Vec<DrawioEdge>,
}

/// A resolved page: a flat spec is one page, `pages` produce one per entry.
struct DrawioGraph<'a> {
    name: String,
    comment: String,
    width: f64,
    height: f64,
    direction: String,
    nodes: &'a [DrawioNode],
    edges: &'a [DrawioEdge],
}

const MAX_PAGES: usize = 100;
const MAX_NODES: usize = 1000;
const MAX_EDGES: usize = 2000;

fn check_graph_size(nodes: usize, edges: usize) -> Result<(), String> {
    if nodes > MAX_NODES || edges > MAX_EDGES {
        return Err(format!(
            "drawio: too many nodes or edges ({nodes} nodes, {edges} edges; limit {MAX_NODES} nodes / {MAX_EDGES} edges per file)"
        ));
    }
    Ok(())
}

fn default_shape() -> String {
    "rounded".to_string()
}

fn default_page_width() -> f64 {
    1600.0
}

fn default_page_height() -> f64 {
    900.0
}

fn default_direction() -> String {
    "LR".to_string()
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn number_text(value: f64) -> String {
    if value.fract() == 0.0 {
        return format!("{}", value as i64);
    }
    let text = format!("{value:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn color_value(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    let valid = trimmed == "none"
        || (trimmed.starts_with('#')
            && (trimmed.len() == 4 || trimmed.len() == 7 || trimmed.len() == 9)
            && trimmed[1..].chars().all(|c| c.is_ascii_hexdigit()));
    if valid {
        Ok(trimmed.to_string())
    } else {
        Err(format!(
            "drawio: invalid color {value:?}; use #RRGGBB, #RGB, #AARRGGBB or none"
        ))
    }
}

fn shape_style(shape: &str) -> Result<&'static str, String> {
    match shape {
        "rect" => Ok("rounded=0;whiteSpace=wrap;html=1;"),
        "rounded" => Ok("rounded=1;whiteSpace=wrap;html=1;"),
        "ellipse" => Ok("ellipse;whiteSpace=wrap;html=1;"),
        "diamond" | "decision" => Ok("rhombus;whiteSpace=wrap;html=1;"),
        "cylinder" | "database" | "storage" => Ok(
            "shape=cylinder3;whiteSpace=wrap;html=1;boundedLbl=1;backgroundOutline=1;size=15;",
        ),
        "cloud" => Ok("ellipse;shape=cloud;whiteSpace=wrap;html=1;"),
        "note" => Ok("shape=note;whiteSpace=wrap;html=1;backgroundOutline=1;darkOpacity=0.05;"),
        "swimlane" => Ok(
            "swimlane;whiteSpace=wrap;html=1;startSize=26;horizontal=1;container=1;collapsible=0;",
        ),
        "group" => Ok("group;container=1;collapsible=0;"),
        "text" => Ok("text;html=1;align=left;verticalAlign=middle;"),
        "actor" | "person" => Ok(
            "shape=umlActor;verticalLabelPosition=bottom;verticalAlign=top;html=1;outlineConnect=0;",
        ),
        "server" => Ok(
            "shape=image;image=img/lib/clip_art/computers/Server_Tower_128x128.png;imageAspect=1;verticalLabelPosition=bottom;verticalAlign=top;html=1;",
        ),
        "document" => Ok("shape=document;whiteSpace=wrap;html=1;boundedLbl=1;"),
        "folder" => Ok("shape=folder;whiteSpace=wrap;html=1;boundedLbl=1;"),
        "process" => Ok("shape=process;whiteSpace=wrap;html=1;backgroundOutline=1;"),
        "terminator" | "circle" => Ok("ellipse;whiteSpace=wrap;html=1;"),
        "data" | "parallelogram" => Ok(
            "shape=parallelogram;perimeter=parallelogramPerimeter;whiteSpace=wrap;html=1;fixedSize=1;",
        ),
        "manual" => Ok("shape=manualInput;whiteSpace=wrap;html=1;"),
        "preparation" | "hexagon" => Ok(
            "shape=hexagon;perimeter=hexagonPerimeter2;whiteSpace=wrap;html=1;fixedSize=1;",
        ),
        "queue" => Ok("shape=process;whiteSpace=wrap;html=1;backgroundOutline=1;"),
        "image" | "icon" => Ok(
            "shape=image;imageAspect=1;verticalLabelPosition=bottom;verticalAlign=top;html=1;",
        ),
        "component" => Ok("shape=component;whiteSpace=wrap;html=1;"),
        other => Err(format!(
            "drawio: unknown shape {other:?}; use rect, rounded, ellipse, diamond, cylinder, cloud, note, swimlane, group, text, actor, server, document, folder, process, decision, terminator, data, manual, preparation, image or component"
        )),
    }
}

fn validate_enum(value: &str, allowed: &[&str], label: &str) -> Result<(), String> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(format!(
            "drawio: unknown {label} {value:?}; use {}",
            allowed.join(", ")
        ))
    }
}

const BPMN_EVENT_SYMBOLS: &[&str] = &[
    "general",
    "message",
    "timer",
    "escalation",
    "conditional",
    "link",
    "error",
    "cancel",
    "compensation",
    "signal",
    "multiple",
    "parallelMultiple",
    "terminate",
];

fn node_style(node: &DrawioNode) -> Result<String, String> {
    match node.shape.as_str() {
        "bpmn.task" => {
            let marker = node.task_marker.as_deref().unwrap_or("abstract");
            validate_enum(
                marker,
                &[
                    "abstract",
                    "service",
                    "send",
                    "receive",
                    "user",
                    "nime",
                    "manual",
                    "businessRule",
                    "script",
                ],
                "taskMarker",
            )?;
            let shape_type = node.bpmn_shape_type.as_deref().unwrap_or("task");
            validate_enum(
                shape_type,
                &["task", "subprocess", "call", "transaction"],
                "bpmnShapeType",
            )?;
            Ok(format!(
                "shape=mxgraph.bpmn.task2;whiteSpace=wrap;html=1;container=1;expand=0;collapsible=0;rectStyle=rounded;taskMarker={marker};bpmnShapeType={shape_type};"
            ))
        }
        "bpmn.event" => {
            let event_type = node.event_type.as_deref().unwrap_or("start");
            validate_enum(event_type, &["start", "intermediate", "end"], "eventType")?;
            let outline = match event_type {
                "start" => "standard",
                "end" => "end",
                _ if node.event_interrupting.unwrap_or(true) => "eventInt",
                _ => "eventNonint",
            };
            let symbol = node.event_symbol.as_deref().unwrap_or("general");
            validate_enum(
                symbol,
                BPMN_EVENT_SYMBOLS,
                "eventSymbol",
            )?;
            Ok(format!(
                "shape=mxgraph.bpmn.event;html=1;verticalLabelPosition=bottom;verticalAlign=top;outline={outline};symbol={symbol};strokeWidth=2;"
            ))
        }
        "bpmn.gateway" => {
            let gateway = node.gateway_type.as_deref().unwrap_or("exclusive");
            validate_enum(
                gateway,
                &["exclusive", "parallel", "complex", "event"],
                "gatewayType",
            )?;
            let mut style = format!("shape=mxgraph.bpmn.gateway2;html=1;gwType={gateway};");
            if gateway == "event" {
                let outline = if node.event_interrupting.unwrap_or(true) {
                    "eventInt"
                } else {
                    "eventNonint"
                };
                let symbol = node.event_symbol.as_deref().unwrap_or("message");
                validate_enum(
                    symbol,
                    &[
                        "general",
                        "message",
                        "timer",
                        "escalation",
                        "conditional",
                        "link",
                        "error",
                        "cancel",
                        "compensation",
                        "signal",
                        "multiple",
                        "parallelMultiple",
                        "terminate",
                    ],
                    "eventSymbol",
                )?;
                style.push_str(&format!("outline={outline};symbol={symbol};"));
            }
            Ok(style)
        }
        "bpmn.pool" => Ok(
            "shape=mxgraph.bpmn.swimlane;html=1;startSize=20;horizontal=0;swimlaneLine=1;collapsible=0;fontStyle=0;swimlaneFillColor=#ffffff;strokeWidth=2;isCollection=1;whiteSpace=wrap;"
                .to_string(),
        ),
        "bpmn.lane" => Ok(
            "swimlane;whiteSpace=wrap;html=1;startSize=26;horizontal=1;container=1;collapsible=0;"
                .to_string(),
        ),
        "bpmn.dataObject" => shape_style("document").map(str::to_string),
        "bpmn.dataStore" => shape_style("cylinder").map(str::to_string),
        "bpmn.message" | "bpmn.annotation" => shape_style("note").map(str::to_string),
        "uml.class" | "class" | "uml.interface" => Ok(
            "swimlane;fontStyle=1;align=center;verticalAlign=middle;childLayout=stackLayout;horizontal=1;startSize=26;horizontalStack=0;resizeParent=1;resizeParentMax=0;resizeLast=0;collapsible=0;marginBottom=0;html=1;"
                .to_string(),
        ),
        "uml.actor" => shape_style("actor").map(str::to_string),
        "uml.usecase" => shape_style("ellipse").map(str::to_string),
        "uml.package" => shape_style("folder").map(str::to_string),
        "uml.component" => shape_style("component").map(str::to_string),
        "uml.note" => shape_style("note").map(str::to_string),
        _ => shape_style(&node.shape).map(str::to_string),
    }
}

fn arrow_style(value: &str, start: bool) -> Result<String, String> {
    let prefix = if start { "start" } else { "end" };
    let (arrow, fill) = match value.trim() {
        "none" => ("none", None),
        "classic" => ("classic", None),
        "open" => ("open", None),
        "block" => ("block", None),
        "oval" => ("oval", None),
        "diamond" => ("diamond", None),
        "hollowTriangle" => ("block", Some("0")),
        "hollowDiamond" => ("diamond", Some("0")),
        "filledDiamond" => ("diamond", Some("1")),
        "openArrow" => ("open", Some("0")),
        other => {
            return Err(format!(
                "drawio: unknown arrow {other:?}; use none, classic, open, block, oval, diamond, hollowTriangle, hollowDiamond or filledDiamond"
            ))
        }
    };
    let mut style = format!("{prefix}Arrow={arrow};");
    if let Some(fill) = fill {
        style.push_str(&format!("{prefix}Fill={fill};"));
    }
    Ok(style)
}

fn drawio_label(value: &str) -> String {
    value
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "<br>")
}

fn absolute_center(
    id: &str,
    by_id: &HashMap<String, &DrawioNode>,
    geometry: &HashMap<String, (f64, f64, f64, f64)>,
) -> Option<(f64, f64)> {
    let (mut x, mut y, w, h) = *geometry.get(id)?;
    let mut parent = by_id.get(id)?.parent.as_deref();
    let mut guard = 0;
    while let Some(parent_id) = parent {
        let (px, py, _, _) = *geometry.get(parent_id)?;
        x += px;
        y += py;
        parent = by_id.get(parent_id)?.parent.as_deref();
        guard += 1;
        if guard > 100 {
            return None;
        }
    }
    Some((x + w / 2.0, y + h / 2.0))
}

fn mermaid_label(value: &str) -> String {
    value
        .replace('"', "'")
        .replace('|', "/")
        .replace("\r\n", " ")
        .replace('\r', " ")
        .replace('\n', " ")
}

fn mermaid_id(raw: &str, used: &mut HashSet<String>) -> String {
    const RESERVED: &[&str] = &[
        "end",
        "graph",
        "flowchart",
        "subgraph",
        "class",
        "classdef",
        "click",
        "style",
        "linkstyle",
        "direction",
        "default",
        "interpolate",
    ];
    let mut id: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if id.is_empty() {
        id.push_str("node");
    }
    if id.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
        id.insert(0, 'n');
    }
    if RESERVED.contains(&id.to_ascii_lowercase().as_str()) {
        id.insert_str(0, "n_");
    }
    let base = id.clone();
    let mut suffix = 2;
    while !used.insert(id.clone()) {
        id = format!("{base}_{suffix}");
        suffix += 1;
    }
    id
}

fn is_group_node(node: &DrawioNode) -> bool {
    matches!(
        node.shape.as_str(),
        "group" | "swimlane" | "bpmn.pool" | "bpmn.lane"
    )
}

fn mermaid_preview(graph: &DrawioGraph<'_>) -> String {
    let direction = match graph.direction.as_str() {
        "TD" | "TB" | "BT" | "RL" | "LR" => graph.direction.as_str(),
        _ => "LR",
    };
    let mut out = String::new();
    if !graph.comment.is_empty() {
        writeln!(out, "%% {}", mermaid_label(&graph.comment)).ok();
    }
    writeln!(out, "flowchart {direction}").ok();
    if graph.nodes.len() > 160 {
        writeln!(out, "  %% preview omitted: too many nodes").ok();
        return out;
    }

    let mut used_ids = HashSet::new();
    let mut ids: HashMap<String, String> = HashMap::new();
    let mut by_id: HashMap<String, &DrawioNode> = HashMap::new();
    for node in graph.nodes {
        ids.insert(node.id.clone(), mermaid_id(&node.id, &mut used_ids));
        by_id.insert(node.id.clone(), node);
    }

    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    for node in graph.nodes {
        if let Some(parent) = &node.parent {
            children
                .entry(parent.clone())
                .or_default()
                .push(node.id.clone());
        }
    }
    let is_group = is_group_node;

    fn emit_node(out: &mut String, ids: &HashMap<String, String>, node: &DrawioNode) {
        let label = if node.label.is_empty() {
            node.id.as_str()
        } else {
            node.label.as_str()
        };
        writeln!(
            out,
            "  {}[\"{}\"]",
            ids.get(&node.id).map(String::as_str).unwrap_or("node"),
            mermaid_label(label)
        )
        .ok();
    }

    fn emit_group(
        out: &mut String,
        group: &DrawioNode,
        ids: &HashMap<String, String>,
        by_id: &HashMap<String, &DrawioNode>,
        children: &HashMap<String, Vec<String>>,
        emitted: &mut HashSet<String>,
    ) {
        if !emitted.insert(group.id.clone()) {
            return;
        }
        let label = if group.label.is_empty() {
            group.id.as_str()
        } else {
            group.label.as_str()
        };
        writeln!(
            out,
            "  subgraph {}[\"{}\"]",
            ids.get(&group.id).map(String::as_str).unwrap_or("group"),
            mermaid_label(label)
        )
        .ok();
        if let Some(items) = children.get(&group.id) {
            for child_id in items {
                if let Some(child) = by_id.get(child_id) {
                    if is_group_node(child) {
                        emit_group(out, child, ids, by_id, children, emitted);
                    } else {
                        emit_node(out, ids, child);
                        emitted.insert(child.id.clone());
                    }
                }
            }
        }
        writeln!(out, "  end").ok();
    }

    let mut emitted = HashSet::new();
    for node in graph.nodes {
        if node.parent.is_none() && is_group(node) {
            emit_group(&mut out, node, &ids, &by_id, &children, &mut emitted);
        }
    }
    for node in graph.nodes {
        if !emitted.contains(&node.id) && !is_group(node) && node.parent.is_none() {
            emit_node(&mut out, &ids, node);
        }
    }

    for edge in graph.edges {
        let Some(from) = ids.get(&edge.from) else {
            continue;
        };
        let Some(to) = ids.get(&edge.to) else {
            continue;
        };
        if edge.label.is_empty() {
            writeln!(out, "  {from} --> {to}").ok();
        } else {
            writeln!(out, "  {from} -->|\"{}\"| {to}", mermaid_label(&edge.label)).ok();
        }
    }
    out
}

fn write_vertex(
    xml: &mut String,
    id: &str,
    value: &str,
    style: &str,
    parent: &str,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) {
    writeln!(
        xml,
        "        <mxCell id=\"{}\" value=\"{}\" style=\"{}\" vertex=\"1\" parent=\"{}\">",
        xml_escape(id),
        xml_escape(value),
        xml_escape(style),
        xml_escape(parent)
    )
    .ok();
    writeln!(
        xml,
        "          <mxGeometry x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" as=\"geometry\" />",
        number_text(x),
        number_text(y),
        number_text(w),
        number_text(h)
    )
    .ok();
    xml.push_str("        </mxCell>\n");
}

fn resolved_pages(spec: &DrawioSpec) -> Result<Vec<DrawioGraph<'_>>, String> {
    if spec.pages.is_empty() {
        if spec.nodes.is_empty() {
            return Err("drawio: nodes must not be empty".to_string());
        }
        check_graph_size(spec.nodes.len(), spec.edges.len())?;
        let name = if spec.title.trim().is_empty() {
            "Diagram".to_string()
        } else {
            spec.title.clone()
        };
        return Ok(vec![DrawioGraph {
            name,
            comment: spec.title.clone(),
            width: spec.width,
            height: spec.height,
            direction: spec.direction.clone(),
            nodes: &spec.nodes,
            edges: &spec.edges,
        }]);
    }
    if !spec.nodes.is_empty() || !spec.edges.is_empty() {
        return Err("drawio: use either nodes/edges or pages, not both".to_string());
    }
    if spec.pages.len() > MAX_PAGES {
        return Err(format!(
            "drawio: too many pages ({} > {MAX_PAGES})",
            spec.pages.len()
        ));
    }
    let mut out = Vec::with_capacity(spec.pages.len());
    let (mut total_nodes, mut total_edges) = (0usize, 0usize);
    for (index, page) in spec.pages.iter().enumerate() {
        total_nodes += page.nodes.len();
        total_edges += page.edges.len();
        check_graph_size(total_nodes, total_edges)?;
        let name = if !page.name.trim().is_empty() {
            page.name.trim().to_string()
        } else if index == 0 && !spec.title.trim().is_empty() {
            spec.title.trim().to_string()
        } else {
            format!("Page {}", index + 1)
        };
        out.push(DrawioGraph {
            comment: name.clone(),
            name,
            width: page.width.unwrap_or(spec.width),
            height: page.height.unwrap_or(spec.height),
            direction: page.direction.clone().unwrap_or_else(|| spec.direction.clone()),
            nodes: &page.nodes,
            edges: &page.edges,
        });
    }
    Ok(out)
}

fn build_drawio(spec: &DrawioSpec) -> Result<(String, String), String> {
    let pages = resolved_pages(spec)?;
    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<mxfile host=\"app.diagrams.net\" agent=\"office-pro\" type=\"device\">\n");
    for (index, page) in pages.iter().enumerate() {
        write_drawio_page(&mut xml, page, index + 1)?;
    }
    xml.push_str("</mxfile>\n");
    let mut preview = String::new();
    if pages.len() > 1 {
        writeln!(preview, "%% preview: page 1 of {}", pages.len()).ok();
    }
    preview.push_str(&mermaid_preview(&pages[0]));
    Ok((xml, preview))
}

fn write_drawio_page(
    xml: &mut String,
    page: &DrawioGraph<'_>,
    number: usize,
) -> Result<(), String> {
    if page.nodes.is_empty() {
        return Err(format!("drawio: page {number} has no nodes"));
    }
    if !page.width.is_finite()
        || !page.height.is_finite()
        || page.width <= 0.0
        || page.height <= 0.0
    {
        return Err(format!(
            "drawio: page {number} width and height must be positive"
        ));
    }

    let mut ids = HashSet::new();
    let mut by_id: HashMap<String, &DrawioNode> = HashMap::new();
    for node in page.nodes {
        if node.id.trim().is_empty() {
            return Err(format!("drawio: page {number}: node id must not be empty"));
        }
        if !ids.insert(node.id.clone()) {
            return Err(format!("drawio: page {number}: duplicate id {:?}", node.id));
        }
        by_id.insert(node.id.clone(), node);
    }

    let mut edge_ids = Vec::new();
    for (index, edge) in page.edges.iter().enumerate() {
        let id = edge.id.clone().unwrap_or_else(|| format!("e{}", index + 1));
        if !ids.insert(id.clone()) {
            return Err(format!("drawio: page {number}: duplicate id {id:?}"));
        }
        if !by_id.contains_key(&edge.from) {
            return Err(format!(
                "drawio: page {number}: edge {id:?} has unknown source {:?}",
                edge.from
            ));
        }
        if !by_id.contains_key(&edge.to) {
            return Err(format!(
                "drawio: page {number}: edge {id:?} has unknown target {:?}",
                edge.to
            ));
        }
        edge_ids.push(id);
    }

    for node in page.nodes {
        if let Some(parent) = &node.parent {
            if parent == &node.id {
                return Err(format!(
                    "drawio: page {number}: node {:?} cannot be its own parent",
                    node.id
                ));
            }
            if !by_id.contains_key(parent) {
                return Err(format!(
                    "drawio: page {number}: node {:?} has unknown parent {parent:?}",
                    node.id
                ));
            }
        }
        let mut seen = HashSet::new();
        let mut cursor = Some(node.id.as_str());
        while let Some(current) = cursor {
            if !seen.insert(current) {
                return Err(format!("drawio: page {number}: parent cycle at {:?}", node.id));
            }
            cursor = by_id.get(current).and_then(|item| item.parent.as_deref());
        }
    }

    writeln!(
        xml,
        "  <diagram id=\"page-{number}\" name=\"{}\">",
        xml_escape(&page.name)
    )
    .ok();
    writeln!(
        xml,
        "    <mxGraphModel dx=\"0\" dy=\"0\" grid=\"1\" gridSize=\"10\" guides=\"1\" tooltips=\"1\" connect=\"1\" arrows=\"1\" fold=\"1\" page=\"1\" pageScale=\"1\" pageWidth=\"{}\" pageHeight=\"{}\" math=\"0\" shadow=\"0\">",
        number_text(page.width),
        number_text(page.height)
    )
    .ok();
    xml.push_str("      <root>\n");
    xml.push_str("        <mxCell id=\"0\" />\n");
    xml.push_str("        <mxCell id=\"1\" parent=\"0\" />\n");

    let mut geometry: HashMap<String, (f64, f64, f64, f64)> = HashMap::new();
    for (index, node) in page.nodes.iter().enumerate() {
        let parent = node.parent.as_deref().unwrap_or("1");
        let label = if node.label.is_empty() {
            node.id.as_str()
        } else {
            node.label.as_str()
        };
        let mut style = node_style(node)?;
        if let Some(fill) = &node.fill {
            style.push_str(&format!("fillColor={};", color_value(fill)?));
        }
        if let Some(stroke) = &node.stroke {
            style.push_str(&format!("strokeColor={};", color_value(stroke)?));
        }
        if let Some(color) = &node.font_color {
            style.push_str(&format!("fontColor={};", color_value(color)?));
        }
        if let Some(size) = node.font_size {
            if !size.is_finite() || size <= 0.0 {
                return Err(format!("drawio: page {number}: node {:?} has invalid fontSize", node.id));
            }
            style.push_str(&format!("fontSize={};", number_text(size)));
        }
        if let Some(raw) = &node.style {
            style.push_str(raw.trim_end_matches(';'));
            style.push(';');
        }
        let (default_w, default_h) = match node.shape.as_str() {
            "bpmn.event" => (40.0, 40.0),
            "bpmn.gateway" => (50.0, 50.0),
            "bpmn.task" => (120.0, 80.0),
            "bpmn.pool" => (600.0, 300.0),
            "bpmn.lane" => (600.0, 120.0),
            "uml.class" | "class" | "uml.interface" => (200.0, 120.0),
            _ => (160.0, 60.0),
        };
        let x = node.x.unwrap_or(40.0 + (index % 4) as f64 * 220.0);
        let y = node.y.unwrap_or(40.0 + (index / 4) as f64 * 120.0);
        let w = node.w.unwrap_or(default_w);
        let mut h = node.h.unwrap_or(default_h);
        let is_class = matches!(node.shape.as_str(), "uml.class" | "class" | "uml.interface");
        let has_compartments = !node.attributes.is_empty() || !node.methods.is_empty();
        let mut attr_h = 0.0;
        let mut method_h = 0.0;
        if is_class && has_compartments {
            attr_h = if node.attributes.is_empty() {
                0.0
            } else {
                18.0 * node.attributes.len() as f64 + 8.0
            };
            method_h = if node.methods.is_empty() {
                0.0
            } else {
                18.0 * node.methods.len() as f64 + 8.0
            };
            h = 26.0 + attr_h + method_h;
        }
        if ![x, y, w, h].iter().all(|value| value.is_finite()) || w <= 0.0 || h <= 0.0 {
            return Err(format!("drawio: page {number}: node {:?} has invalid geometry", node.id));
        }
        geometry.insert(node.id.clone(), (x, y, w, h));
        write_vertex(
            xml,
            &node.id,
            &drawio_label(label),
            &style,
            parent,
            x,
            y,
            w,
            h,
        );

        if is_class && has_compartments {
            let stroke = node.stroke.as_deref().unwrap_or("#000000");
            let mut child_style = String::from(
                "rect;whiteSpace=wrap;html=1;align=left;verticalAlign=top;spacingLeft=4;fillColor=none;",
            );
            child_style.push_str(&format!("strokeColor={};", color_value(stroke)?));
            if let Some(size) = node.font_size {
                child_style.push_str(&format!("fontSize={};", number_text(size)));
            }
            if attr_h > 0.0 {
                let id = format!("{}__attrs", node.id);
                if ids.contains(&id) {
                    return Err(format!("drawio: page {number}: generated id {id:?} collides with a node"));
                }
                write_vertex(
                    xml,
                    &id,
                    &node.attributes.join("<br>"),
                    &child_style,
                    &node.id,
                    0.0,
                    26.0,
                    w,
                    attr_h,
                );
            }
            if method_h > 0.0 {
                let id = format!("{}__methods", node.id);
                if ids.contains(&id) {
                    return Err(format!("drawio: page {number}: generated id {id:?} collides with a node"));
                }
                write_vertex(
                    xml,
                    &id,
                    &node.methods.join("<br>"),
                    &child_style,
                    &node.id,
                    0.0,
                    26.0 + attr_h,
                    w,
                    method_h,
                );
            }
        }
    }

    for (edge, id) in page.edges.iter().zip(edge_ids.iter()) {
        let mut style = String::from(
            "edgeStyle=orthogonalEdgeStyle;rounded=0;orthogonalLoop=1;jettySize=auto;html=1;",
        );
        match edge.style.as_deref() {
            Some("dashed") => style.push_str("dashed=1;"),
            Some("dotted") => style.push_str("dashed=1;dashPattern=1 4;"),
            Some("solid") | None => {}
            Some(raw) => {
                style.push_str(raw.trim_end_matches(';'));
                style.push(';');
            }
        }
        if let Some(color) = &edge.color {
            style.push_str(&format!("strokeColor={};", color_value(color)?));
        }
        if let Some(arrow) = &edge.arrow {
            style.push_str(
                &arrow_style(arrow, false)
                    .map_err(|error| format!("drawio: page {number}: edge {id:?}: {error}"))?,
            );
        }
        if let Some(arrow) = &edge.start_arrow {
            style.push_str(
                &arrow_style(arrow, true)
                    .map_err(|error| format!("drawio: page {number}: edge {id:?}: {error}"))?,
            );
        }
        let (mut exit_x, mut exit_y, mut entry_x, mut entry_y) =
            (edge.exit_x, edge.exit_y, edge.entry_x, edge.entry_y);
        if exit_x.is_none()
            && exit_y.is_none()
            && entry_x.is_none()
            && entry_y.is_none()
            && edge.from != edge.to
        {
            if let (Some((sx, sy)), Some((tx, ty))) = (
                absolute_center(&edge.from, &by_id, &geometry),
                absolute_center(&edge.to, &by_id, &geometry),
            ) {
                let dx = tx - sx;
                let dy = ty - sy;
                if dx.abs() >= dy.abs() {
                    if dx >= 0.0 {
                        exit_x = Some(1.0);
                        entry_x = Some(0.0);
                    } else {
                        exit_x = Some(0.0);
                        entry_x = Some(1.0);
                    }
                    exit_y = Some(0.5);
                    entry_y = Some(0.5);
                } else if dy >= 0.0 {
                    exit_y = Some(1.0);
                    entry_y = Some(0.0);
                    exit_x = Some(0.5);
                    entry_x = Some(0.5);
                } else {
                    exit_y = Some(0.0);
                    entry_y = Some(1.0);
                    exit_x = Some(0.5);
                    entry_x = Some(0.5);
                }
            }
        }
        if let (Some(x), Some(y)) = (exit_x, exit_y) {
            style.push_str(&format!(
                "exitX={};exitY={};exitDx=0;exitDy=0;",
                number_text(x),
                number_text(y)
            ));
        }
        if let (Some(x), Some(y)) = (entry_x, entry_y) {
            style.push_str(&format!(
                "entryX={};entryY={};entryDx=0;entryDy=0;",
                number_text(x),
                number_text(y)
            ));
        }
        writeln!(
            xml,
            "        <mxCell id=\"{}\" value=\"{}\" style=\"{}\" edge=\"1\" parent=\"1\" source=\"{}\" target=\"{}\">",
            xml_escape(id),
            xml_escape(&drawio_label(&edge.label)),
            xml_escape(&style),
            xml_escape(&edge.from),
            xml_escape(&edge.to)
        )
        .ok();
        xml.push_str("          <mxGeometry relative=\"1\" as=\"geometry\">\n");
        if !edge.points.is_empty() {
            xml.push_str("            <Array as=\"points\">\n");
            for point in &edge.points {
                if !point.x.is_finite() || !point.y.is_finite() {
                    return Err(format!("drawio: page {number}: edge {id:?} has invalid point"));
                }
                writeln!(
                    xml,
                    "              <mxPoint x=\"{}\" y=\"{}\" />",
                    number_text(point.x),
                    number_text(point.y)
                )
                .ok();
            }
            xml.push_str("            </Array>\n");
        }
        xml.push_str("          </mxGeometry>\n");
        xml.push_str("        </mxCell>\n");
    }

    xml.push_str("      </root>\n");
    xml.push_str("    </mxGraphModel>\n");
    xml.push_str("  </diagram>\n");
    Ok(())
}

/// Writes the `.drawio` XML and, unless it already exists, a Mermaid preview
/// next to the input spec (so package workspaces keep it under `temp/`).
fn write_drawio(source: &str, input: &Path) -> Result<Vec<u8>, String> {
    let spec: DrawioSpec =
        serde_json::from_str(source).map_err(|error| format!("drawio: invalid JSON: {error}"))?;
    let (xml, preview) = build_drawio(&spec)?;
    let preview_path = input.with_extension("mmd");
    if preview_path.exists() {
        eprintln!(
            "drawio: preview already exists, not overwritten: {}",
            preview_path.display()
        );
    } else {
        std::fs::write(&preview_path, preview)
            .map_err(|error| format!("drawio: cannot write {}: {error}", preview_path.display()))?;
    }
    Ok(xml.into_bytes())
}

#[cfg(test)]
mod drawio_tests {
    use super::*;

    fn spec(value: Value) -> DrawioSpec {
        serde_json::from_value(value).expect("valid drawio spec")
    }

    #[test]
    fn builds_vertices_edges_and_structural_cells() {
        let value = json!({
            "title": "Flow & <test>",
            "nodes": [
                {"id": "a", "label": "Start", "x": 10, "y": 20},
                {"id": "b", "label": "Done", "shape": "ellipse", "x": 300, "y": 20}
            ],
            "edges": [{"from": "a", "to": "b", "label": "next"}]
        });
        let (xml, mmd) = build_drawio(&spec(value)).unwrap();
        assert!(xml.contains("<mxCell id=\"0\" />"));
        assert!(xml.contains("<mxCell id=\"1\" parent=\"0\" />"));
        assert!(xml.contains("id=\"a\""));
        assert!(xml.contains("id=\"e1\""));
        assert!(xml.contains("source=\"a\" target=\"b\""));
        assert!(xml.contains("Flow &amp; &lt;test&gt;"));
        assert!(mmd.contains("flowchart LR"));
        assert!(mmd.contains("a -->|\"next\"| b"));
    }

    #[test]
    fn rejects_duplicate_and_unknown_references() {
        let duplicate = json!({
            "nodes": [{"id": "a", "label": "A"}, {"id": "a", "label": "B"}]
        });
        assert!(build_drawio(&spec(duplicate)).is_err());

        let unknown = json!({
            "nodes": [{"id": "a", "label": "A"}],
            "edges": [{"from": "a", "to": "missing"}]
        });
        assert!(build_drawio(&spec(unknown)).is_err());
    }

    #[test]
    fn writes_swimlane_parents_and_relative_geometry() {
        let value = json!({
            "nodes": [
                {"id": "lane", "label": "Lane", "shape": "swimlane", "x": 20, "y": 20, "w": 600, "h": 400},
                {"id": "child", "label": "Child", "parent": "lane", "x": 20, "y": 60}
            ]
        });
        let (xml, mmd) = build_drawio(&spec(value)).unwrap();
        assert!(xml.contains("style=\"swimlane;"));
        assert!(xml.contains("parent=\"lane\""));
        assert!(mmd.contains("subgraph lane[\"Lane\"]"));
    }

    #[test]
    fn builds_multiple_pages_with_names_sizes_and_shared_ids() {
        let value = json!({
            "title": "System",
            "pages": [
                {"name": "Context", "nodes": [{"id": "a", "label": "A"}]},
                {
                    "name": "Deploy",
                    "direction": "TD",
                    "width": 1200,
                    "height": 800,
                    "nodes": [
                        {"id": "a", "label": "A again"},
                        {"id": "b", "label": "B"}
                    ],
                    "edges": [{"from": "a", "to": "b"}]
                }
            ]
        });
        let (xml, mmd) = build_drawio(&spec(value)).unwrap();
        assert_eq!(xml.matches("<mxfile").count(), 1);
        assert_eq!(xml.matches("<mxGraphModel").count(), 2);
        assert!(xml.contains("<diagram id=\"page-1\" name=\"Context\">"));
        assert!(xml.contains("<diagram id=\"page-2\" name=\"Deploy\">"));
        assert!(xml.contains("pageWidth=\"1600\""));
        assert!(xml.contains("pageWidth=\"1200\""));
        assert!(mmd.contains("%% preview: page 1 of 2"));
        assert!(mmd.contains("flowchart LR"));
        assert!(!mmd.contains("flowchart TD"));
    }

    #[test]
    fn multi_page_spec_rejects_flat_graph_and_empty_pages() {
        let both = json!({
            "nodes": [{"id": "a"}],
            "pages": [{"nodes": [{"id": "b"}]}]
        });
        assert!(build_drawio(&spec(both)).is_err());

        let empty_page = json!({"pages": [{"nodes": []}]});
        assert!(build_drawio(&spec(empty_page)).is_err());

        let unnamed = json!({
            "title": "Root",
            "pages": [{"nodes": [{"id": "a"}]}, {"nodes": [{"id": "b"}]}]
        });
        let (xml, _) = build_drawio(&spec(unnamed)).unwrap();
        assert!(xml.contains("name=\"Root\""));
        assert!(xml.contains("name=\"Page 2\""));
    }

    #[test]
    fn multi_page_enforces_aggregate_limits() {
        let nodes: Vec<Value> = (0..600).map(|i| json!({"id": format!("n{i}")})).collect();
        let value = json!({"pages": [{"nodes": nodes.clone()}, {"nodes": nodes}]});
        let error = build_drawio(&spec(value)).unwrap_err();
        assert!(error.contains("too many nodes"), "{error}");
    }

    #[test]
    fn page_names_cannot_break_the_mermaid_preview() {
        let value = json!({
            "pages": [{
                "name": "A\nclick x\n%%{init: {}}%%",
                "nodes": [{"id": "a", "label": "A"}]
            }]
        });
        let (_, mmd) = build_drawio(&spec(value)).unwrap();
        assert!(mmd.contains("%% A click x"));
        assert!(!mmd.lines().any(|line| line.starts_with("click")));
        assert!(!mmd.lines().any(|line| line.starts_with("%%{")));
    }

    #[test]
    fn omitted_page_nodes_and_empty_flat_spec_use_clear_errors() {
        let omitted = json!({"pages": [{}]});
        let error = build_drawio(&spec(omitted)).unwrap_err();
        assert!(error.contains("page 1 has no nodes"), "{error}");

        let empty = json!({"nodes": []});
        let error = build_drawio(&spec(empty)).unwrap_err();
        assert!(error.contains("nodes must not be empty"), "{error}");
    }

    #[test]
    fn mermaid_preview_escapes_reserved_end_and_newlines() {
        let value = json!({
            "nodes": [
                {"id": "end", "label": "Line 1\nLine 2"},
                {"id": "next", "label": "Next"}
            ],
            "edges": [{"from": "end", "to": "next"}]
        });
        let (xml, mmd) = build_drawio(&spec(value)).unwrap();
        assert!(xml.contains("Line 1&lt;br&gt;Line 2"));
        assert!(mmd.contains("n_end[\"Line 1 Line 2\"]"));
        assert!(mmd.contains("n_end --> next"));
        assert!(!mmd.contains("  end[\""));
    }

    #[test]
    fn adds_icon_shapes_edge_points_and_auto_sides() {
        let value = json!({
            "nodes": [
                {"id": "a", "label": "A", "shape": "actor", "x": 20, "y": 20},
                {"id": "b", "label": "B", "shape": "document", "x": 400, "y": 20}
            ],
            "edges": [{
                "from": "a", "to": "b", "points": [{"x": 250, "y": 100}]
            }]
        });
        let (xml, _) = build_drawio(&spec(value)).unwrap();
        assert!(xml.contains("shape=umlActor;"));
        assert!(xml.contains("shape=document;"));
        assert!(xml.contains("exitX=1;exitY=0.5;"));
        assert!(xml.contains("entryX=0;entryY=0.5;"));
        assert!(xml.contains("<Array as=\"points\">"));
        assert!(xml.contains("<mxPoint x=\"250\" y=\"100\" />"));
    }

    #[test]
    fn writes_bpmn_stencils_for_tasks_events_and_gateways() {
        let value = json!({
            "nodes": [
                {"id": "start", "shape": "bpmn.event", "eventType": "start"},
                {"id": "task", "shape": "bpmn.task", "taskMarker": "user",
                 "x": 120, "y": 20},
                {"id": "gw", "shape": "bpmn.gateway", "gatewayType": "exclusive",
                 "x": 300, "y": 20},
                {"id": "timer", "shape": "bpmn.gateway", "gatewayType": "event",
                 "eventSymbol": "timer", "x": 420, "y": 20},
                {"id": "end", "shape": "bpmn.event", "eventType": "end",
                 "x": 540, "y": 20}
            ],
            "edges": [{"from": "start", "to": "task"}]
        });
        let (xml, _) = build_drawio(&spec(value)).unwrap();
        assert!(xml.contains("shape=mxgraph.bpmn.event;"));
        assert!(xml.contains("outline=standard;symbol=general;"));
        assert!(xml.contains("outline=end;symbol=general;"));
        assert!(xml.contains("shape=mxgraph.bpmn.task2;"));
        assert!(xml.contains("taskMarker=user;"));
        assert!(xml.contains("shape=mxgraph.bpmn.gateway2;"));
        assert!(xml.contains("gwType=exclusive;"));
        assert!(xml.contains("gwType=event;outline=eventInt;symbol=timer;"));
    }

    #[test]
    fn writes_uml_class_compartments_and_relationship_markers() {
        let value = json!({
            "nodes": [
                {"id": "User", "label": "User", "shape": "uml.class",
                 "attributes": ["+ id: int", "+ name: string"],
                 "methods": ["+ login(): void"], "x": 20, "y": 20},
                {"id": "Admin", "label": "Admin", "shape": "uml.class",
                 "x": 300, "y": 20}
            ],
            "edges": [{
                "from": "Admin", "to": "User", "arrow": "hollowTriangle",
                "startArrow": "hollowDiamond"
            }]
        });
        let (xml, _) = build_drawio(&spec(value)).unwrap();
        assert!(xml.contains("id=\"User__attrs\""));
        assert!(xml.contains("id=\"User__methods\""));
        assert!(xml.contains("+ id: int&lt;br&gt;+ name: string"));
        assert!(xml.contains("endArrow=block;endFill=0;"));
        assert!(xml.contains("startArrow=diamond;startFill=0;"));
    }

    #[test]
    fn decision_shape_matches_diamond() {
        let value = json!({
            "nodes": [{"id": "d", "label": "Check?", "shape": "decision"}]
        });
        let (xml, _) = build_drawio(&spec(value)).unwrap();
        assert!(xml.contains("style=\"rhombus;whiteSpace=wrap;html=1;\""));
    }

    #[test]
    fn bpmn_lane_children_survive_preview() {
        let value = json!({
            "nodes": [
                {"id": "pool", "label": "Pool", "shape": "bpmn.pool",
                 "x": 0, "y": 0, "w": 600, "h": 300},
                {"id": "lane", "label": "Lane", "shape": "bpmn.lane",
                 "parent": "pool", "x": 0, "y": 40, "w": 600, "h": 200},
                {"id": "task", "label": "Task", "shape": "bpmn.task",
                 "parent": "lane", "x": 20, "y": 80}
            ]
        });
        let (_, mmd) = build_drawio(&spec(value)).unwrap();
        assert!(mmd.contains("subgraph pool[\"Pool\"]"));
        assert!(mmd.contains("subgraph lane[\"Lane\"]"));
        assert!(mmd.contains("task[\"Task\"]"));
    }

    #[test]
    fn drawio_preview_never_overwrites_existing_file() {
        let dir =
            std::env::temp_dir().join(format!("diagram-render-preview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("diagram.json");
        let preview = dir.join("diagram.mmd");
        std::fs::write(&preview, "user authored").unwrap();
        let source = json!({
            "nodes": [{"id": "a", "label": "A"}]
        })
        .to_string();
        write_drawio(&source, &input).unwrap();
        assert_eq!(std::fs::read_to_string(&preview).unwrap(), "user authored");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
