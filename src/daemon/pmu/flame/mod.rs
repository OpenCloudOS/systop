// `systop pmu flame` — turn `perf script` output into an SVG flame graph.
//
// This is a self-contained Rust port of the two-stage FlameGraph pipeline:
//
//     perf script | stackcollapse-perf.pl | flamegraph.pl > out.svg
//
// so no Perl interpreter or FlameGraph checkout is required on the target
// host. Both stages are faithful ports; see `collapse.rs` and `graph.rs`.
//
// Fidelity note: flamegraph.pl emits its frame `<g>` elements in Perl hash
// order, which Perl randomizes per process (5.18+). Two flamegraph.pl runs on
// identical input therefore produce SVGs that differ in element order (verify
// with `md5sum`), and only agree once the lines are sorted. This port emits a
// deterministic order; every rendered frame — geometry, fill, `<title>`, label
// — is byte-identical to the Perl original.

pub mod collapse;
pub mod ext;
pub mod ext_ui;
pub mod graph;
pub mod perl;
pub mod template;

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

pub use collapse::CollapseOptions;
pub use graph::{GraphError, GraphOptions, Palette};

/// What to write out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    /// The SVG flame graph (default).
    Svg,
    /// Folded stacks only, i.e. what stackcollapse-perf.pl prints.
    Folded,
}

/// Everything `run` needs, assembled from the CLI.
pub struct FlameRequest {
    /// Input file: `perf script` output, or folded stacks when `folded_input`.
    pub input: PathBuf,
    /// Output path. `None` means "derive from input"; `Some("-")` means stdout.
    pub output: Option<PathBuf>,
    /// Treat the input as already-collapsed folded stacks.
    pub folded_input: bool,
    pub output_kind: OutputKind,
    pub collapse: CollapseOptions,
    pub graph: GraphOptions,
    /// `--ext`: embed the timebar + CPU panel and the sparse matrix.
    pub ext: bool,
    /// `--ext-buckets`: time resolution of the embedded matrix.
    pub ext_buckets: u32,
}

/// Pick the default output path, mirroring `pmu convert`'s `<input>.<ext>`.
fn default_output(input: &Path, kind: OutputKind) -> PathBuf {
    let ext = match kind {
        OutputKind::Svg => "svg",
        OutputKind::Folded => "folded",
    };
    let mut name = input.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(ext);
    input.with_file_name(name)
}

fn write_output(output: Option<&Path>, input: &Path, kind: OutputKind, body: &str) -> Result<()> {
    let is_stdout = matches!(output, Some(p) if p.as_os_str() == "-");
    if is_stdout {
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        lock.write_all(body.as_bytes())
            .context("failed to write to stdout")?;
        lock.flush().context("failed to flush stdout")?;
        return Ok(());
    }

    let path = match output {
        Some(p) => p.to_path_buf(),
        None => default_output(input, kind),
    };
    std::fs::write(&path, body).with_context(|| format!("failed to write {}", path.display()))?;
    eprintln!("wrote {}", path.display());
    Ok(())
}

/// Raw `systop pmu flame` options, before palette validation and defaults.
///
/// Keeping the 32 CLI fields in one value lets `main.rs` forward the command
/// without knowing how `FlameRequest` is assembled.
pub struct FlameCli {
    pub input: PathBuf,
    pub output: Option<PathBuf>,
    pub folded: bool,
    pub collapse_only: bool,
    pub pid: bool,
    pub tid: bool,
    pub kernel: bool,
    pub jit: bool,
    pub all: bool,
    pub addrs: bool,
    pub event_filter: Option<String>,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub width: u32,
    pub height: u32,
    pub minwidth: String,
    pub fonttype: String,
    pub fontsize: f64,
    pub fontwidth: f64,
    pub countname: String,
    pub nametype: String,
    pub colors: String,
    pub bgcolors: Option<String>,
    pub hash: bool,
    pub reverse: bool,
    pub inverted: bool,
    pub flamechart: bool,
    pub total: Option<f64>,
    pub factor: f64,
    pub notes: Option<String>,
    pub ext: bool,
    pub ext_buckets: u32,
}

/// Validate and assemble a [`FlameRequest`] from CLI options, then run it.
pub fn run_cli(cli: FlameCli) -> Result<()> {
    let palette = Palette::parse(&cli.colors)
        .ok_or_else(|| anyhow::anyhow!("unrecognized color palette \"{}\"", cli.colors))?;

    let req = FlameRequest {
        input: cli.input,
        output: cli.output,
        folded_input: cli.folded,
        output_kind: if cli.collapse_only {
            OutputKind::Folded
        } else {
            OutputKind::Svg
        },
        collapse: CollapseOptions {
            include_pid: cli.pid,
            include_tid: cli.tid,
            annotate_kernel: cli.kernel || cli.all,
            annotate_jit: cli.jit || cli.all,
            include_addrs: cli.addrs,
            event_filter: cli.event_filter.unwrap_or_default(),
            collect_ext: false,
        },
        graph: GraphOptions {
            fonttype: cli.fonttype,
            imagewidth: f64::from(cli.width),
            frameheight: f64::from(cli.height),
            fontsize: cli.fontsize,
            fontwidth: cli.fontwidth,
            minwidth: cli.minwidth,
            nametype: cli.nametype,
            countname: cli.countname,
            colors: palette,
            bgcolors: cli.bgcolors.unwrap_or_default(),
            total: cli.total,
            factor: cli.factor,
            hash: cli.hash,
            stackreverse: cli.reverse,
            inverted: cli.inverted,
            flamechart: cli.flamechart,
            negate: false,
            title: cli.title.unwrap_or_default(),
            subtitle: cli.subtitle.unwrap_or_default(),
            notes: cli.notes.unwrap_or_default(),
            encoding: None,
        },
        ext: cli.ext,
        ext_buckets: cli.ext_buckets,
    };
    run(&req)
}

pub fn run(req: &FlameRequest) -> Result<()> {
    if req.ext {
        // ext needs per-sample timestamps and CPU ids, which only the raw
        // `perf script` text carries; folded input has already discarded them.
        if req.folded_input {
            anyhow::bail!(
                "--ext cannot be combined with --folded: folded stacks are aggregate \
                 counts with no timestamps. Feed `perf script` output instead."
            );
        }
        if req.output_kind == OutputKind::Folded {
            anyhow::bail!("--ext cannot be combined with --collapse-only");
        }
        if req.graph.flamechart {
            anyhow::bail!(
                "--ext cannot be combined with --flamechart: a flame chart already \
                 puts time on the x axis, so a second time filter would be ambiguous."
            );
        }
    }

    let raw = std::fs::read_to_string(&req.input)
        .with_context(|| format!("failed to read {}", req.input.display()))?;

    // Stage 1: fold, unless the caller already has folded stacks.
    let mut ext_log: Option<ext::SampleLog> = None;
    let folded_text = if req.folded_input {
        raw
    } else {
        let mut opts = req.collapse.clone();
        opts.collect_ext = req.ext;
        let out = collapse::collapse(&raw, &opts);

        if out.multiple_events {
            // Same message and intent as stackcollapse-perf.pl's warning.
            eprintln!("Filtering for events of type: {}", out.event);
        }
        for line in out.unrecognized.iter().take(10) {
            eprintln!("Unrecognized line: {line}");
        }
        if out.unrecognized.len() > 10 {
            eprintln!(
                "... and {} more unrecognized lines",
                out.unrecognized.len() - 10
            );
        }
        if out.folded.is_empty() {
            anyhow::bail!(
                "no stacks folded from {} — is it `perf script` output with call graphs? \
                 (record with `perf record -g`, and note that each stack must be followed \
                 by a blank line)",
                req.input.display()
            );
        }
        let text = out.to_folded_text();
        ext_log = out.ext;
        text
    };

    if req.output_kind == OutputKind::Folded {
        return write_output(
            req.output.as_deref(),
            &req.input,
            OutputKind::Folded,
            &folded_text,
        );
    }

    // Stage 2: render.
    let rendered = match ext_log.as_ref() {
        Some(log) => graph::render_ext(&folded_text, &req.graph, log, req.ext_buckets)
            .map(|(svg, w, stats)| (svg, w, Some(stats))),
        None => graph::render(&folded_text, &req.graph).map(|(svg, w)| (svg, w, None)),
    };
    let (svg, warnings, ext_stats) = match rendered {
        Ok(triple) => triple,
        Err(GraphError::NoStackCounts { svg }) => {
            // Upstream still writes the placeholder SVG, then exits non-zero.
            write_output(req.output.as_deref(), &req.input, OutputKind::Svg, &svg)?;
            anyhow::bail!("no stack counts found in {}", req.input.display());
        }
        Err(e) => return Err(e.into()),
    };

    if let Some(total) = warnings.low_stack_count {
        eprintln!("Stack count is low ({total}). Did something go wrong?");
    }
    if warnings.ignored_lines > 0 {
        eprintln!(
            "Ignored {} lines with invalid format",
            warnings.ignored_lines
        );
    }
    if warnings.total_override_ignored {
        eprintln!("Specified --total is less than the actual total, so ignored");
    }

    if let Some(stats) = ext_stats {
        report_ext(&stats);
    }

    write_output(req.output.as_deref(), &req.input, OutputKind::Svg, &svg)
}

/// Surface what the ext pass could and could not do.
fn report_ext(stats: &ext::ExtStats) {
    if stats.cpu_panel_disabled {
        eprintln!(
            "--ext: input has no CPU field, so the CPU panel was skipped; \
             re-dump with `perf script -F +cpu` to get it"
        );
    }
    if stats.time_axis_disabled {
        eprintln!("--ext: input has no usable timestamps, so the time axis was skipped");
    } else if stats.untimed_samples > 0 {
        eprintln!(
            "--ext: {} sample(s) had no timestamp; they are always included in the \
             selection so the totals stay exact",
            stats.untimed_samples
        );
    }
    if stats.orphan_samples > 0 {
        // Should be unreachable: the root frame absorbs unmatched stacks.
        eprintln!(
            "--ext: {} sample(s) matched no frame and were dropped",
            stats.orphan_samples
        );
    }
    if stats.wall_clock {
        let tz = stats.tz_offset_sec;
        if let (Some(a), Some(b)) = (
            ext::format_wall_clock(stats.t0_ns, tz, true),
            ext::format_wall_clock(stats.t0_ns + stats.span_ns, tz, true),
        ) {
            eprintln!(
                "--ext: capture window {} → {} {}",
                a,
                b,
                ext::format_tz_offset(tz)
            );
        }
    } else if !stats.time_axis_disabled {
        // Boot-relative input: the axis still works, it just cannot carry a
        // date. Say how to get one rather than silently showing offsets.
        eprintln!(
            "--ext: timestamps are boot-relative, so the axis shows offsets from the \
             first sample; record with `perf record -k CLOCK_REALTIME` (or export via \
             `systop pmu convert`) to get wall-clock times"
        );
    }
    eprintln!(
        "--ext: {} frames, {} cells, {} buckets, {} CPUs, {:.1} KiB payload",
        stats.frames,
        stats.cells,
        stats.buckets,
        stats.cpus,
        stats.payload_bytes as f64 / 1024.0,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_output_appends_the_extension() {
        assert_eq!(
            default_output(Path::new("/tmp/a.script"), OutputKind::Svg),
            PathBuf::from("/tmp/a.script.svg")
        );
        assert_eq!(
            default_output(Path::new("out"), OutputKind::Folded),
            PathBuf::from("out.folded")
        );
    }

    #[test]
    fn end_to_end_perf_script_to_svg() {
        // Event-record lines must start at column 0: stackcollapse's
        // `/^(\S.+?)/` rejects a leading space, which silently drops the whole
        // sample. `perf script` emits them unindented; only frames are
        // tab-indented.
        let perf_script = "\
swapper 0 [000] 158665.570607: cpu-clock:
\tffffffff8103ce3b native_safe_halt ([kernel.kallsyms])
\tffffffff8101c6a3 default_idle ([kernel.kallsyms])
\tffffffff81013236 cpu_idle ([kernel.kallsyms])

swapper 0 [000] 158665.570608: cpu-clock:
\tffffffff8101c6a3 default_idle ([kernel.kallsyms])
\tffffffff81013236 cpu_idle ([kernel.kallsyms])

";
        let folded = collapse::collapse(perf_script, &CollapseOptions::default());
        assert_eq!(
            folded.to_folded_text(),
            "swapper;cpu_idle;default_idle 1\nswapper;cpu_idle;default_idle;native_safe_halt 1\n"
        );

        let (svg, _) = graph::render(&folded.to_folded_text(), &GraphOptions::default())
            .expect("render succeeds");
        assert!(svg.starts_with("<?xml version=\"1.0\" standalone=\"no\"?>\n"));
        assert!(svg.ends_with("</svg>\n"));
        // Expectations captured from the real Perl pipeline.
        assert!(svg.contains("all (2 samples, 100%)"));
        assert!(svg.contains("swapper (2 samples, 100.00%)"));
        assert!(svg.contains("cpu_idle (2 samples, 100.00%)"));
        assert!(svg.contains("default_idle (2 samples, 100.00%)"));
        assert!(svg.contains("native_safe_halt (1 samples, 50.00%)"));
    }
}
