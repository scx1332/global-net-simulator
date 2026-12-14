//! `gns run`: traffic generators through a topology.

use crate::report;
use clap::{Args, ValueEnum};
use gns::flows::{RunOptions, run_flows};
use gns::placement::{Placement, expected_load};
use gns::{Network, RtConfig, ValidityThresholds};
use gns_core::capture::{CapturePoint, CaptureSink, PcapngWriter};
use gns_core::config::{parse_arrivals, parse_flow_rate, parse_sizes};
use gns_core::observe::{DEFAULT_FLOW_LIMIT, Sample};
use gns_core::traffic::{Arrivals, FlowSpec, Observation, run_virtual_observed};
use gns_core::units::{parse_duration, parse_percent, parse_size};
use gns_core::{DirId, Topology};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Args)]
pub struct RunArgs {
    /// Topology file (TOML).
    file: PathBuf,
    /// Run in virtual time (deterministic, as fast as the CPU allows).
    #[arg(long = "virtual")]
    virtual_time: bool,
    /// Sending duration, e.g. "3s".
    #[arg(long, default_value = "2s", value_parser = duration)]
    duration: u64,
    /// Flow "FROM->TO[,rate=R][,size=N][,start=D][,duration=D][,port=P][,ipv6][,name=X]";
    /// replaces the file's flows. Rate is an IP-level bit rate or "max";
    /// default 10mbit. Size is the UDP payload, default 1200.
    #[arg(long = "flow")]
    flows: Vec<String>,
    /// Override the topology's seed.
    #[arg(long)]
    seed: Option<u64>,
    /// Worker threads (real time); 0 chooses automatically.
    #[arg(long, default_value_t = 0)]
    workers: usize,
    /// Assignment of links to workers (real time): "flows" balances the
    /// expected load of the run's flows, "auto" weighs every link the same.
    #[arg(long, value_enum, default_value_t = PlacementArg::Flows)]
    placement: PlacementArg,
    /// Spin budget of the workers (real time): 0 sleeps until each
    /// deadline (releases a few microseconds late, little CPU); "50us"
    /// spins before deadlines (sub-microsecond releases, up to a core per
    /// busy worker).
    #[arg(long, default_value = "0", value_parser = duration)]
    spin: u64,
    /// Use the spin budget as given instead of adapting it to the observed
    /// oversleep of the workers' naps.
    #[arg(long)]
    fixed_spin: bool,
    /// Longest single sleep of a worker while packets are pending.
    #[arg(long, default_value = "1ms", value_parser = duration)]
    max_nap: u64,
    /// How long an idle worker keeps napping before it parks until woken.
    #[arg(long, default_value = "1s", value_parser = duration)]
    linger: u64,
    /// Timer slack of the workers (real time, Linux): a duration, or
    /// "default" to keep the operating system's.
    #[arg(long, default_value = "1ns")]
    timer_slack: String,
    /// Print per-direction link statistics.
    #[arg(long)]
    links: bool,
    /// Count and print packets per flow (5-tuple).
    #[arg(long)]
    flow_stats: bool,
    /// Most flows counted individually with --flow-stats.
    #[arg(long, default_value_t = DEFAULT_FLOW_LIMIT)]
    flow_limit: usize,
    /// Capture packets into a pcapng file at these points: directions
    /// ("a->b", "<link>:a->b") or hosts, comma-separated.
    #[arg(long, value_delimiter = ',')]
    capture: Vec<String>,
    /// File for --capture.
    #[arg(long, default_value = "capture.pcapng")]
    capture_file: PathBuf,
    /// Bytes kept of each captured packet (0: all).
    #[arg(long, default_value_t = 0)]
    snaplen: u32,
    /// Largest capture file size, e.g. "100MB" (0: no limit).
    #[arg(long, default_value = "0B", value_parser = size)]
    capture_limit: u64,
    /// Write periodic per-direction samples to this file: CSV if the name
    /// ends in ".csv", JSON lines otherwise.
    #[arg(long)]
    series: Option<PathBuf>,
    /// Sampling interval for --series.
    #[arg(long, default_value = "100ms", value_parser = duration)]
    interval: u64,
    /// Directions sampled for --series (default: all), comma-separated.
    #[arg(long, value_delimiter = ',')]
    series_links: Vec<String>,
    /// Validity threshold (real time): largest p99 release error.
    #[arg(long, default_value = "200us", value_parser = duration)]
    valid_p99: u64,
    /// Validity threshold (real time): largest p99.9 release error.
    #[arg(long, default_value = "1ms", value_parser = duration)]
    valid_p999: u64,
    /// Validity threshold (real time): largest fraction of late admissions.
    #[arg(long, default_value = "0.1%")]
    valid_late: String,
    /// Exit with an error if the real-time run is not valid.
    #[arg(long)]
    require_valid: bool,
    /// Print JSON (reports and full snapshot) instead of tables.
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PlacementArg {
    /// Balance the expected load of the run's flows.
    Flows,
    /// Group links by router, all weighing the same.
    Auto,
    /// Link l on worker l % workers.
    RoundRobin,
}

pub fn size(s: &str) -> Result<u64, String> {
    parse_size(s)
}

pub fn duration(s: &str) -> Result<u64, String> {
    parse_duration(s)
}

/// Parses a `--flow` specification.
pub fn parse_flow(s: &str, index: usize) -> Result<FlowSpec, String> {
    let mut parts = s.split(',');
    let head = parts.next().unwrap_or_default();
    let (from, to) = head
        .split_once("->")
        .ok_or_else(|| format!("flow '{s}': expected FROM->TO first"))?;
    let mut f = FlowSpec::cbr(from.trim(), to.trim(), gns_core::Rate::mbit(10));
    f.name = format!("{}->{}#{index}", f.from, f.to);
    for p in parts {
        let (k, v) = p.split_once('=').unwrap_or((p, ""));
        let bad = |e: String| format!("flow '{s}': {k}: {e}");
        match k.trim() {
            "rate" => f.rate = parse_flow_rate(v).map_err(bad)?,
            "poisson" => f.arrivals = Arrivals::Poisson,
            "on" | "off" => {
                let d = parse_duration(v).map_err(bad)?;
                let (mut on, mut off) = match f.arrivals {
                    Arrivals::OnOff { on, off } => (Some(on), Some(off)),
                    _ => (None, None),
                };
                if k.trim() == "on" {
                    on = Some(d);
                } else {
                    off = Some(d);
                }
                f.arrivals = match (on, off) {
                    (Some(on), Some(off)) => parse_arrivals("on_off", Some(on), Some(off))?,
                    // Completed when the other half is given.
                    (Some(on), None) => Arrivals::OnOff { on, off: 0 },
                    (None, Some(off)) => Arrivals::OnOff { on: 0, off },
                    (None, None) => unreachable!(),
                };
            }
            "sizes" => f.sizes = parse_sizes(v).map_err(bad)?,
            "size" => f.size = v.parse().map_err(|_| bad("not a number".into()))?,
            "start" => f.start = parse_duration(v).map_err(bad)?,
            "duration" => f.duration = Some(parse_duration(v).map_err(bad)?),
            "port" => f.port = v.parse().map_err(|_| bad("not a port".into()))?,
            "ipv6" => f.ipv6 = true,
            "name" => f.name = v.to_string(),
            other => return Err(format!("flow '{s}': unknown key '{other}'")),
        }
    }
    f.validate()?;
    Ok(f)
}

pub fn timer_slack(s: &str) -> Result<Option<Duration>, String> {
    if s == "default" {
        Ok(None)
    } else {
        parse_duration(s).map(|n| Some(Duration::from_nanos(n)))
    }
}

fn points(topo: &Topology, names: &[String]) -> Result<Vec<CapturePoint>, String> {
    names
        .iter()
        .map(|n| CapturePoint::parse(topo, n.trim()))
        .collect()
}

fn directions(topo: &Topology, names: &[String]) -> Result<Vec<DirId>, String> {
    names
        .iter()
        .map(|n| {
            topo.find_direction(n.trim())
                .ok_or_else(|| format!("no direction '{n}' (use \"from->to\" or \"<link>:a->b\")"))
        })
        .collect()
}

fn capture_sink(args: &RunArgs) -> Result<Box<dyn CaptureSink>, String> {
    let f = std::fs::File::create(&args.capture_file)
        .map_err(|e| format!("{}: {e}", args.capture_file.display()))?;
    let mut w = PcapngWriter::new(std::io::BufWriter::new(f))
        .map_err(|e| format!("{}: {e}", args.capture_file.display()))?;
    w.set_snaplen(args.snaplen);
    w.set_limit(args.capture_limit);
    Ok(Box::new(w))
}

fn write_series(path: &Path, samples: &[Sample]) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    let f = std::fs::File::create(path).map_err(err)?;
    let mut w = std::io::BufWriter::new(f);
    let csv = path.extension().is_some_and(|e| e == "csv");
    if csv {
        writeln!(w, "{}", Sample::csv_header()).map_err(err)?;
    }
    for s in samples {
        if csv {
            writeln!(w, "{}", s.csv_row()).map_err(err)?;
        } else {
            let line = serde_json::to_string(s).map_err(|e| e.to_string())?;
            writeln!(w, "{line}").map_err(err)?;
        }
    }
    w.flush().map_err(err)
}

pub fn run(args: RunArgs) -> Result<(), String> {
    let cfg = gns_core::load_config(&args.file).map_err(|e| e.to_string())?;
    let mut topo = cfg.build().map_err(|e| e.to_string())?;
    if let Some(seed) = args.seed {
        topo.settings.seed = seed;
    }
    let flows: Vec<FlowSpec> = if args.flows.is_empty() {
        cfg.flows.clone()
    } else {
        args.flows
            .iter()
            .enumerate()
            .map(|(i, s)| parse_flow(s, i))
            .collect::<Result<_, _>>()?
    };
    if flows.is_empty() {
        return Err("no flows: add [[flow]] sections or --flow".into());
    }
    for f in &flows {
        if let Arrivals::OnOff { on, off } = f.arrivals
            && (on == 0 || off == 0)
        {
            return Err(format!("flow '{}': give both on= and off=", f.name));
        }
    }
    let topo = Arc::new(topo);
    let capture_points = points(&topo, &args.capture)?;
    let series_dirs = directions(&topo, &args.series_links)?;
    if args.series.is_some() && args.interval == 0 {
        return Err("--interval must be positive".into());
    }
    if args.virtual_time {
        let t0 = std::time::Instant::now();
        let obs = Observation {
            sample_interval: if args.series.is_some() {
                args.interval
            } else {
                0
            },
            sample_dirs: series_dirs,
            flow_limit: args.flow_stats.then_some(args.flow_limit),
            capture: if capture_points.is_empty() {
                None
            } else {
                Some((capture_points, capture_sink(&args)?))
            },
        };
        let (run, sink) = run_virtual_observed(topo, &flows, args.duration, obs)?;
        let wall = t0.elapsed();
        if let Some(path) = &args.series {
            write_series(path, &run.samples)?;
        }
        if let Some(s) = &sink
            && s.packets_skipped() > 0
        {
            eprintln!(
                "capture: {} packets not written (size limit)",
                s.packets_skipped()
            );
        }
        if args.json {
            let v = serde_json::json!({
                "mode": "virtual",
                "duration_ns": args.duration,
                "end_ns": run.end,
                "reports": run.reports,
                "flows": run.flows.as_ref().map(|f| f.entries()),
                "snapshot": run.snapshot,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?
            );
        } else {
            println!(
                "virtual time: {} s of traffic, network idle at {:.3} s, computed in {:.3} s",
                args.duration as f64 / 1e9,
                run.end as f64 / 1e9,
                wall.as_secs_f64()
            );
            print!("{}", report::flows(&run.reports));
            if args.links {
                print!("\n{}", report::links(&run.snapshot, false));
            }
            if let Some(f) = &run.flows {
                print!("\n{}", report::flow_table(f));
            }
        }
        return Ok(());
    }
    let placement = match args.placement {
        PlacementArg::Flows => Placement::Weighted(expected_load(&topo, &flows)),
        PlacementArg::Auto => Placement::Auto,
        PlacementArg::RoundRobin => Placement::RoundRobin,
    };
    let rt = RtConfig {
        workers: args.workers,
        spin: Duration::from_nanos(args.spin),
        adaptive_spin: !args.fixed_spin,
        max_nap: Duration::from_nanos(args.max_nap),
        linger: Duration::from_nanos(args.linger),
        timer_slack: timer_slack(&args.timer_slack)?,
        placement,
        ..RtConfig::default()
    };
    let thresholds = ValidityThresholds {
        release_error_p99: args.valid_p99,
        release_error_p999: args.valid_p999,
        late_admission_fraction: parse_percent(&args.valid_late)?,
    };
    let net = Network::start(topo, rt).map_err(|e| e.to_string())?;
    let workers = net.config().workers;
    if args.flow_stats {
        net.set_flow_accounting(Some(args.flow_limit))
            .map_err(|e| e.to_string())?;
    }
    let capture = if capture_points.is_empty() {
        None
    } else {
        Some(
            net.start_capture(&capture_points, capture_sink(&args)?, 0)
                .map_err(|e| e.to_string())?,
        )
    };
    if args.series.is_some() {
        net.start_sampling(Duration::from_nanos(args.interval), &series_dirs)
            .map_err(|e| e.to_string())?;
    }
    let opts = RunOptions {
        duration: Duration::from_nanos(args.duration),
        spin: Duration::from_nanos(args.spin),
        ..RunOptions::default()
    };
    let run = run_flows(&net, &flows, &opts)?;
    let validity = net.validity(&run.snapshot, &thresholds);
    let flow_table = args.flow_stats.then(|| net.flows(args.flow_limit));
    if let Some(path) = &args.series {
        write_series(path, &net.take_samples())?;
    }
    if let Some(c) = capture {
        let r = c.finish().map_err(|e| format!("capture: {e}"))?;
        if r.dropped > 0 || r.skipped > 0 {
            eprintln!(
                "capture: {} packets written, {} lost (writer behind), {} not written (size limit)",
                r.captured - r.skipped,
                r.dropped,
                r.skipped
            );
        }
    }
    drop(net);
    if args.json {
        let v = serde_json::json!({
            "mode": "real-time",
            "duration_ns": args.duration,
            "workers": workers,
            "drained": run.drained,
            "validity": validity,
            "reports": run.reports,
            "flows": flow_table.as_ref().map(|f| f.entries()),
            "snapshot": run.snapshot,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "real time: {} s of traffic, {} workers, spin up to {}, wall {:.3} s{}",
            args.duration as f64 / 1e9,
            workers,
            gns_core::units::format_duration(args.spin),
            run.elapsed.as_secs_f64(),
            if run.drained {
                ""
            } else {
                " (network did not drain)"
            }
        );
        print!("{}", report::flows(&run.reports));
        if args.links {
            print!("\n{}", report::links(&run.snapshot, true));
        }
        if let Some(f) = &flow_table {
            print!("\n{}", report::flow_table(f));
        }
        print!("\n{validity}");
    }
    if !validity.valid {
        eprintln!(
            "warning: this real-time run is not a valid model run (see the validity summary)"
        );
        if args.require_valid {
            return Err("run not valid".into());
        }
    }
    Ok(())
}
