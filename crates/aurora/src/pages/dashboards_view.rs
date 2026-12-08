//! Markup of the declarative dashboard pages (see `dashboards.rs`). Every
//! value is escaped by maud, and nothing here builds script or style from a
//! definition: the charts are SVG shapes with numbers in attributes.

use aurora_store::dashboards::Shape;
use aurora_store::dashboards::eval::{ChartData, CountData, Data, Point, TableData, WidgetResult};
use maud::{Markup, html};
use serde_json::Value;

use super::dashboard_view::{ICON_DASHBOARDS, ICON_DOLLAR, ICON_GAUGE, mark, meter, quiet};
use super::dashboards::{ListData, ViewData};
use super::listing;
use super::shell;
use super::time::{utc_iso, utc_text};
use super::view::{Frame, cost_text, count_text, duration_text, layout};

const ICON_CHART: &str = "M4 20h16 M7 16v-5 M12 16V6 M17 16v-8";
const ICON_TABLE: &str = "M3 4h18v16H3z M3 10h18 M3 15h18 M9 10v10";
const ICON_HASH: &str = "M5 9h14 M5 15h14 M10 4 8 20 M16 4l-2 16";
const ICON_REFRESH: &str =
    "M20 11a8 8 0 0 0-14.6-4.5L4 8 M4 4v4h4 M4 13a8 8 0 0 0 14.6 4.5L20 16 M20 20v-4h-4";
const ICON_CODE: &str = "M8 7l-5 5 5 5 M16 7l5 5-5 5";
const ICON_EXTENSION: &str = "M9 3h6v3a2 2 0 1 0 4 0V3h2v6h-3a2 2 0 1 0 0 4h3v8H3V9h6";
const ICON_BACK: &str = "M15 18l-6-6 6-6";

/// The example in "How to add one".
const EXAMPLE: &str = r#"POST /api/v1/dashboards
{
  "name": "agent-load",
  "title": "Agent load",
  "widgets": [
    { "title": "Runs this week", "type": "count", "source": "runs",
      "window": { "field": "finished", "last": "7d" } },
    { "title": "Cost per agent", "type": "chart", "source": "runs",
      "metric": "cost", "group_by": "agent",
      "window": { "field": "finished", "last": "7d" } }
  ]
}"#;

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A picture of a dashboard's layout: its widgets in rows of six units, each
/// drawn as what it shows. Only the first rows fit in the card.
fn thumbnail(shapes: &[Shape]) -> Markup {
    const UNIT: i64 = 50;
    const GAP: i64 = 6;
    const ROOM: i64 = 112;
    let span = |width: &str| match width {
        "third" => 2,
        "half" => 3,
        _ => 6,
    };
    let tall = |kind: &str| match kind {
        "chart" => 42,
        "table" => 32,
        _ => 26,
    };
    // (column, row top, units, height, kind)
    let mut placed = Vec::new();
    let (mut column, mut top, mut row_height) = (0, 0, 0);
    for shape in shapes {
        let units = span(shape.width);
        if column + units > 6 {
            top += row_height + GAP;
            column = 0;
            row_height = 0;
        }
        let height = tall(shape.kind);
        if top + height > ROOM {
            break;
        }
        placed.push((column, top, units, height, shape.kind));
        column += units;
        row_height = row_height.max(height);
    }
    html! {
        svg.dash-thumb-art viewBox={ "0 0 " (6 * UNIT - GAP) " " (ROOM) }
            preserveAspectRatio="xMidYMin meet" aria-hidden="true" focusable="false" {
            @for (column, y, units, height, kind) in placed {
                @let x = column * UNIT;
                @let width = units * UNIT - GAP;
                rect.dash-thumb-box x=(x) y=(y) width=(width) height=(height) rx="4" {}
                @if kind == "chart" {
                    @for (i, part) in [5, 8, 6, 10, 7, 9].iter().enumerate() {
                        @let step = (width - 16) / 6;
                        @let bar = part * (height - 12) / 10;
                        rect.dash-thumb-bar x=(x + 8 + i64::try_from(i).unwrap_or(0) * step)
                            y=(y + height - 6 - bar) width=(step - 3) height=(bar) rx="1" {}
                    }
                } @else if kind == "table" {
                    @for line in 1..=2 {
                        line.dash-thumb-line x1=(x + 8) y1=(y + line * 10 + 2)
                            x2=(x + width - 8) y2=(y + line * 10 + 2) {}
                    }
                } @else {
                    rect.dash-thumb-num x=(x + 8) y=(y + 9) width=(width * 2 / 5) height="8" rx="2" {}
                }
            }
        }
    }
}

fn shapes_words(shapes: &[Shape]) -> Markup {
    let count = |kind: &str| shapes.iter().filter(|s| s.kind == kind).count();
    let (numbers, charts, tables) = (count("count"), count("chart"), count("table"));
    html! {
        @if numbers > 0 { span { (shell::icon(ICON_HASH)) (plural(numbers, "number", "numbers")) } }
        @if charts > 0 { span { (shell::icon(ICON_CHART)) (plural(charts, "chart", "charts")) } }
        @if tables > 0 { span { (shell::icon(ICON_TABLE)) (plural(tables, "table", "tables")) } }
    }
}

/// The live dashboard's own card, first in the list.
fn live_card() -> Markup {
    let shapes = [
        Shape {
            kind: "count",
            width: "third",
        },
        Shape {
            kind: "count",
            width: "third",
        },
        Shape {
            kind: "count",
            width: "third",
        },
        Shape {
            kind: "table",
            width: "half",
        },
        Shape {
            kind: "chart",
            width: "half",
        },
    ];
    html! {
        li.card.dash-board-card.dash-live-card {
            div.dash-thumb { (thumbnail(&shapes)) }
            div.dash-board-body {
                h2 {
                    a href="/dashboard" { "Dashboard" }
                    span.badge data-variant="secondary" { span.dash-pulse aria-hidden="true" {} "live" }
                }
                p { "What the agents are doing right now: running, waiting, ended and what it cost. Built in." }
            }
        }
    }
}

fn how_dialog() -> Markup {
    let inner = html! {
        section {
            pre.dash-example #dash-example { (EXAMPLE) }
            p.dash-sub { "Every widget, field and option is described in docs/dashboards.md." }
        }
        footer {
            button.btn data-variant="outline" type="button" data-action="copy-text" data-copy="dash-example" {
                (shell::icon(listing::ICON_COPY)) "Copy the example"
            }
            button.btn type="button" data-action="close-dialog" { "Done" }
        }
    };
    html! {
        dialog.dialog.dash-how #dash-how aria-labelledby="dash-how-title" aria-describedby="dash-how-about" {
            div {
                (listing::dialog_parts("dash-how", "Add a dashboard",
                    "Send a definition to the API. It is checked first, and a mistake is refused with where it is.",
                    inner))
            }
        }
    }
}

fn how_button(variant: &str) -> Markup {
    html! {
        button.btn data-variant=(variant) type="button" data-action="open-dialog" data-dialog="dash-how"
            aria-controls="dash-how" {
            (shell::icon(ICON_CODE)) "How to add one"
        }
    }
}

pub fn list_page(data: &ListData) -> Markup {
    let mut frame = Frame::new("Dashboards", "dashboards");
    frame.user = Some(&data.user);
    let summary = if data.dashboards.is_empty() {
        "Numbers, charts and tables over issues and runs".to_string()
    } else {
        format!(
            "{} \u{b7} numbers, charts and tables over issues and runs",
            plural(data.dashboards.len(), "dashboard", "dashboards")
        )
    };
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.dashboards-page {
                (listing::head("Dashboards", Some(html! { (summary) }), html! {
                    @if !data.dashboards.is_empty() { (how_button("outline")) }
                }))
                @if data.dashboards.is_empty() {
                    div.empty {
                        header {
                            figure { (shell::icon(ICON_DASHBOARDS)) }
                            h2 { "No dashboards yet." }
                            p {
                                "A dashboard is a short definition: a list of numbers, charts and "
                                "tables. People and extensions add them through the API."
                            }
                        }
                        section {
                            (how_button("primary"))
                            a.btn data-variant="outline" href="/dashboard" {
                                (shell::icon(ICON_GAUGE)) "Open the live dashboard"
                            }
                        }
                    }
                } @else {
                    ul.dash-boards {
                        (live_card())
                        @for d in &data.dashboards {
                            li.card.dash-board-card {
                                div.dash-thumb { (thumbnail(&d.shapes)) }
                                div.dash-board-body {
                                    h2 {
                                        a href={ "/dashboards/" (d.name) } { (d.title) }
                                        @if let Some(extension) = &d.extension {
                                            span.badge data-variant="outline" title={ "From the extension " (extension) } {
                                                (shell::icon(ICON_EXTENSION)) (extension)
                                            }
                                        }
                                    }
                                    @if !d.description.is_empty() { p { (d.description) } }
                                    footer {
                                        span.sr-only { (plural(d.widgets, "widget", "widgets")) ": " }
                                        (shapes_words(&d.shapes))
                                    }
                                }
                            }
                        }
                    }
                }
                (how_dialog())
            }
        },
    )
}

pub fn view_page(page: &ViewData) -> Markup {
    let data = &page.data;
    let mut frame = Frame::new(&data.title, "dashboards");
    frame.user = Some(&page.user);
    layout(
        &frame,
        html! {
            section.page.projects-page.dashboard-view {
                a.dash-back href="/dashboards" { (shell::icon(ICON_BACK)) "Dashboards" }
                (listing::head(&data.title, Some(html! {
                    @if !data.description.is_empty() { (data.description) " \u{b7} " }
                    "as of " time datetime=(utc_iso(data.now)) { (utc_text(data.now)) }
                    @if let Some(extension) = &data.extension {
                        " \u{b7} from the extension " (extension)
                    }
                }), html! {
                    a.btn data-variant="outline" href={ "/dashboards/" (data.name) } {
                        (shell::icon(ICON_REFRESH)) "Refresh"
                    }
                    div.dropdown-menu {
                        button.btn data-variant="outline" data-size="icon" type="button" id="dash-more-trigger"
                            aria-haspopup="menu" aria-controls="dash-more" aria-expanded="false" {
                            (shell::icon(listing::ICON_MORE)) span.sr-only { "More" }
                        }
                        div #dash-more-popover data-popover aria-hidden="true" data-align="end" {
                            div role="menu" #dash-more aria-labelledby="dash-more-trigger" {
                                a role="menuitem" href={ "/api/v1/dashboards/" (data.name) } {
                                    (shell::icon(ICON_CODE)) "Open the definition"
                                }
                                a role="menuitem" href={ "/api/v1/dashboards/" (data.name) "/data" } {
                                    (shell::icon(ICON_TABLE)) "Open the numbers as JSON"
                                }
                            }
                        }
                    }
                }))
                @if let Some(error) = &data.error {
                    div.alert data-variant="destructive" role="alert" {
                        (shell::icon(listing::ICON_WARN))
                        h2 { "This dashboard cannot be shown" }
                        section { (error) }
                    }
                } @else {
                    div.dash-widgets {
                        @for widget in &data.widgets {
                            (widget_box(widget))
                        }
                    }
                }
            }
        },
    )
}

/// The coloured mark of a widget: what it counts or shows.
fn widget_mark(widget: &WidgetResult) -> Markup {
    let metric = match &widget.data {
        Some(Data::Count(count)) => count.metric,
        Some(Data::Chart(chart)) => chart.metric,
        _ => "count",
    };
    let (hue, icon) = match (widget.kind, metric) {
        (_, "cost") => (4, ICON_DOLLAR),
        (_, "duration" | "avg_duration") => (2, listing::ICON_CLOCK),
        (_, "input_tokens" | "output_tokens") => (5, listing::ICON_BRAIN),
        ("table", _) => (3, ICON_TABLE),
        ("chart", _) => (0, ICON_CHART),
        _ if widget.source == "runs" => (0, listing::ICON_PLAY),
        _ => (1, ICON_HASH),
    };
    mark(hue, icon)
}

fn widget_box(widget: &WidgetResult) -> Markup {
    html! {
        section.card.dash-widget data-width=(widget.width) data-type=(widget.kind) {
            header {
                h2 { (widget.title) }
                (widget_mark(widget))
            }
            section {
                @if let Some(error) = &widget.error {
                    div.alert data-variant="destructive" role="alert" {
                        (shell::icon(listing::ICON_WARN))
                        h2 { "This widget cannot be shown" }
                        section { (error) }
                    }
                } @else {
                    @match &widget.data {
                        Some(Data::Count(count)) => (count_view(count, widget.source)),
                        Some(Data::Chart(chart)) => (chart_view(chart, &widget.title)),
                        Some(Data::Table(table)) => (table_view(table)),
                        None => (quiet(ICON_HASH, html! { "Nothing to show." })),
                    }
                }
            }
        }
    }
}

/// A number in the unit its metric is measured in.
fn value_text(unit: &str, value: i64) -> String {
    match unit {
        "usd_micros" => cost_text(value),
        "ms" => duration_text(value),
        "tokens" => format!("{} tokens", count_text(value)),
        _ => count_text(value),
    }
}

fn count_view(count: &CountData, source: &str) -> Markup {
    let partial = count.value.is_some() && count.reported < count.rows;
    html! {
        @if let Some(value) = count.value {
            p.widget-value { (value_text(count.unit, value)) }
        } @else {
            p.widget-value.not-reported { "not reported" }
        }
        p.dash-sub {
            @if count.metric == "count" {
                (source)
            } @else {
                (count.metric.replace('_', " "))
                @if partial {
                    ": " (count.reported) " of " (count.rows) " " (source) " reported it"
                } @else if count.value.is_none() {
                    ": none of " (count.rows) " " (source) " reported it"
                }
            }
        }
    }
}

fn shorten(text: &str, most: usize) -> String {
    if text.chars().count() <= most {
        return text.to_string();
    }
    let mut short: String = text.chars().take(most.saturating_sub(1)).collect();
    short.push('\u{2026}');
    short
}

fn chart_view(chart: &ChartData, title: &str) -> Markup {
    if chart.points.is_empty() {
        return quiet(ICON_CHART, html! { "Nothing matches." });
    }
    let most = chart
        .points
        .iter()
        .filter_map(|p| p.value)
        .max()
        .unwrap_or(0)
        .max(1);
    let summary = format!(
        "{title}: {} points, largest {}.",
        chart.points.len(),
        value_text(chart.unit, most)
    );
    html! {
        @if chart.points.iter().all(|p| p.value.is_none()) {
            (quiet(ICON_CHART, html! { "Nothing was reported in this time." }))
        } @else if chart.group_by == "field" {
            (rows_chart(chart, most, &summary))
        } @else {
            (time_chart(chart, most, &summary))
        }
        @if chart.truncated {
            p.dash-sub { "Only the largest groups are shown." }
        }
    }
}

/// One bar per group: the name, the bar, the value.
fn rows_chart(chart: &ChartData, most: i64, summary: &str) -> Markup {
    html! {
        ul.dash-hbars role="img" aria-label=(summary) {
            @for point in &chart.points {
                li title={ (point.label) ": " (point_text(chart.unit, point)) } {
                    span.dash-hbar-label { (shorten(&point.label, 28)) }
                    (meter(&[(point.value.unwrap_or(0), "dash-bar")], most, &point.label))
                    span.dash-hbar-value { (point_text(chart.unit, point)) }
                }
            }
        }
    }
}

fn point_text(unit: &str, point: &Point) -> String {
    point
        .value
        .map_or_else(|| "not reported".to_string(), |v| value_text(unit, v))
}

/// An hour or a day of the label (`2024-10-04T09:00:00Z`): `10-04 09:00`, `2024-10-04`.
fn short_label(group_by: &str, label: &str) -> String {
    if group_by == "hour" && label.len() >= 16 {
        format!("{} {}", &label[5..10], &label[11..16])
    } else {
        label.to_string()
    }
}

/// One column per hour or day, oldest first.
fn time_chart(chart: &ChartData, most: i64, summary: &str) -> Markup {
    const WIDTH: i64 = 560;
    const HEIGHT: i64 = 170;
    const FOOT: i64 = 20;
    const TOP: i64 = 12;
    let count = i64::try_from(chart.points.len()).unwrap_or(1).max(1);
    let slot = (WIDTH / count).max(1);
    let bar = (slot * 3 / 4).max(1);
    let base = HEIGHT - FOOT;
    let plot = base - TOP;
    let first = chart.points.first().map_or("", |p| p.label.as_str());
    let last = chart.points.last().map_or("", |p| p.label.as_str());
    html! {
        svg.dash-chart role="img" aria-label=(summary) viewBox={ "0 0 " (WIDTH) " " (HEIGHT) } {
            @for step in 0..=2 {
                @let y = base - plot * step / 2;
                line.dash-grid x1="0" y1=(y) x2=(WIDTH) y2=(y) {}
            }
            text.dash-axis x="0" y="9" { (value_text(chart.unit, most)) }
            @for (index, point) in chart.points.iter().enumerate() {
                @let x = i64::try_from(index).unwrap_or(0) * slot + (slot - bar) / 2;
                @let height = point.value.map_or(0, |v| (v * plot / most).max(i64::from(v > 0)));
                g {
                    title { (short_label(chart.group_by, &point.label)) ": " (point_text(chart.unit, point)) }
                    rect.dash-hit x=(x - (slot - bar) / 2) y="0" width=(slot) height=(base) {}
                    @if height > 0 {
                        rect.dash-bar x=(x) y=(base - height) width=(bar) height=(height) rx="2" {}
                    }
                }
            }
            text.dash-axis x="0" y=(HEIGHT - 4) { (short_label(chart.group_by, first)) }
            text.dash-axis x=(WIDTH) y=(HEIGHT - 4) text-anchor="end" {
                (short_label(chart.group_by, last))
            }
        }
    }
}

fn table_view(table: &TableData) -> Markup {
    if table.rows.is_empty() {
        return quiet(ICON_TABLE, html! { "Nothing matches." });
    }
    html! {
        div.dash-table {
            table.table {
                thead {
                    tr {
                        @for column in &table.columns {
                            th scope="col" data-kind=(column.kind) { (capital(&column.name.replace('_', " "))) }
                        }
                    }
                }
                tbody {
                    @for row in &table.rows {
                        tr {
                            @for (cell, column) in row.iter().zip(&table.columns) {
                                td data-kind=(column.kind) { (cell_view(cell, column.kind)) }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn capital(words: &str) -> String {
    let mut chars = words.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn cell_view(cell: &Value, kind: &str) -> Markup {
    if cell.is_null() {
        return html! {
            @if kind == "cost" { span.not-reported { "not reported" } } @else { span.not-reported { "\u{2013}" } }
        };
    }
    match (kind, cell) {
        ("issue", Value::String(issue)) => match issue.rsplit_once('-') {
            Some((project, number)) if number.parse::<i64>().is_ok() => html! {
                a.dash-key href={ "/p/" (project) "/" (number) } { (issue) }
            },
            _ => html! { (issue) },
        },
        ("run", Value::Object(run)) => {
            let id = run.get("id").and_then(Value::as_i64);
            let project = run.get("project").and_then(Value::as_str);
            match (project, id) {
                (Some(project), Some(id)) => html! {
                    a.dash-key href={ "/p/" (project) "/runs/" (id) } { "#" (id) }
                },
                _ => html! {},
            }
        }
        ("time", Value::Number(millis)) => match millis.as_i64() {
            Some(millis) => html! {
                time datetime=(utc_iso(millis)) { (utc_text(millis)) }
            },
            None => html! {},
        },
        ("duration", Value::Number(ms)) => html! { (duration_text(ms.as_i64().unwrap_or(0))) },
        ("cost", Value::Number(micros)) => html! { (cost_text(micros.as_i64().unwrap_or(0))) },
        ("number", Value::Number(n)) => html! { (count_text(n.as_i64().unwrap_or(0))) },
        (_, Value::String(text)) => html! { (text) },
        (_, other) => html! { (other.to_string()) },
    }
}
