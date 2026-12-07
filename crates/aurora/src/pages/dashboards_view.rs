//! Markup of the declarative dashboard pages (see `dashboards.rs`). Every
//! value is escaped by maud, and nothing here builds script or style from a
//! definition: the charts are SVG shapes with numbers in attributes.

use aurora_store::dashboards::eval::{ChartData, CountData, Data, Point, TableData, WidgetResult};
use maud::{Markup, html};
use serde_json::Value;

use super::dashboards::{ListData, ViewData};
use super::forms::empty_box;
use super::time::{utc_iso, utc_text};
use super::view::{Frame, cost_text, count_text, duration_text, layout};

pub fn list_page(data: &ListData) -> Markup {
    let mut frame = Frame::new("Dashboards", "dashboards");
    frame.user = Some(&data.user);
    layout(
        &frame,
        html! {
            section.page {
                h1 { "Dashboards" }
                p.hint {
                    "A dashboard is a definition: a list of widgets, each a query over issues or "
                    "runs shown as a number, a chart or a table. "
                    "The built-in " a href="/dashboard" { "live view of the agents" } " is separate."
                }
                @if data.dashboards.is_empty() {
                    (empty_box(html! {
                        "No dashboards are defined yet. Save a definition through the API "
                        "(POST /api/v1/dashboards); docs/dashboards.md describes the format."
                    }))
                } @else {
                    ul.dash-index {
                        @for d in &data.dashboards {
                            li {
                                a href={ "/dashboards/" (d.name) } { (d.title) }
                                " "
                                span.meta {
                                    (d.widgets) @if d.widgets == 1 { " widget" } @else { " widgets" }
                                }
                                @if let Some(extension) = &d.extension {
                                    " "
                                    span.badge data-variant="secondary" { "from extension " (extension) }
                                }
                                @if !d.description.is_empty() {
                                    p.hint { (d.description) }
                                }
                            }
                        }
                    }
                }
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
            section.page {
                nav.breadcrumb.crumbs aria-label="Breadcrumb" {
                    ol {
                        li { a href="/dashboards" { "Dashboards" } }
                        li aria-hidden="true" { "\u{a0}/\u{a0}" }
                        li { span aria-current="page" { (data.title) } }
                    }
                }
                h1 { (data.title) }
                @if !data.description.is_empty() {
                    p.hint { (data.description) }
                }
                p.meta {
                    "As of "
                    time datetime=(utc_iso(data.now)) { (utc_text(data.now)) }
                    ". Reload the page for newer numbers."
                    @if let Some(extension) = &data.extension {
                        " Shipped by the extension " (extension) "."
                    }
                }
                @if let Some(error) = &data.error {
                    div.alert data-variant="destructive" role="alert" { section { (error) } }
                } @else {
                    div.widgets {
                        @for widget in &data.widgets {
                            (widget_box(widget))
                        }
                    }
                }
            }
        },
    )
}

fn widget_box(widget: &WidgetResult) -> Markup {
    html! {
        section.widget.(format!("widget-{}", widget.width)) data-type=(widget.kind) {
            h2 { (widget.title) }
            @if let Some(error) = &widget.error {
                div.alert data-variant="destructive" role="alert" {
                    section { "This widget cannot be shown: " (error) }
                }
            } @else {
                @match &widget.data {
                    Some(Data::Count(count)) => (count_view(count, widget.source)),
                    Some(Data::Chart(chart)) => (chart_view(chart, &widget.title)),
                    Some(Data::Table(table)) => (table_view(table)),
                    None => (empty_box(html! { "Nothing to show." })),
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
        p.meta {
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

const WIDTH: i64 = 560;
const ROW: i64 = 24;
const LABEL_WIDTH: i64 = 170;
const VALUE_WIDTH: i64 = 90;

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
        return html! { p.empty { "Nothing matches." } };
    }
    let most = chart
        .points
        .iter()
        .filter_map(|p| p.value)
        .max()
        .unwrap_or(0)
        .max(1);
    let seen = chart.points.iter().filter_map(|p| p.value).sum::<i64>();
    let summary = format!(
        "{title}: {} points, largest {}.",
        chart.points.len(),
        value_text(chart.unit, most)
    );
    html! {
        @if chart.group_by == "field" {
            (rows_chart(chart, most, &summary))
        } @else {
            (time_chart(chart, most, &summary))
        }
        @if seen == 0 && chart.points.iter().all(|p| p.value.is_none()) {
            p.empty { "Nothing was reported in this time." }
        }
        @if chart.truncated {
            p.meta { "Only the largest groups are shown." }
        }
    }
}

/// One bar per group, sideways, with the name before it and the value after.
fn rows_chart(chart: &ChartData, most: i64, summary: &str) -> Markup {
    let height = i64::try_from(chart.points.len()).unwrap_or(1) * ROW + 4;
    let room = WIDTH - LABEL_WIDTH - VALUE_WIDTH;
    html! {
        svg.chart role="img" aria-label=(summary)
            viewBox={ "0 0 " (WIDTH) " " (height) } preserveAspectRatio="xMidYMid meet" {
            @for (index, point) in chart.points.iter().enumerate() {
                @let y = i64::try_from(index).unwrap_or(0) * ROW + 2;
                @let length = point.value.map_or(0, |v| (v * room / most).max(i64::from(v > 0)));
                g {
                    title { (point.label) ": " (point_text(chart.unit, point)) }
                    text.chart-label x="0" y=(y + 15) { (shorten(&point.label, 28)) }
                    @if point.value.is_some() {
                        rect.bar-ok x=(LABEL_WIDTH) y=(y + 3) width=(length) height=(ROW - 8) {}
                    } @else {
                        rect.bar-none x=(LABEL_WIDTH) y=(y + ROW / 2) width="2" height="1" {}
                    }
                    text.chart-label x=(LABEL_WIDTH + length + 6) y=(y + 15) {
                        (point_text(chart.unit, point))
                    }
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
    const HEIGHT: i64 = 150;
    const FOOT: i64 = 16;
    let count = i64::try_from(chart.points.len()).unwrap_or(1).max(1);
    let slot = (WIDTH / count).max(1);
    let bar = (slot - 3).max(1);
    let base = HEIGHT - FOOT;
    let plot = base - 14;
    let first = chart.points.first().map_or("", |p| p.label.as_str());
    let last = chart.points.last().map_or("", |p| p.label.as_str());
    html! {
        svg.chart role="img" aria-label=(summary)
            viewBox={ "0 0 " (WIDTH) " " (HEIGHT) } preserveAspectRatio="xMidYMid meet" {
            text.chart-label x="0" y="10" { (value_text(chart.unit, most)) }
            line.chart-axis x1="0" y1=(base) x2=(WIDTH) y2=(base) {}
            @for (index, point) in chart.points.iter().enumerate() {
                @let x = i64::try_from(index).unwrap_or(0) * slot + 1;
                @let height = point.value.map_or(0, |v| (v * plot / most).max(i64::from(v > 0)));
                g {
                    title { (short_label(chart.group_by, &point.label)) ": " (point_text(chart.unit, point)) }
                    @if height > 0 {
                        rect.bar-ok x=(x) y=(base - height) width=(bar) height=(height) {}
                    } @else {
                        rect.bar-none x=(x) y=(base - 1) width=(bar) height="1" {}
                    }
                }
            }
            text.chart-label x="0" y=(HEIGHT - 2) { (short_label(chart.group_by, first)) }
            text.chart-label.chart-end x=(WIDTH) y=(HEIGHT - 2) text-anchor="end" {
                (short_label(chart.group_by, last))
            }
        }
    }
}

fn table_view(table: &TableData) -> Markup {
    if table.rows.is_empty() {
        return html! { p.empty { "Nothing matches." } };
    }
    html! {
        div.table-wrap {
            table.widget-table {
                thead {
                    tr {
                        @for column in &table.columns {
                            th scope="col" { (column.name.replace('_', " ")) }
                        }
                    }
                }
                tbody {
                    @for row in &table.rows {
                        tr {
                            @for (cell, column) in row.iter().zip(&table.columns) {
                                td { (cell_view(cell, column.kind)) }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn cell_view(cell: &Value, kind: &str) -> Markup {
    if cell.is_null() {
        return html! {
            @if kind == "cost" { span.meta { "not reported" } } @else { span.meta { "\u{2013}" } }
        };
    }
    match (kind, cell) {
        ("issue", Value::String(issue)) => match issue.rsplit_once('-') {
            Some((project, number)) if number.parse::<i64>().is_ok() => html! {
                a href={ "/p/" (project) "/" (number) } { (issue) }
            },
            _ => html! { (issue) },
        },
        ("run", Value::Object(run)) => {
            let id = run.get("id").and_then(Value::as_i64);
            let project = run.get("project").and_then(Value::as_str);
            match (project, id) {
                (Some(project), Some(id)) => html! {
                    a href={ "/p/" (project) "/runs/" (id) } { "#" (id) }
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
