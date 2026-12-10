//! Mermaid charts drawn in text cells, where the terminal cannot draw
//! pictures: a gantt, an `xychart-beta` (bars and lines) or a pie. Pele,
//! which draws them as pictures elsewhere, reads them here too, so both
//! say the same; its reading, a gantt's times resolved as its picture
//! resolves them, is laid out at each width. Other diagrams show their
//! source, as before.
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex},
};

use ratatui::text::Line;
use serde::Deserialize;

/// A chart as Pele read it.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Chart {
    Gantt(Gantt),
    Xy(Xy),
    Pie(Pie),
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Gantt {
    pub title: String,
    pub tasks: Vec<Task>,
}

/// A gantt's step, its times in milliseconds; none where Pele found no
/// time for it, as when it comes after a step that is not there.
#[derive(Debug, Deserialize, PartialEq)]
pub struct Task {
    pub name: String,
    pub section: String,
    pub start: Option<f64>,
    pub end: Option<f64>,
    pub done: bool,
    pub active: bool,
    pub crit: bool,
    pub milestone: bool,
    /// A mark across the whole chart at its time, not a row.
    pub vert: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Xy {
    pub title: String,
    pub horizontal: bool,
    pub x_title: String,
    /// What each value stands for, along the x axis.
    pub labels: Vec<String>,
    pub y_title: String,
    pub min: f64,
    pub max: f64,
    pub plots: Vec<Plot>,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Plot {
    pub line: bool,
    pub title: String,
    pub values: Vec<f64>,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Pie {
    pub title: String,
    pub show_data: bool,
    pub slices: Vec<(String, f64)>,
}

/// Whether a Mermaid diagram is a chart drawn in text, by its first
/// line, past comments and its front matter; none until that line is
/// there.
pub fn is_chart(source: &str) -> Option<bool> {
    let mut lines = source.lines().map(str::trim);
    let mut front = false;
    for line in lines.by_ref() {
        match line {
            "---" => front = !front,
            _ if front || line.is_empty() || line.starts_with("%%") => {}
            line => {
                let kind = line.split_whitespace().next().unwrap_or_default();
                return Some(matches!(kind, "gantt" | "pie" | "xychart-beta" | "xychart"));
            }
        }
    }
    None
}

/// Pele's reading of a chart, as [`Chart`] holds it.
const READ: &str = r#"(() => {
  const d = pele.parse(SOURCE);
  const text = (s) => (s ?? "").trim();
  switch (d.type) {
    case "gantt":
      return JSON.stringify({ gantt: {
        title: text(d.title),
        tasks: d.getTasks(Date.now()).map((t) => ({
          name: text(t.task), section: text(t.section),
          start: +t.startTime, end: +(t.renderEndTime ?? t.endTime),
          done: t.done, active: t.active, crit: t.crit,
          milestone: t.milestone, vert: t.vert,
        })),
      } });
    case "xychart": {
      const x = d.xAxis;
      return JSON.stringify({ xy: {
        title: text(d.title), horizontal: d.orientation === "horizontal",
        x_title: text(x.title),
        labels: x.type === "band" ? x.categories : (d.plots[0]?.data ?? []).map(([k]) => k),
        y_title: text(d.yAxis.title), min: d.yAxis.min, max: d.yAxis.max,
        plots: d.plots.map((p) => ({ line: p.type === "line", title: text(p.title), values: p.data.map(([, v]) => v) })),
      } });
    }
    case "pie":
      return JSON.stringify({ pie: { title: text(d.title), show_data: d.showData, slices: [...d.sections] } });
  }
  throw new Error(`a ${d.type} is not a chart`);
})()"#;

/// What Pele reads of `source`.
fn read(source: &str) -> Result<Chart, String> {
    let source = serde_json::to_string(source).map_err(|e| e.to_string())?;
    let json = crate::mermaid::eval(READ.replace("SOURCE", &source))?;
    serde_json::from_str(&json).map_err(|e| e.to_string())
}

/// Charts read so far, by their source. Each is about the size of its
/// source, which the conversation holds anyway.
static READ_CHARTS: Mutex<Option<HashMap<u64, Arc<Result<Chart, String>>>>> = Mutex::new(None);

fn key(source: &str) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    ("chart", source).hash(&mut hasher);
    hasher.finish()
}

fn known(key: u64) -> Option<Arc<Result<Chart, String>>> {
    let charts = READ_CHARTS.lock().unwrap_or_else(|e| e.into_inner());
    charts.as_ref()?.get(&key).cloned()
}

/// The rows of chart `source` at `width`; while Pele reads it, beside
/// the loop, a row saying so, which takes them once it has. `None` when
/// Pele could not read it, and why.
pub fn rows(source: &str, width: usize) -> Result<Vec<Line<'static>>, String> {
    let key = key(source);
    if let Some(chart) = known(key) {
        return chart
            .as_ref()
            .as_ref()
            .map(|chart| draw(chart, width))
            .map_err(Clone::clone);
    }
    let owned = source.to_owned();
    crate::drawing::run(key, move || {
        let chart = Arc::new(read(&owned));
        let mut charts = READ_CHARTS.lock().unwrap_or_else(|e| e.into_inner());
        charts.get_or_insert_default().insert(key, chart);
    });
    let redraw = crate::drawing::Redraw::Fence {
        lang: "mermaid".to_owned(),
        source: source.to_owned(),
        width,
    };
    Ok(crate::drawing::placeholder(key, "the chart", redraw))
}

/// The chart in cells, `width` columns wide.
fn draw(chart: &Chart, width: usize) -> Vec<Line<'static>> {
    // The look waits on the design pass.
    let _ = width;
    vec![Line::from(format!("{chart:?}"))]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chart_is_known_by_its_first_line() {
        assert_eq!(is_chart(""), None);
        assert_eq!(is_chart("\n  \n"), None);
        assert_eq!(is_chart("gantt\n  title CI"), Some(true));
        assert_eq!(is_chart("pie showData"), Some(true));
        assert_eq!(is_chart("  xychart-beta horizontal"), Some(true));
        assert_eq!(is_chart("%% steps\nxychart\n"), Some(true));
        assert_eq!(is_chart("---\ntitle: gantt\n---\npie"), Some(true));
        assert_eq!(is_chart("---\ntitle: x\n"), None);
        assert_eq!(is_chart("flowchart LR\n  A --> B"), Some(false));
        assert_eq!(is_chart("ganttish"), Some(false));
    }

    #[test]
    fn a_gantt_s_times_are_resolved_as_its_picture_resolves_them() {
        let chart = read(
            "gantt\n  title CI run 4821\n  dateFormat X\n  axisFormat %s\n  section main\n  \
             Checkout :done, a, 0, 8s\n  Install dependencies :crit, b, after a, 252s\n  \
             Lint :c, after b, 30s\n  Ship : milestone, m, after c, 0s",
        )
        .unwrap();
        let Chart::Gantt(gantt) = chart else {
            panic!("{chart:?}")
        };
        assert_eq!(gantt.title, "CI run 4821");
        let times: Vec<_> = (gantt.tasks.iter())
            .map(|t| (t.name.as_str(), t.start, t.end))
            .collect();
        assert_eq!(
            times,
            [
                ("Checkout", Some(0.0), Some(8_000.0)),
                ("Install dependencies", Some(8_000.0), Some(260_000.0)),
                ("Lint", Some(260_000.0), Some(290_000.0)),
                ("Ship", Some(290_000.0), Some(290_000.0)),
            ]
        );
        assert!(gantt.tasks[0].done && gantt.tasks[1].crit && gantt.tasks[3].milestone);
        assert_eq!(gantt.tasks[2].section, "main");
    }

    #[test]
    fn bars_lines_and_pies_read_as_pele_reads_them() {
        let chart = read(
            "xychart-beta\n  title \"Step time\"\n  x-axis [lint, test, build]\n  \
             y-axis \"seconds\" 0 --> 120\n  bar [30, 112, 98]\n  line [30, 112, 98]",
        )
        .unwrap();
        let Chart::Xy(xy) = chart else {
            panic!("{chart:?}")
        };
        assert_eq!(xy.labels, ["lint", "test", "build"]);
        assert_eq!(
            (xy.min, xy.max, xy.y_title.as_str()),
            (0.0, 120.0, "seconds")
        );
        assert_eq!(xy.plots.len(), 2);
        assert!(!xy.plots[0].line && xy.plots[1].line);
        assert_eq!(xy.plots[0].values, [30.0, 112.0, 98.0]);
        // Slices keep the order written, a name like a number included.
        let chart =
            read("pie title Where turn time went\n  \"model\" : 61\n  \"2024\" : 31").unwrap();
        assert_eq!(
            chart,
            Chart::Pie(Pie {
                title: "Where turn time went".into(),
                show_data: false,
                slices: vec![("model".into(), 61.0), ("2024".into(), 31.0)],
            })
        );
        assert!(
            read("flowchart LR\n  A --> B")
                .unwrap_err()
                .contains("not a chart")
        );
    }
}
