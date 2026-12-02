use std::collections::BTreeMap;
use std::fmt::Write;

use anyhow::{Context, Result};

use super::query::{State, Timeline};
use super::{MAX_LANES, MAX_SLOTS, TIME_EXACT_LIMIT_NS};
use crate::daemon::pmu::flame::graph::{GraphOptions, render as render_flame};

pub(super) const LEFT: f64 = 190.0;
pub(super) const WIDTH: f64 = 990.0;
pub(super) const TOP: f64 = 118.0;
pub(super) const ROW: f64 = 52.0;

pub(super) fn render(data: &Timeline) -> Result<String> {
    anyhow::ensure!(
        data.from < data.to && data.to - data.from <= TIME_EXACT_LIMIT_NS,
        "timeline window exceeds exact SVG time representation"
    );
    let spans: usize = data.lanes.iter().map(|lane| lane.spans.len()).sum();
    anyhow::ensure!(
        data.events.len().saturating_add(spans) <= MAX_SLOTS && data.lanes.len() <= MAX_LANES,
        "timeline report too large; narrow the time window or select --tid"
    );
    let sparse = data.sparse.as_ref();
    let sample_count = sparse
        .map(|sparse| sparse.samples.iter().map(Vec::len).sum::<usize>())
        .unwrap_or(0);
    let frame_count: usize = data.frames.iter().map(Vec::len).sum();
    let text_bytes: usize = data
        .frames
        .iter()
        .flatten()
        .map(|frame| {
            frame.ip.len()
                + frame.query.len()
                + frame.context.len()
                + [
                    &frame.name,
                    &frame.address,
                    &frame.offset,
                    &frame.module,
                    &frame.reason,
                ]
                .into_iter()
                .filter_map(|value| value.as_ref())
                .map(String::len)
                .sum::<usize>()
        })
        .sum();
    anyhow::ensure!(
        sparse.is_none()
            || (sample_count <= 100_000 && frame_count <= 100_000 && text_bytes <= 4 * 1024 * 1024),
        "timeline payload budget exceeded; narrow the time window or select --tid"
    );
    let bottom = TOP + ROW * data.lanes.len().max(1) as f64;
    let panel = bottom
        + 80.0
        + sparse
            .map(|sparse| sparse.status.len() as f64 * 17.0)
            .unwrap_or(0.0);
    let flame_y = panel + 40.0;
    let depth = if sparse.is_some() {
        data.frames.iter().map(Vec::len).max().unwrap_or(1) + 1
    } else {
        data.stacks.iter().map(Vec::len).max().unwrap_or(1) + 1
    };
    let flame_height = 110.0 + depth as f64 * 16.0;
    let height = flame_y + flame_height + 30.0;
    let mut svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1250\" height=\"{height}\" viewBox=\"0 0 1250 {height}\"><title>PID {} timeline</title><style>text{{font:12px monospace;fill:#233044}}.label{{font-weight:bold}}.span,.event{{cursor:pointer}}.span:hover{{stroke:#17263c;stroke-width:1}}.lane{{cursor:crosshair}}.zoom-reset{{cursor:pointer}}#selection{{fill:#5076ac;fill-opacity:.15;stroke:#5076ac;pointer-events:none}}</style><rect width=\"1250\" height=\"{height}\" fill=\"#f7f9fc\"/><text x=\"20\" y=\"30\" font-size=\"18\">PID {} · scheduler timeline</text><text x=\"20\" y=\"53\">{} — {} · {} ns</text><text x=\"20\" y=\"75\">Click Running for CPU flame · click S/D for entry stacks · drag in a lane to zoom that lane · lane Reset restores it</text>",
        data.pid,
        data.pid,
        data.from,
        data.to,
        data.to - data.from
    );
    if sparse.is_some() {
        svg = svg.replace("scheduler timeline", "sparse long-wait timeline")
            .replace("Click Running for CPU flame · click S/D for entry stacks · drag in a lane to zoom that lane · lane Reset restores it",
                "Click wait for entry stack · click lane for visible-range PMU flame · drag in a lane to zoom that lane · blank = unobserved");
    }
    for (index, (state, color)) in [
        ("Running", "#36a77c"),
        ("Runnable", "#e2a13c"),
        ("S", "#728ad5"),
        ("D", "#bc78a7"),
        ("Unknown", "#a2abb8"),
    ]
    .iter()
    .enumerate()
    {
        if sparse.is_some() && *state == "Running" {
            continue;
        }
        let x = 20 + index * 160;
        let _ = write!(
            svg,
            "<text x=\"{x}\" y=\"98\" style=\"fill:{color}\">{state}</text>"
        );
    }
    let _ = write!(
        svg,
        "<clipPath id=\"lane-clip\"><rect x=\"{LEFT}\" y=\"{TOP}\" width=\"{WIDTH}\" height=\"{}\"/></clipPath><text id=\"zoom\" x=\"1180\" y=\"98\" text-anchor=\"end\">×1.0 · {} ns window</text>",
        bottom - TOP,
        data.to - data.from
    );
    let x = |time: u64| {
        LEFT + time.saturating_sub(data.from) as f64 / (data.to - data.from) as f64 * WIDTH
    };
    for (index, lane) in data.lanes.iter().enumerate() {
        let y = TOP + index as f64 * ROW;
        let _ = write!(
            svg,
            "<text x=\"20\" y=\"{}\">TID {} · {}</text><g class=\"lane\" data-lane=\"{index}\"><title>TID {} · instance {}</title><rect class=\"lane-range\" x=\"{LEFT}\" y=\"{y}\" width=\"{WIDTH}\" height=\"24\" fill=\"#e8edf4\"/>",
            y + 15.0,
            lane.tid,
            escape(&lane.comm),
            lane.tid,
            lane.generation
        );
        svg.push_str("<g clip-path=\"url(#lane-clip)\"><g class=\"track\">");
        for (span_id, span) in lane.spans.iter().enumerate() {
            let color = match span.state {
                State::Running => "#36a77c",
                State::Runnable => "#e2a13c",
                State::Sleep => "#728ad5",
                State::Uninterruptible => "#bc78a7",
                State::Unknown => "#a2abb8",
            };
            let _ = write!(
                svg,
                "<rect class=\"span\" data-span=\"{span_id}\" x=\"{:.3}\" y=\"{y}\" width=\"{:.3}\" height=\"24\" fill=\"{color}\" vector-effect=\"non-scaling-stroke\"/>",
                x(span.start),
                (x(span.end) - x(span.start)).max(0.05)
            );
        }
        for (event_id, event) in data
            .events
            .iter()
            .enumerate()
            .filter(|(_, event)| sparse.is_none() && event.lane == index && event.kind != 0)
        {
            let _ = write!(
                svg,
                "<path class=\"event\" data-event=\"{event_id}\" d=\"M {:.3} {y} v 24\" stroke=\"#233044\" stroke-width=\"1\" vector-effect=\"non-scaling-stroke\"/>",
                x(event.time)
            );
        }
        let _ = write!(
            svg,
            "</g></g></g><g class=\"zoom-reset\" data-lane=\"{index}\"><title>Reset zoom of TID {}</title><rect x=\"1188\" y=\"{y}\" width=\"52\" height=\"24\" rx=\"3\" fill=\"#5076ac\"/><text x=\"1214\" y=\"{}\" text-anchor=\"middle\" style=\"fill:#fff\">Reset</text></g>",
            lane.tid,
            y + 16.0
        );
        let short_window = data.to - data.from < 2_000_000;
        for tick in 0..=5 {
            let time = (data.to - data.from) as f64 * tick as f64 / 5.0;
            let label = if short_window {
                format!("+{} ns", time.round() as u64)
            } else {
                format!("+{:.3} ms", time / 1_000_000.0)
            };
            let _ = write!(
                svg,
                "<text class=\"tick\" x=\"{}\" y=\"{}\" text-anchor=\"middle\" style=\"font-size:9px;fill:#7b8798\">{label}</text>",
                LEFT + WIDTH * tick as f64 / 5.0,
                y + 38.0
            );
        }
    }
    let _ = write!(
        svg,
        "<rect id=\"selection\" x=\"{LEFT}\" y=\"{TOP}\" width=\"0\" height=\"24\"/><text id=\"summary\" x=\"20\" y=\"{}\">Click Running or S/D · drag in a lane to zoom</text><g id=\"stack-panel\" transform=\"translate(20 {panel})\"><text class=\"label\" y=\"0\">Selected entry stack</text><text id=\"stack-heading\" y=\"23\">No selection</text><g id=\"stack-lines\" transform=\"translate(0 45)\"/></g><g id=\"flame-panel\" style=\"display:none\"><text class=\"label\" x=\"20\" y=\"{}\">CPU flame · PMU samples only · symbols with address fallback</text><g id=\"cpu-flame\" transform=\"translate(0 {flame_y})\">",
        bottom + 52.0,
        panel
    );
    let mut folded = BTreeMap::new();
    for event in data.events.iter().filter(|event| event.kind == 0) {
        let stack = event
            .stack
            .map(|id| data.stacks[id].join(";"))
            .unwrap_or_else(|| "[stack unavailable]".into());
        *folded.entry(stack).or_insert(0u64) += 1;
    }
    if !folded.is_empty() {
        let input: String = folded
            .into_iter()
            .map(|(stack, count)| format!("{stack} {count}\n"))
            .collect();
        let options = GraphOptions {
            imagewidth: 1200.0,
            minwidth: "0".into(),
            ..GraphOptions::default()
        };
        let (flame, _) = render_flame(&input, &options)?;
        svg.push_str(frames(&flame)?);
    }
    svg.push_str("</g></g>");
    if let Some(sparse) = sparse {
        svg = svg.replace(
            "Click Running or S/D · drag in a lane to zoom",
            "Click a wait or lane · drag in a lane to zoom",
        );
        for (index, status) in sparse.status.iter().enumerate() {
            let _ = write!(
                svg,
                "<text x=\"20\" y=\"{}\"><title>{}</title>{}</text>",
                bottom + 75.0 + index as f64 * 17.0,
                escape(status),
                escape(status)
            );
        }
    }
    let origin = data.from;
    let mut payload = serde_json::to_value(data)?;
    payload["from"] = 0u64.into();
    payload["to"] = (data.to - origin).into();
    if let Some(lanes) = payload
        .get_mut("lanes")
        .and_then(serde_json::Value::as_array_mut)
    {
        for lane in lanes {
            shift_time_fields(lane, &["start", "end"], origin);
            if let Some(spans) = lane
                .get_mut("spans")
                .and_then(serde_json::Value::as_array_mut)
            {
                for span in spans {
                    shift_time_fields(span, &["start", "end"], origin);
                }
            }
        }
    }
    if let Some(events) = payload
        .get_mut("events")
        .and_then(serde_json::Value::as_array_mut)
    {
        for event in events {
            shift_time_fields(event, &["time"], origin);
        }
    }
    if sparse.is_some() {
        if let Some(samples) = payload
            .get_mut("sparse")
            .and_then(|value| value.get_mut("samples"))
            .and_then(serde_json::Value::as_array_mut)
        {
            for series in samples {
                if let Some(series) = series.as_array_mut() {
                    for sample in series {
                        shift_time_fields(sample, &["time"], origin);
                    }
                }
            }
        }
        if let Some(object) = payload.as_object_mut() {
            object.remove("events");
        }
    }
    let json = serde_json::to_string(&payload)?
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026");
    let _ = write!(
        svg,
        "<script id=\"timeline-data\" type=\"application/json\"><![CDATA[{json}]]></script>"
    );
    svg.push_str(super::svg_ui::SCRIPT);
    svg.push_str("</svg>\n");
    Ok(svg)
}

/// Shift timestamps onto the SVG's zero-based axis. Missing or non-numeric
/// fields are left untouched instead of panicking on an unexpected payload.
fn shift_time_fields(value: &mut serde_json::Value, keys: &[&str], origin: u64) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    for &key in keys {
        let Some(field) = object.get_mut(key) else {
            continue;
        };
        let Some(time) = field.as_u64() else {
            continue;
        };
        *field = time.saturating_sub(origin).into();
    }
}

fn frames(svg: &str) -> Result<&str> {
    let start = svg
        .find("<g id=\"frames\">")
        .context("flame graph has no frames")?;
    let mut depth = 0;
    let mut cursor = start;
    while let Some(relative) = svg[cursor..].find('<') {
        let offset = cursor + relative;
        if svg[offset..].starts_with("<g ") {
            depth += 1;
        } else if svg[offset..].starts_with("</g>") {
            depth -= 1;
            if depth == 0 {
                return Ok(&svg[start..offset + 4]);
            }
        }
        cursor = offset + 1;
    }
    anyhow::bail!("unterminated flame frames")
}

pub(super) fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
        .chars()
        .filter(|&ch| ch == '\n' || ch == '\t' || ch >= ' ')
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_has_no_external_resources_and_escapes_script_data() {
        let data = Timeline {
            pid: 1,
            from: 1_700_000_000_000_000_000,
            to: 1_700_000_000_000_000_100,
            lanes: vec![super::super::query::Lane {
                tid: 1,
                comm: "</script>]]><evil>&".into(),
                generation: 0,
                start: 1_700_000_000_000_000_000,
                end: 1_700_000_000_000_000_100,
                spans: Vec::new(),
            }],
            events: Vec::new(),
            stacks: Vec::new(),
            stack_keys: Vec::new(),
            stack_details: Vec::new(),
            frames: Vec::new(),
            sparse: None,
        };
        let svg = render(&data).unwrap();
        assert!(!svg.contains("<evil>"));
        assert!(!svg.contains("href="));
        assert!(svg.contains("\\u003c/script\\u003e"));
        assert!(svg.contains("\"to\":100"));
        assert!(svg.contains("\"start\":0"));
        assert!(svg.contains("\"end\":100"));
    }

    #[test]
    fn reuses_only_flame_frames_not_global_script() {
        let (svg, _) = render_flame("0x1;0x2 4\n", &GraphOptions::default()).unwrap();
        let frames = frames(&svg).unwrap();
        assert!(frames.contains("0x2"));
        assert!(!frames.contains("<script"));
    }

    #[test]
    fn shift_time_fields_skips_missing_and_non_numeric_fields() {
        let mut value = serde_json::json!({"start": 150, "end": "n/a"});
        shift_time_fields(&mut value, &["start", "end", "missing"], 100);
        assert_eq!(value["start"].as_u64(), Some(50));
        assert_eq!(value["end"].as_str(), Some("n/a"));
        assert!(value.get("missing").is_none());

        let mut array = serde_json::json!([1, 2]);
        shift_time_fields(&mut array, &["start"], 100);
        assert_eq!(array, serde_json::json!([1, 2]));
    }
}
