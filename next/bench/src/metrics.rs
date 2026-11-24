use super::procinfo::Snap;
use super::{Outcome, System};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufWriter, Write as _};
use std::path::Path;

pub(super) type Samples = BTreeMap<String, BTreeMap<usize, f64>>;

pub(super) struct Report {
    pub(super) markdown: String,
    pairs: String,
    raw: BufWriter<std::fs::File>,
}

impl Report {
    pub(super) fn new(path: &Path, runs: usize, scale: f64) -> std::io::Result<Self> {
        let mut raw = BufWriter::new(std::fs::File::create(path)?);
        writeln!(raw, "group\tscenario\tsystem\trun\tmetric\tvalue")?;
        Ok(Self {
            markdown: format!("# Harness benchmarks\n\n{runs} runs, workload scale {scale}.\n"),
            pairs: String::new(),
            raw,
        })
    }

    pub(super) fn group(&mut self, name: &str, question: &str, systems: &[System]) {
        let _ = writeln!(self.markdown, "\n## {name} — {question}\n");
        self.markdown.push_str("| scenario | metric |");
        for system in systems {
            let _ = write!(self.markdown, " {} |", system.label);
        }
        self.markdown.push_str("\n|---|---|");
        self.markdown.push_str(&"---:|".repeat(systems.len()));
        self.markdown.push('\n');
    }

    pub(super) fn record(
        &mut self,
        group: &str,
        case: &str,
        system: &str,
        run: usize,
        (metric, value): (&str, f64),
    ) -> std::io::Result<()> {
        writeln!(
            self.raw,
            "{group}\t{case}\t{system}\t{run}\t{metric}\t{value}"
        )
    }

    pub(super) fn rows(
        &mut self,
        group: &str,
        case: &str,
        systems: &[System],
        columns: &[Samples],
    ) {
        let metrics: std::collections::BTreeSet<_> =
            columns.iter().flat_map(|s| s.keys()).collect();
        if metrics.is_empty() {
            let _ = writeln!(self.markdown, "| {case} | — |");
        }
        for metric in metrics {
            let _ = write!(self.markdown, "| {case} | {metric} |");
            for data in columns {
                let value = data
                    .get(metric)
                    .map_or_else(|| "—".to_owned(), |v| fmt(median(v.values().copied())));
                let _ = write!(self.markdown, " {value} |");
            }
            self.markdown.push('\n');
            for (i, system) in systems
                .iter()
                .enumerate()
                .filter(|(_, s)| s.twin_of.is_some())
            {
                let Some(candidate) = system.twin_of else {
                    continue;
                };
                if let (Some(c), Some(b)) = (columns[candidate].get(metric), columns[i].get(metric))
                {
                    self.pair(
                        group,
                        case,
                        &systems[candidate].label,
                        &system.label,
                        metric,
                        (c, b),
                    );
                }
            }
        }
    }

    fn pair(
        &mut self,
        group: &str,
        case: &str,
        cand: &str,
        twin: &str,
        metric: &str,
        (c, b): (&BTreeMap<usize, f64>, &BTreeMap<usize, f64>),
    ) {
        let paired: Vec<_> = c
            .iter()
            .filter_map(|(run, c)| {
                let b = *b.get(run)?;
                (b != 0.0).then_some((*c, b, c / b))
            })
            .collect();
        if paired.is_empty() {
            return;
        }
        let ratios = || paired.iter().map(|p| p.2);
        let mc = median(paired.iter().map(|p| p.0));
        let mb = median(paired.iter().map(|p| p.1));
        if mb == 0.0 {
            return;
        }
        let mr = median(ratios());
        let spread = format!(
            "{:.3}..{:.3}",
            ratios().fold(f64::INFINITY, f64::min),
            ratios().fold(f64::NEG_INFINITY, f64::max)
        );
        let resolution = if paired.len() > 1 && mr != 0.0 {
            let mad = median(ratios().map(|r| (r - mr).abs()));
            format!(
                "±{:.1}%",
                372.0 * mad / mr.abs() / (paired.len() as f64).sqrt()
            )
        } else {
            "—".to_owned()
        };
        let _ = writeln!(
            self.pairs,
            "| {group}/{case} | {metric} | {cand} / {twin} | {} | {} | {:.3} | {spread} | {resolution} | {} |",
            fmt(mc),
            fmt(mb),
            mc / mb,
            paired.len()
        );
    }

    pub(super) fn finish(mut self, path: &Path) -> std::io::Result<String> {
        self.raw.flush()?;
        if !self.pairs.is_empty() {
            self.markdown.push_str("\n## Paired measurements\n\nRatios use matching run indices. Resolution is two estimated standard errors of the median ratio. Compare candidate/base with A/A before interpreting a change.\n\n| row | metric | pair | cand | twin | ratio | run spread | resolution | pairs |\n|---|---|---|---:|---:|---:|---|---|---:|\n");
            self.markdown.push_str(&self.pairs);
        }
        std::fs::write(path, &self.markdown)?;
        Ok(self.markdown)
    }
}

fn median(values: impl Iterator<Item = f64>) -> f64 {
    let mut values: Vec<_> = values.collect();
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn fmt(v: f64) -> String {
    if v >= 100.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.2}")
    }
}

/// `(row, metric) → values` for one system.
pub(super) type Rows = BTreeMap<(&'static str, &'static str), Vec<f64>>;

fn push(rows: &mut Rows, row: &'static str, metric: &'static str, v: f64) {
    if v.is_finite() {
        rows.entry((row, metric)).or_default().push(v);
    }
}

/// Session rows from one `agent` run.
pub(super) fn session_rows(o: &Outcome, rows: &mut Rows) {
    let m = |k: &str| o.metrics.iter().find(|(n, _)| n == k).map(|x| x.1);
    let sn = |k: &str| o.snaps.iter().find(|(n, _)| n == k).map(|x| x.1.clone());
    let between = |a: &str, b: &str| Some((sn(a)?, sn(b)?));
    if let Some(e) = m("cold_epoch_us") {
        push(rows, "agent_cold", "cold_ms", (e - o.spawn_epoch_us) / 1e3);
    }
    if let Some(v) = m("cold_main_ms") {
        push(rows, "agent_cold", "main_ms", v);
    }
    if let Some(f) = sn("first") {
        push(rows, "agent_cold", "cpu_ms", f.cpu_ms);
    }
    if let Some(c) = sn("cold") {
        push(rows, "agent_cold", "private_kb", c.private_kb);
        push(rows, "agent_cold", "ws_kb", c.ws_kb);
        push(rows, "agent_cold", "threads", c.threads);
    }
    for (row, p) in [
        ("agent_turn", "turn"),
        ("agent_mixed", "mixed"),
        ("agent_stale", "stale"),
    ] {
        for (metric, suffix) in [
            ("added_ms", "_added_ms"),
            ("lag_p50_us", "_lag_p50_us"),
            ("lag_p99_us", "_lag_p99_us"),
            ("lag_max_us", "_lag_max_us"),
            ("jit_p50_us", "_jit_p50_us"),
            ("jit_p99_us", "_jit_p99_us"),
        ] {
            if let Some(v) = m(&format!("{p}{suffix}")) {
                push(rows, row, metric, v);
            }
        }
    }
    if let Some((a, b)) = between("turn_start", "turn_end") {
        push(rows, "agent_turn", "cpu_ms", b.cpu_ms - a.cpu_ms);
        push(rows, "agent_turn", "mcycles", (b.cycles - a.cycles) / 1e6);
        push(rows, "agent_turn", "cswitch", a.cswitch_to(&b));
    }
    if let Some(v) = m("warm_added_ms") {
        push(rows, "agent_warm", "added_ms", v);
    }
    if let Some((a, b)) = between("warm_start", "warm_end") {
        push(
            rows,
            "agent_warm",
            "cpu_ms_turn",
            (b.cpu_ms - a.cpu_ms) / 2.0,
        );
        push(
            rows,
            "agent_warm",
            "mcycles_turn",
            (b.cycles - a.cycles) / 2e6,
        );
        push(rows, "agent_warm", "cswitch_turn", a.cswitch_to(&b) / 2.0);
    }
    if let Some((a, b)) = between("idle_start", "idle_end") {
        let secs = (b.at - a.at).as_secs_f64();
        push(rows, "agent_idle", "cpu_ms", b.cpu_ms - a.cpu_ms);
        push(rows, "agent_idle", "mcycles", (b.cycles - a.cycles) / 1e6);
        push(rows, "agent_idle", "wakeups_s", a.cswitch_to(&b) / secs);
        push(rows, "agent_idle", "threads", b.threads);
        push(rows, "agent_idle", "handles", b.handles);
        push(rows, "agent_idle", "ws_kb", b.ws_kb);
        push(rows, "agent_idle", "private_ws_kb", b.private_ws_kb);
        push(rows, "agent_idle", "private_kb", b.private_kb);
    }
    if let Some((a, b)) = between("mixed_start", "mixed_end") {
        push(rows, "agent_mixed", "cpu_ms", b.cpu_ms - a.cpu_ms);
    }
    for (k, metric) in [
        ("tool_p50_ms", "tool_p50_ms"),
        ("tool_max_ms", "tool_max_ms"),
    ] {
        if let Some(v) = m(k) {
            push(rows, "agent_mixed", metric, v);
        }
    }
    if let Some(v) = m("stale_ok") {
        push(rows, "agent_stale", "ok", v);
    }
    if let Some(v) = m("stale_retry_added_ms") {
        push(rows, "agent_stale", "retry_added_ms", v);
    }
    if let Some(&n) = o.stale_closed.first() {
        push(rows, "agent_stale", "conns_closed", n as f64);
    }
    if let Some(e) = sn("end") {
        push(rows, "agent_mem", "peak_ws_kb", e.peak_ws_kb);
        push(rows, "agent_mem", "end_private_kb", e.private_kb);
        push(rows, "agent_mem", "end_threads", e.threads);
        push(rows, "agent_mem", "end_handles", e.handles);
    }
    let peak_threads = o.snaps.iter().map(|s| s.1.threads).fold(0.0, f64::max);
    push(rows, "agent_mem", "max_threads", peak_threads);
}

/// Least-squares slope of `ys` over `xs`.
fn slope(xs: &[f64], ys: &[f64]) -> f64 {
    let n = xs.len() as f64;
    let (mx, my) = (xs.iter().sum::<f64>() / n, ys.iter().sum::<f64>() / n);
    let (mut num, mut den) = (0.0, 0.0);
    for (x, y) in xs.iter().zip(ys) {
        num += (x - mx) * (y - my);
        den += (x - mx) * (x - mx);
    }
    if den == 0.0 { 0.0 } else { num / den }
}

/// Soak rows: growth after a 100-turn warm-up.
pub(super) fn soak_rows(o: &Outcome, rows: &mut Rows) {
    let m = |k: &str| o.metrics.iter().find(|(n, _)| n == k).map(|x| x.1);
    let pts: Vec<(f64, Snap)> = o
        .snaps
        .iter()
        .filter_map(|(n, s)| Some((n.strip_prefix("soak_")?.parse().ok()?, s.clone())))
        .collect();
    let warm: Vec<&(f64, Snap)> = pts.iter().filter(|(t, _)| *t >= 100.0).collect();
    if warm.len() >= 3 {
        let xs: Vec<f64> = warm.iter().map(|p| p.0).collect();
        let series = |f: fn(&Snap) -> f64| warm.iter().map(|p| f(&p.1)).collect::<Vec<_>>();
        let private = series(|s| s.private_kb * 1024.0);
        push(rows, "agent_soak", "private_b_turn", slope(&xs, &private));
        push(
            rows,
            "agent_soak",
            "ws_b_turn",
            slope(&xs, &series(|s| s.ws_kb * 1024.0)),
        );
        push(
            rows,
            "agent_soak",
            "handles_100turns",
            100.0 * slope(&xs, &series(|s| s.handles)),
        );
        let (first, last) = (&warm[0].1, &warm[warm.len() - 1].1);
        push(
            rows,
            "agent_soak",
            "private_growth_kb",
            last.private_kb - first.private_kb,
        );
        push(
            rows,
            "agent_soak",
            "handle_growth",
            last.handles - first.handles,
        );
        push(
            rows,
            "agent_soak",
            "thread_growth",
            last.threads - first.threads,
        );
        push(rows, "agent_soak", "end_private_kb", last.private_kb);
        // Share of sample intervals where private bytes rose (1.0 = monotonic growth).
        let ups = private.windows(2).filter(|w| w[1] > w[0]).count();
        push(
            rows,
            "agent_soak",
            "rising_frac",
            ups as f64 / (private.len() - 1) as f64,
        );
        if let (Some(s0), Some(t)) = (pts.first(), m("soak_wall_s")) {
            let turns = warm[warm.len() - 1].0;
            push(
                rows,
                "agent_soak",
                "cpu_ms_turn",
                (last.cpu_ms - s0.1.cpu_ms) / turns,
            );
            push(rows, "agent_soak", "wall_s", t);
        }
    }
    for (k, metric) in [("soak_fail", "failures"), ("soak_ws", "ws_cycles")] {
        if let Some(v) = m(k) {
            push(rows, "agent_soak", metric, v);
        }
    }
}
