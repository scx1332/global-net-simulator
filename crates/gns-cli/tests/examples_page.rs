//! Keeps `examples/README.md` true to the example files. The page is rebuilt
//! from every `examples/*.toml`: the description (first paragraph of the
//! leading comment), the Mermaid diagram printed by `gns diagram`, the
//! scheduled events and the flows of the resolved configuration, and the
//! `gns ...` commands of the leading comment. The test fails if the
//! committed page differs; to rewrite it:
//!
//! ```text
//! GNS_UPDATE_EXAMPLES=1 cargo test -p gns-cli --test examples_page
//! ```

use gns_core::traffic::FlowSpec;
use gns_core::{Config, Topology};
use std::path::{Path, PathBuf};
use std::process::Command;

const REGENERATE: &str = "GNS_UPDATE_EXAMPLES=1 cargo test -p gns-cli --test examples_page";

/// Examples in page order; files not listed here follow in name order.
const ORDER: &[&str] = &[
    "two-hosts",
    "transatlantic",
    "shared-bottleneck",
    "mobile",
    "world",
];

/// Page header; `{regenerate}` stands for [`REGENERATE`].
const INTRO: &str = "\
# Example topologies

One diagram per example file in this directory, printed by
`gns diagram examples/<name>.toml` from the resolved topology (profiles,
defaults and geographic delays applied). Rounded boxes are hosts with their
addresses, hexagons are routers. A link label gives the rate and the one-way
delay, then the jitter (±), the loss and the other impairments when set;
\"bursty loss\" is a Gilbert-Elliott model, shown with its long-run mean.
Thick lines are links between routers; their labels add the queue limit. A
queue discipline other than drop-tail is named on the link. Where the two
directions of a link differ, each direction has its own arrow and queue
limit. \"scheduled changes\" marks a link or direction that the example's
timeline changes during the run; the events are listed below the diagram.

This page is generated. After changing an example, regenerate it with

```
{regenerate}
```
";

fn examples_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples")
}

/// Example names (file stems) in page order.
fn example_names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(examples_dir())
        .expect("examples directory")
        .map(|e| e.expect("directory entry").path())
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort_by_key(|n| {
        (
            ORDER.iter().position(|o| o == n).unwrap_or(ORDER.len()),
            n.clone(),
        )
    });
    names
}

/// The first paragraph of the leading comment block, and its command lines
/// (comment lines starting with `gns `).
fn leading_comment(src: &str) -> (String, Vec<String>) {
    let mut paragraph: Vec<&str> = Vec::new();
    let mut in_first = true;
    let mut commands = Vec::new();
    for line in src.lines() {
        let Some(text) = line.strip_prefix('#') else {
            break;
        };
        let text = text.trim();
        if text.is_empty() {
            in_first &= paragraph.is_empty();
            continue;
        }
        if in_first {
            paragraph.push(text);
        }
        if text.starts_with("gns ") {
            commands.push(text.to_string());
        }
    }
    (paragraph.join(" "), commands)
}

/// `gns diagram FILE`, the same code path as the command line.
fn diagram(file: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_gns"))
        .arg("diagram")
        .arg(file)
        .output()
        .expect("run gns diagram");
    assert!(
        out.status.success(),
        "gns diagram {}: {}",
        file.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("UTF-8 diagram")
}

/// A Markdown table cell.
fn cell(s: &str) -> String {
    s.replace('|', "\\|").replace('<', "&lt;")
}

/// A table cell in code style (`|` still needs escaping inside a table).
fn code_cell(s: &str) -> String {
    format!("`{}`", s.replace('|', "\\|"))
}

/// A time in the largest unit that keeps it at least 1, with up to three
/// decimals: `"1.5 s"`, `"500 ms"`, `"0 s"`.
fn human_duration(ns: u64) -> String {
    let (unit, name) = match ns {
        0 => return "0 s".into(),
        n if n >= 1_000_000_000 => (1e9, "s"),
        n if n >= 1_000_000 => (1e6, "ms"),
        n if n >= 1_000 => (1e3, "µs"),
        _ => (1.0, "ns"),
    };
    let v = format!("{:.3}", ns as f64 / unit);
    format!("{} {name}", v.trim_end_matches('0').trim_end_matches('.'))
}

/// The flow's rate label with the rate in spaced units
/// (`"20mbit poisson"` -> `"20 Mbit/s poisson"`).
fn flow_rate(f: &FlowSpec) -> String {
    let label = f.rate_label();
    let (first, rest) = label.split_once(' ').unwrap_or((&label, ""));
    let mut rate = first.to_string();
    for (unit, human) in [
        ("gbit", "Gbit/s"),
        ("mbit", "Mbit/s"),
        ("kbit", "kbit/s"),
        ("bit", "bit/s"),
    ] {
        if let Some(n) = first.strip_suffix(unit)
            && !n.is_empty()
            && n.chars().all(|c| c.is_ascii_digit() || c == '.')
        {
            rate = format!("{n} {human}");
            break;
        }
    }
    if rest.is_empty() {
        rate
    } else {
        format!("{rate} {rest}")
    }
}

fn flow_active(f: &FlowSpec) -> String {
    match (f.start, f.duration) {
        (0, None) => "whole run".into(),
        (s, None) => format!("from {}", human_duration(s)),
        (s, Some(d)) => format!(
            "{} to {}",
            human_duration(s),
            human_duration(s.saturating_add(d))
        ),
    }
}

fn flows_table(cfg: &Config) -> Vec<String> {
    if cfg.flows.is_empty() {
        return Vec::new();
    }
    let mut out = vec![
        "Built-in traffic of this example:".to_string(),
        String::new(),
        "| flow | from | to | rate | payload | active |".to_string(),
        "|---|---|---|---|---|---|".to_string(),
    ];
    for f in &cfg.flows {
        let payload = format!("{} bytes{}", f.size, if f.ipv6 { " over IPv6" } else { "" });
        out.push(format!(
            "| {} | {} | {} | {} | {} | {} |",
            cell(&f.name),
            cell(&f.from),
            cell(&f.to),
            cell(&flow_rate(f)),
            cell(&payload),
            cell(&flow_active(f))
        ));
    }
    out.push(String::new());
    out
}

/// The scheduled events, with their target as `gns check` names it.
fn events_table(topo: &Topology) -> Vec<String> {
    let events = topo.timeline.events();
    if events.is_empty() {
        return Vec::new();
    }
    let mut out = vec![
        "Scheduled changes:".to_string(),
        String::new(),
        "| link or direction | event |".to_string(),
        "|---|---|".to_string(),
    ];
    for (dirs, e) in events {
        let target = if dirs.len() == 2 && dirs[0] / 2 == dirs[1] / 2 {
            topo.links[dirs[0] / 2].name.clone()
        } else {
            dirs.iter()
                .map(|&d| topo.dir_name(d))
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push(format!(
            "| {} | {} |",
            code_cell(&target),
            code_cell(&e.to_string())
        ));
    }
    out.push(String::new());
    out
}

fn section(name: &str) -> Vec<String> {
    let file = examples_dir().join(format!("{name}.toml"));
    let src = std::fs::read_to_string(&file).expect("read example");
    let (description, commands) = leading_comment(&src);
    assert!(
        !description.is_empty(),
        "{name}.toml has no leading comment describing it"
    );
    let cfg = gns_core::load_config(&file).unwrap_or_else(|e| panic!("{name}.toml: {e}"));
    let topo = cfg.build().unwrap_or_else(|e| panic!("{name}.toml: {e}"));

    let mut out = vec![
        format!("## {name}"),
        String::new(),
        description,
        String::new(),
    ];
    out.push("```mermaid".into());
    out.extend(diagram(&file).lines().map(String::from));
    out.push("```".into());
    out.push(String::new());
    out.extend(events_table(&topo));
    out.extend(flows_table(&cfg));
    if !commands.is_empty() {
        out.push("```".into());
        out.extend(commands);
        out.push("```".into());
        out.push(String::new());
    }
    out
}

fn page() -> String {
    let intro = INTRO.replace("{regenerate}", REGENERATE);
    let mut lines: Vec<String> = intro.lines().map(String::from).collect();
    lines.push(String::new());
    for name in example_names() {
        lines.extend(section(&name));
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n") + "\n"
}

#[test]
fn examples_page_is_current() {
    let expected = page();
    let path = examples_dir().join("README.md");
    if std::env::var_os("GNS_UPDATE_EXAMPLES").is_some_and(|v| v == "1") {
        std::fs::write(&path, &expected).expect("write examples/README.md");
        eprintln!("rewrote examples/README.md");
        return;
    }
    let committed = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .replace("\r\n", "\n");
    if committed == expected {
        return;
    }
    let line = committed
        .lines()
        .zip(expected.lines())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| committed.lines().count().min(expected.lines().count()));
    panic!(
        "examples/README.md is out of date (first difference at line {}):\n\
         \x20 page:     {:?}\n\
         \x20 expected: {:?}\n\
         Regenerate it with:\n\
         \x20 {REGENERATE}",
        line + 1,
        committed.lines().nth(line).unwrap_or("<end of file>"),
        expected.lines().nth(line).unwrap_or("<end of file>"),
    );
}

#[test]
fn leading_comment_parts() {
    let src = "# First line\n# continues.\n#\n#   gns check x.toml\n#   gns run x.toml --virtual\n\
               #\n# Later paragraph.\n\n[simulation]\n# gns not a command\n";
    let (d, c) = leading_comment(src);
    assert_eq!(d, "First line continues.");
    assert_eq!(c, ["gns check x.toml", "gns run x.toml --virtual"]);
}

#[test]
fn table_units() {
    assert_eq!(human_duration(0), "0 s");
    assert_eq!(human_duration(1_500_000_000), "1.5 s");
    assert_eq!(human_duration(500_000_000), "500 ms");
    assert_eq!(human_duration(250), "250 ns");
    assert_eq!(code_cell("a|b"), "`a\\|b`");
    assert_eq!(cell("a|<b>"), "a\\|&lt;b>");
}
