//! `gns run`: traffic generators through a topology.

use crate::report;
use clap::Args;
use gns::flows::{RunOptions, run_flows};
use gns::{Network, RtConfig, overload_drops};
use gns_core::config::parse_flow_rate;
use gns_core::traffic::{FlowSpec, run_virtual};
use gns_core::units::parse_duration;
use std::path::PathBuf;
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
    /// Worker threads (real time).
    #[arg(long, default_value_t = 2)]
    workers: usize,
    /// Spin budget of the workers (real time), e.g. "50us" or "0".
    #[arg(long, default_value = "50us", value_parser = duration)]
    spin: u64,
    /// Timer slack of the workers (real time, Linux): a duration, or
    /// "default" to keep the operating system's.
    #[arg(long, default_value = "1ns")]
    timer_slack: String,
    /// Print per-direction link statistics.
    #[arg(long)]
    links: bool,
    /// Print JSON (reports and full snapshot) instead of tables.
    #[arg(long)]
    json: bool,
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
    let topo = Arc::new(topo);
    if args.virtual_time {
        let t0 = std::time::Instant::now();
        let run = run_virtual(topo, &flows, args.duration)?;
        let wall = t0.elapsed();
        if args.json {
            let v = serde_json::json!({
                "mode": "virtual",
                "duration_ns": args.duration,
                "end_ns": run.end,
                "reports": run.reports,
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
        }
        return Ok(());
    }
    let rt = RtConfig {
        workers: args.workers,
        spin: Duration::from_nanos(args.spin),
        timer_slack: timer_slack(&args.timer_slack)?,
        ..RtConfig::default()
    };
    let net = Network::start(topo, rt).map_err(|e| e.to_string())?;
    let opts = RunOptions {
        duration: Duration::from_nanos(args.duration),
        spin: Duration::from_nanos(args.spin),
        ..RunOptions::default()
    };
    let run = run_flows(&net, &flows, &opts)?;
    let overload = overload_drops(&run.snapshot);
    drop(net);
    if args.json {
        let v = serde_json::json!({
            "mode": "real-time",
            "duration_ns": args.duration,
            "drained": run.drained,
            "overload_drops": overload,
            "reports": run.reports,
            "snapshot": run.snapshot,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "real time: {} s of traffic, {} workers, spin {}, wall {:.3} s{}",
            args.duration as f64 / 1e9,
            args.workers,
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
    }
    if overload > 0 {
        eprintln!(
            "warning: {overload} packets dropped because the simulator could not keep up \
             (overload); this run is not a valid model run"
        );
    }
    Ok(())
}
