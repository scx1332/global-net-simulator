//! `gns diagram`: a topology as a Mermaid flowchart or a Graphviz DOT graph,
//! built from the resolved [`Topology`] (every profile, default and
//! geographic delay applied).
//!
//! Hosts are drawn as rounded boxes with their addresses, routers as
//! hexagons. A link is one line when its two directions have the same
//! label, otherwise one arrow per direction. Links between two routers are
//! thick. A label gives:
//!
//! * the rate and the one-way delay, then the jitter (`±`), the loss and the
//!   other selection effects when set;
//! * the queue limit, on links between routers and on links whose
//!   directions differ;
//! * the queue discipline when it is not drop-tail;
//! * `scheduled changes` when the timeline changes the direction.

use clap::ValueEnum;
use gns_core::units::{format_rate, format_size};
use gns_core::{DirId, NodeKind, QueueDiscipline, QueueLimit, Rate, Selector, Topology};
use std::collections::HashSet;
use std::path::Path;

/// Output format of `gns diagram`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Format {
    /// Mermaid flowchart (renders in GitHub Markdown).
    Mermaid,
    /// Graphviz DOT (`dot -Tsvg`).
    Dot,
}

/// Marker on links and directions that the timeline changes.
pub const SCHEDULED: &str = "scheduled changes";

/// Loads and validates `file` and prints its diagram.
pub fn diagram(file: &Path, format: Format) -> Result<(), String> {
    let cfg = gns_core::load_config(file).map_err(|e| e.to_string())?;
    let topo = cfg.build().map_err(|e| e.to_string())?;
    print!(
        "{}",
        match format {
            Format::Mermaid => mermaid(&topo),
            Format::Dot => dot(&topo),
        }
    );
    Ok(())
}

/// How one link is drawn.
enum Edge {
    /// One line for both directions (from end a to end b).
    Both(Vec<String>),
    /// One arrow per direction: a->b, b->a.
    Each(Vec<String>, Vec<String>),
}

/// A link to draw: its ends, whether both are routers, and its label lines.
struct DrawnLink {
    a: usize,
    b: usize,
    backbone: bool,
    edge: Edge,
}

fn drawn_links(topo: &Topology) -> Vec<DrawnLink> {
    (0..topo.links.len())
        .map(|l| {
            let (ab, ba) = (2 * l, 2 * l + 1);
            let (a, b) = (topo.dir_from(ab), topo.dir_to(ab));
            let backbone =
                topo.nodes[a].kind == NodeKind::Router && topo.nodes[b].kind == NodeKind::Router;
            let (full_ab, full_ba) = (label(topo, ab, true), label(topo, ba, true));
            let edge = if full_ab == full_ba {
                Edge::Both(if backbone {
                    full_ab
                } else {
                    label(topo, ab, false)
                })
            } else {
                Edge::Each(full_ab, full_ba)
            };
            DrawnLink {
                a,
                b,
                backbone,
                edge,
            }
        })
        .collect()
}

/// Label lines of direction `d`, unescaped.
fn label(topo: &Topology, d: DirId, with_queue: bool) -> Vec<String> {
    let p = topo.dir_params(d);
    let mut first = vec![rate(p.rate)];
    if p.burst > 0 {
        first.push(format!("burst {}", size(p.burst)));
    }
    let mut delay = duration(p.delay);
    if p.jitter.amount > 0 {
        delay.push_str(&format!(" ± {}", duration(p.jitter.amount)));
    }
    first.push(delay);
    for (name, s) in [
        ("loss", &p.loss),
        ("duplication", &p.duplicate),
        ("corruption", &p.corrupt),
        ("reordering", &p.reorder),
    ] {
        if let Some(t) = selector(name, s) {
            first.push(t);
        }
    }
    let mut lines = vec![first.join(" · ")];
    let mut queue = Vec::new();
    if with_queue {
        queue.push(format!("queue {}", queue_limit(p.queue)));
    }
    if p.qdisc != QueueDiscipline::DropTail {
        queue.push(p.qdisc.name().to_string());
    }
    if !queue.is_empty() {
        lines.push(queue.join(" · "));
    }
    if topo.timeline.touches(d) {
        lines.push(SCHEDULED.to_string());
    }
    lines
}

/// Mermaid flowchart of the topology.
pub fn mermaid(topo: &Topology) -> String {
    let ids = mermaid_ids(topo);
    let text = |lines: &[String]| -> String {
        lines
            .iter()
            .map(|l| mermaid_text(l))
            .collect::<Vec<_>>()
            .join("<br/>")
    };
    let mut out = String::from("flowchart LR\n");
    for (n, node) in topo.nodes.iter().enumerate() {
        let t = text(&node_lines(topo, n));
        match node.kind {
            NodeKind::Host => out.push_str(&format!("    {}([\"{t}\"]):::host\n", ids[n])),
            NodeKind::Router => out.push_str(&format!("    {}{{{{\"{t}\"}}}}:::router\n", ids[n])),
        }
    }
    for link in drawn_links(topo) {
        let (a, b) = (&ids[link.a], &ids[link.b]);
        let (line, arrow) = if link.backbone {
            ("===", "==>")
        } else {
            ("---", "-->")
        };
        match &link.edge {
            Edge::Both(l) => out.push_str(&format!("    {a} {line}|\"{}\"| {b}\n", text(l))),
            Edge::Each(ab, ba) => {
                out.push_str(&format!("    {a} {arrow}|\"{}\"| {b}\n", text(ab)));
                out.push_str(&format!("    {b} {arrow}|\"{}\"| {a}\n", text(ba)));
            }
        }
    }
    out.push_str("    classDef host fill:#e8f1fb,stroke:#3b6ea5,color:#1b2b3a\n");
    out.push_str("    classDef router fill:#fdf3e1,stroke:#b07a1e,color:#3a2b10\n");
    out
}

/// Graphviz DOT graph of the topology (a digraph: lines shared by both
/// directions have `dir=none`).
pub fn dot(topo: &Topology) -> String {
    let text = |lines: &[String]| -> String {
        lines
            .iter()
            .map(|l| dot_text(l))
            .collect::<Vec<_>>()
            .join("\\n")
    };
    let mut out = String::from("digraph topology {\n");
    out.push_str("    rankdir=LR;\n");
    out.push_str("    node [fontname=\"Helvetica\", fontsize=11];\n");
    out.push_str("    edge [fontname=\"Helvetica\", fontsize=10];\n");
    for (n, node) in topo.nodes.iter().enumerate() {
        let style = match node.kind {
            NodeKind::Host => {
                "shape=box, style=\"rounded,filled\", fillcolor=\"#e8f1fb\", color=\"#3b6ea5\""
            }
            NodeKind::Router => {
                "shape=hexagon, style=filled, fillcolor=\"#fdf3e1\", color=\"#b07a1e\""
            }
        };
        out.push_str(&format!(
            "    \"{}\" [label=\"{}\", {style}];\n",
            dot_text(&node.name),
            text(&node_lines(topo, n))
        ));
    }
    for link in drawn_links(topo) {
        let a = dot_text(&topo.nodes[link.a].name);
        let b = dot_text(&topo.nodes[link.b].name);
        let width = if link.backbone { ", penwidth=2" } else { "" };
        match &link.edge {
            Edge::Both(l) => out.push_str(&format!(
                "    \"{a}\" -> \"{b}\" [label=\"{}\", dir=none{width}];\n",
                text(l)
            )),
            Edge::Each(ab, ba) => {
                out.push_str(&format!(
                    "    \"{a}\" -> \"{b}\" [label=\"{}\"{width}];\n",
                    text(ab)
                ));
                out.push_str(&format!(
                    "    \"{b}\" -> \"{a}\" [label=\"{}\"{width}];\n",
                    text(ba)
                ));
            }
        }
    }
    out.push_str("}\n");
    out
}

/// Name and addresses of a node.
fn node_lines(topo: &Topology, n: usize) -> Vec<String> {
    std::iter::once(topo.nodes[n].name.clone())
        .chain(topo.node_addrs(n).map(|a| a.to_string()))
        .collect()
}

/// Words Mermaid's flowchart lexer reads as keywords, so they cannot be node
/// identifiers (compared in lower case to stay clear of case variants).
const MERMAID_RESERVED: &[&str] = &[
    "end",
    "subgraph",
    "graph",
    "flowchart",
    "style",
    "linkstyle",
    "classdef",
    "class",
    "click",
    "call",
    "href",
    "default",
    "interpolate",
    "direction",
    "_self",
    "_blank",
    "_parent",
    "_top",
];

/// Mermaid identifier of every node: the name with every character other
/// than `[A-Za-z0-9_]` replaced by `_`, prefixed with `n_` if it would
/// start with a digit or be a keyword, and suffixed with `_2`, `_3`, ... if
/// an earlier node already has it.
fn mermaid_ids(topo: &Topology) -> Vec<String> {
    let mut used = HashSet::new();
    topo.nodes
        .iter()
        .map(|node| {
            let mut base: String = node
                .name
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            if base.is_empty()
                || base.starts_with(|c: char| c.is_ascii_digit())
                || MERMAID_RESERVED.contains(&base.to_ascii_lowercase().as_str())
            {
                base.insert_str(0, "n_");
            }
            let mut id = base.clone();
            let mut k = 2;
            while !used.insert(id.clone()) {
                id = format!("{base}_{k}");
                k += 1;
            }
            id
        })
        .collect()
}

/// Text for a quoted Mermaid label. Mermaid replaces `#name;` and `#123;`
/// with HTML entities before parsing, so the characters that would end the
/// string (`"`), start an entity or a comment (`#`, `%`, `;`), be read as
/// HTML (`<`, `>`, `&`) or start a Markdown string (`` ` ``) are written as
/// such codes.
fn mermaid_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("#quot;"),
            '#' => out.push_str("#35;"),
            '%' => out.push_str("#37;"),
            ';' => out.push_str("#59;"),
            '&' => out.push_str("#amp;"),
            '<' => out.push_str("#lt;"),
            '>' => out.push_str("#gt;"),
            '`' => out.push_str("#96;"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// Text for a quoted DOT string: backslashes and quotes escaped, line breaks
/// as `\n`.
fn dot_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// `"100 Mbit/s"`, or `"unlimited rate"`.
fn rate(r: Rate) -> String {
    let Some(bps) = r.as_bps() else {
        return "unlimited rate".into();
    };
    let s = format_rate(bps);
    for (unit, human) in [
        ("gbit", "Gbit/s"),
        ("mbit", "Mbit/s"),
        ("kbit", "kbit/s"),
        ("bit", "bit/s"),
    ] {
        if let Some(n) = s.strip_suffix(unit) {
            return format!("{n} {human}");
        }
    }
    s
}

/// A duration in the largest unit that keeps it at least 1. Values with at
/// most two decimals in that unit are shown exactly (`"1.25 ms"`); others,
/// such as distance-derived delays, are rounded to one decimal (`"4.6 ms"`,
/// `"36.0 ms"`).
fn duration(ns: u64) -> String {
    let (unit, name): (u64, &str) = match ns {
        0 => return "0 ms".into(),
        n if n >= 1_000_000_000 => (1_000_000_000, "s"),
        n if n >= 1_000_000 => (1_000_000, "ms"),
        n if n >= 1_000 => (1_000, "µs"),
        _ => return format!("{ns} ns"),
    };
    let v = ns as f64 / unit as f64;
    let n = if ns.is_multiple_of(unit) {
        format!("{}", ns / unit)
    } else if ns.is_multiple_of(unit / 100) {
        format!("{v:.2}").trim_end_matches('0').to_string()
    } else {
        format!("{v:.1}")
    };
    format!("{n} {name}")
}

/// `"4 MiB"`, `"1500 B"`.
fn size(bytes: u64) -> String {
    let s = format_size(bytes);
    match s.find(|c: char| c.is_ascii_alphabetic()) {
        Some(i) => format!("{} {}", &s[..i], &s[i..]),
        None => s,
    }
}

fn queue_limit(q: QueueLimit) -> String {
    match q {
        QueueLimit::Packets(1) => "1 packet".into(),
        QueueLimit::Packets(n) => format!("{n} packets"),
        QueueLimit::Bytes(b) => size(b),
        QueueLimit::Time(t) => duration(t),
    }
}

/// A probability as a percentage with three significant digits.
fn percent(p: f64) -> String {
    let v = p * 100.0;
    if v <= 0.0 || !v.is_finite() {
        return "0%".into();
    }
    let decimals = (2 - v.log10().floor() as i32).max(0) as usize;
    let s = format!("{v:.decimals$}");
    let s = if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    };
    format!("{s}%")
}

/// Short description of a selection effect, `None` if it never applies.
/// Gilbert-Elliott models are shown as "bursty" with their long-run mean.
fn selector(name: &str, s: &Selector) -> Option<String> {
    if s.is_none() {
        return None;
    }
    Some(match s {
        Selector::Bernoulli { p } => format!("{name} {}", percent(*p)),
        Selector::GilbertElliott { .. } => format!("bursty {name} {}", percent(s.mean_rate())),
        Selector::EveryNth { n: 1 } => format!("{name} of every packet"),
        Selector::EveryNth { n } => format!("{name} every {}", ordinal(*n)),
        Selector::List { packets } if packets.len() == 1 => {
            format!("{name} of packet {}", packets[0])
        }
        Selector::List { packets } => format!("{name} of {} listed packets", packets.len()),
        Selector::None => return None,
    })
}

/// `"2nd packet"`, `"10th packet"`.
fn ordinal(n: u64) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix} packet")
}

#[cfg(test)]
mod tests {
    use super::*;
    use gns_core::{Event, EventAction, LinkOverrides, QueueDiscipline, Target, TopologyBuilder};
    use std::time::Duration;

    /// Names with dashes, dots, leading digits, Mermaid keywords and
    /// colliding sanitized forms; IPv6 addresses; percentages; a link named
    /// `end`; a scheduled change of one direction.
    fn awkward() -> Topology {
        let ms = Duration::from_millis;
        let mut b = TopologyBuilder::new();
        b.host("edge-1.lab").ip("fd00::1".parse().unwrap());
        b.host("edge_1_lab").ip("2001:db8::a".parse().unwrap());
        b.host("9to5").ip("10.0.0.9".parse().unwrap());
        b.host("end").ip("fd00::e".parse().unwrap());
        b.router("class");
        b.router("End.");
        b.router("r.1");
        b.link("edge-1.lab", "class")
            .name("end")
            .params(LinkOverrides::default().rate(Rate::mbit(10)).delay(ms(5)))
            .a_to_b(LinkOverrides::default().loss(Selector::bernoulli(0.125)));
        b.link("edge_1_lab", "class").params(
            LinkOverrides::default()
                .rate(Rate::gbit(1))
                .delay(Duration::from_micros(50))
                .jitter(ms(2))
                .loss(Selector::gilbert(0.01, 0.25)),
        );
        b.link("9to5", "End.")
            .params(LinkOverrides::default().delay(ms(1)));
        b.link("end", "r.1")
            .params(LinkOverrides::default().delay(ms(1)));
        b.link("class", "End.").params(
            LinkOverrides::default()
                .rate(Rate::mbit(100))
                .delay(ms(10))
                .queue(QueueLimit::Packets(1000))
                .qdisc(QueueDiscipline::fq_codel()),
        );
        b.link("End.", "r.1").params(
            LinkOverrides::default()
                .rate(Rate::mbit(50))
                .delay(ms(30))
                .queue(QueueLimit::Time(100_000_000)),
        );
        b.event(Event::new(
            1_000_000_000,
            Target::Direction("End.->r.1".into()),
            EventAction::Down {
                duration: Some(500_000_000),
            },
        ));
        b.build().unwrap()
    }

    /// The quoted strings of a Mermaid text (the labels): the odd fields
    /// when every line is split at `"`.
    fn labels(m: &str) -> Vec<String> {
        m.lines()
            .flat_map(|l| l.split('"').skip(1).step_by(2).map(String::from))
            .collect()
    }

    /// A label with `<br/>` and the entity codes removed.
    fn without_codes(label: &str) -> String {
        let mut s = label.replace("<br/>", "\n");
        for code in [
            "#quot;", "#35;", "#37;", "#59;", "#amp;", "#lt;", "#gt;", "#96;",
        ] {
            s = s.replace(code, "");
        }
        s
    }

    #[test]
    fn mermaid_identifiers_are_sanitized_and_unique() {
        let topo = awkward();
        let ids = mermaid_ids(&topo);
        assert_eq!(
            ids,
            [
                "edge_1_lab",
                "edge_1_lab_2",
                "n_9to5",
                "n_end",
                "n_class",
                "End_",
                "r_1"
            ]
        );
        let unique: HashSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
        for id in &ids {
            assert!(
                id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "{id}"
            );
            assert!(!id.starts_with(|c: char| c.is_ascii_digit()), "{id}");
            assert!(
                !MERMAID_RESERVED.contains(&id.to_ascii_lowercase().as_str()),
                "{id}"
            );
        }
        // Every statement starts with a known identifier.
        let m = mermaid(&topo);
        for line in m.lines().skip(1).filter(|l| !l.contains("classDef")) {
            let first = line.trim_start().split(['(', '{', ' ']).next().unwrap();
            assert!(ids.iter().any(|i| i == first), "{line}");
        }
    }

    #[test]
    fn mermaid_labels_are_escaped() {
        let m = mermaid(&awkward());
        let labels = labels(&m);
        assert!(labels.len() >= 7 + 6, "{m}");
        for l in &labels {
            let bare = without_codes(l);
            for c in ['"', '%', ';', '#', '<', '>', '&', '`'] {
                assert!(!bare.contains(c), "raw {c:?} in label {l:?}\n{m}");
            }
        }
        // The escaped text is still there, IPv6 colons unchanged.
        assert!(m.contains("edge-1.lab<br/>fd00::1"), "{m}");
        assert!(m.contains("2001:db8::a"), "{m}");
        assert!(m.contains("loss 12.5#37;"), "{m}");
        assert!(
            m.contains("1 Gbit/s · 50 µs ± 2 ms · bursty loss 3.85#37;"),
            "{m}"
        );
        // No raw ';' (a statement separator) outside the codes either.
        assert!(!without_codes(&m).contains(';'), "{m}");
    }

    #[test]
    fn mermaid_text_codes() {
        assert_eq!(
            mermaid_text("a\"b#c%d;e<f>g&h`i"),
            "a#quot;b#35;c#37;d#59;e#lt;f#gt;g#amp;h#96;i"
        );
        assert_eq!(
            mermaid_text("fd00::1 · 10 ms ± 1 µs"),
            "fd00::1 · 10 ms ± 1 µs"
        );
    }

    #[test]
    fn labels_show_the_resolved_parameters() {
        let m = mermaid(&awkward());
        // Host link with loss in one direction only: one arrow each way,
        // with the queue limit.
        assert!(
            m.contains("edge_1_lab -->|\"10 Mbit/s · 5 ms · loss 12.5#37;<br/>queue 1000 packets\"| n_class"),
            "{m}"
        );
        assert!(
            m.contains("n_class -->|\"10 Mbit/s · 5 ms<br/>queue 1000 packets\"| edge_1_lab"),
            "{m}"
        );
        // Symmetric host link: one line, no queue.
        assert!(
            m.contains("n_9to5 ---|\"unlimited rate · 1 ms\"| End_"),
            "{m}"
        );
        // Router link: thick, queue limit and the queue discipline.
        assert!(
            m.contains(
                "n_class ===|\"100 Mbit/s · 10 ms<br/>queue 1000 packets · fq_codel\"| End_"
            ),
            "{m}"
        );
        // One direction scheduled: thick arrows, marker on that one only.
        assert!(
            m.contains(
                "End_ ==>|\"50 Mbit/s · 30 ms<br/>queue 100 ms<br/>scheduled changes\"| r_1"
            ),
            "{m}"
        );
        assert!(
            m.contains("r_1 ==>|\"50 Mbit/s · 30 ms<br/>queue 100 ms\"| End_"),
            "{m}"
        );
    }

    #[test]
    fn dot_is_quoted() {
        assert_eq!(dot_text("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
        let d = dot(&awkward());
        assert!(
            d.starts_with("digraph topology {\n") && d.ends_with("}\n"),
            "{d}"
        );
        assert!(
            d.contains("\"edge-1.lab\" [label=\"edge-1.lab\\nfd00::1\", shape=box"),
            "{d}"
        );
        assert!(d.contains("\"End.\" [label=\"End.\", shape=hexagon"), "{d}");
        assert!(
            d.contains("\"class\" -> \"End.\" [label=\"100 Mbit/s · 10 ms\\nqueue 1000 packets · fq_codel\", dir=none, penwidth=2];"),
            "{d}"
        );
        // Every quote is either a delimiter or escaped: an even number of
        // unescaped quotes per line.
        for line in d.lines() {
            let unescaped = line.replace("\\\\", "").replace("\\\"", "");
            assert_eq!(unescaped.matches('"').count() % 2, 0, "{line}");
        }
    }

    #[test]
    fn units() {
        assert_eq!(duration(0), "0 ms");
        assert_eq!(duration(250), "250 ns");
        assert_eq!(duration(50_000), "50 µs");
        assert_eq!(duration(1_250_000), "1.25 ms");
        assert_eq!(duration(36_000_000), "36 ms");
        assert_eq!(duration(4_612_345), "4.6 ms");
        assert_eq!(duration(4_561_000), "4.6 ms");
        assert_eq!(duration(35_987_654), "36.0 ms");
        assert_eq!(duration(1_500_000_000), "1.5 s");
        assert_eq!(rate(Rate::gbit(10)), "10 Gbit/s");
        assert_eq!(rate(Rate::bps(1_500_000)), "1.5 Mbit/s");
        assert_eq!(rate(Rate::kbit(64)), "64 kbit/s");
        assert_eq!(rate(Rate::Unlimited), "unlimited rate");
        assert_eq!(size(4 << 20), "4 MiB");
        assert_eq!(queue_limit(QueueLimit::Packets(1)), "1 packet");
        assert_eq!(percent(0.0005), "0.05%");
        assert_eq!(percent(0.010_731_7), "1.07%");
        assert_eq!(percent(0.5), "50%");
        assert_eq!(percent(1.0), "100%");
        assert_eq!(
            selector("loss", &Selector::EveryNth { n: 22 }).unwrap(),
            "loss every 22nd packet"
        );
        assert_eq!(
            selector("loss", &Selector::list(vec![3, 9])).unwrap(),
            "loss of 2 listed packets"
        );
        assert_eq!(selector("loss", &Selector::None), None);
    }
}
