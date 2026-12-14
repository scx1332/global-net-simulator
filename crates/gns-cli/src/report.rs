//! Text tables for flow reports and link statistics.

use gns_core::Snapshot;
use gns_core::observe::{FlowStats, FlowTable};
use gns_core::stats::HistogramSummary;
use gns_core::traffic::FlowReport;

fn ms(ns: u64) -> String {
    format!("{:.3}", ns as f64 / 1e6)
}

fn us(ns: u64) -> String {
    format!("{:.1}", ns as f64 / 1e3)
}

/// Per-flow table.
pub fn flows(reports: &[FlowReport]) -> String {
    let mut out = String::new();
    let real_time = reports.iter().any(|r| r.rx_lateness.is_some());
    out.push_str(&format!(
        "{:<22} {:>8} {:>9} {:>9} {:>7} {:>5} {:>6} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "flow",
        "offered",
        "sent",
        "received",
        "loss%",
        "dup",
        "reord",
        "rx Mbit/s",
        "lat p50",
        "lat p90",
        "lat p99",
        "lat max"
    ));
    if real_time {
        out.push_str(&format!(" {:>9} {:>9}", "late p50", "late p99"));
    }
    out.push('\n');
    for r in reports {
        out.push_str(&format!(
            "{:<22} {:>8} {:>9} {:>9} {:>7.3} {:>5} {:>6} {:>9.2} {:>9} {:>9} {:>9} {:>9}",
            truncate(&r.name, 22),
            r.offered,
            r.sent,
            r.received,
            r.loss_ratio * 100.0,
            r.duplicates,
            r.reordered,
            r.rx_rate_bps / 1e6,
            ms(r.latency.p50),
            ms(r.latency.p90),
            ms(r.latency.p99),
            ms(r.latency.max),
        ));
        if let Some(l) = &r.rx_lateness {
            out.push_str(&format!(" {:>9} {:>9}", us(l.p50), us(l.p99)));
        }
        out.push('\n');
    }
    out.push_str("latency columns in ms (one way, send to receive)");
    if real_time {
        out.push_str("; late = receive time minus modelled arrival, in us");
    }
    out.push('\n');
    out
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect()
    }
}

fn hist(h: &HistogramSummary) -> String {
    if h.count == 0 {
        "-".into()
    } else {
        format!("{}/{}/{}", us(h.p50), us(h.p99), us(h.max))
    }
}

/// Per-direction table (directions that carried traffic).
pub fn links(s: &Snapshot, real_time: bool) -> String {
    let mut out = format!(
        "{:<24} {:>9} {:>9} {:>9} {:>8} {:>16} {:>22}",
        "direction", "offered", "delivered", "drops", "q max", "delay p50/p99 ms", "drop reasons"
    );
    if real_time {
        out.push_str(&format!(
            " {:>24} {:>8}",
            "release err p50/p99/max us", "late adm"
        ));
    }
    out.push('\n');
    for l in &s.links {
        for d in &l.directions {
            let st = &d.stats;
            if st.offered_packets == 0 {
                continue;
            }
            let reasons: Vec<String> = st.drops.iter().map(|(r, n)| format!("{r}={n}")).collect();
            out.push_str(&format!(
                "{:<24} {:>9} {:>9} {:>9} {:>8} {:>16} {:>22}",
                truncate(&d.name, 24),
                st.offered_packets,
                st.delivered_packets,
                st.drops.total(),
                st.queue_max_packets,
                format!(
                    "{}/{}",
                    ms(st.delay.quantile(0.5)),
                    ms(st.delay.quantile(0.99))
                ),
                reasons.join(","),
            ));
            if real_time {
                out.push_str(&format!(
                    " {:>24} {:>8}",
                    hist(&st.release_error.summary()),
                    st.late_admissions
                ));
            }
            out.push('\n');
        }
    }
    let node_drops: Vec<String> = s
        .nodes
        .iter()
        .filter(|n| n.stats.drops.total() > 0)
        .map(|n| {
            let r: Vec<String> = n
                .stats
                .drops
                .iter()
                .map(|(r, c)| format!("{r}={c}"))
                .collect();
            format!("{}: {}", n.name, r.join(","))
        })
        .collect();
    if !node_drops.is_empty() {
        out.push_str(&format!("node drops: {}\n", node_drops.join("; ")));
    }
    out
}

/// Per-flow (5-tuple) table from flow accounting.
pub fn flow_table(t: &FlowTable) -> String {
    let mut out = format!(
        "{:<44} {:>9} {:>9} {:>8} {:>23} {:>22}\n",
        "flow (src -> dst)",
        "sent",
        "delivered",
        "dropped",
        "delay min/mean/max ms",
        "drop reasons"
    );
    let row = |name: &str, s: &FlowStats| -> String {
        let reasons: Vec<String> = s.drops.iter().map(|(r, n)| format!("{r}={n}")).collect();
        format!(
            "{:<44} {:>9} {:>9} {:>8} {:>23} {:>22}\n",
            truncate(name, 44),
            s.sent_packets,
            s.delivered_packets,
            s.drops.total(),
            format!(
                "{}/{}/{}",
                ms(s.delay_min),
                ms(s.delay_mean()),
                ms(s.delay_max)
            ),
            reasons.join(","),
        )
    };
    for e in t.entries() {
        out.push_str(&row(&format!("{} -> {}", e.src, e.dst), &e.stats));
    }
    if t.other().sent_packets + t.other().delivered_packets + t.other().drops.total() > 0 {
        out.push_str(&row("(flows beyond the table limit)", t.other()));
    }
    out
}
