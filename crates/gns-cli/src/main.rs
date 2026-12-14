//! `gns`: command line tool of the global-net-simulator.

mod bench;
mod diagram;
mod report;
mod run;
mod validate;

use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "gns", version, about = "User-space network simulator")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Validate a topology file and print nodes, links with resolved
    /// parameters, and routes.
    Check {
        /// Topology file (TOML).
        file: PathBuf,
    },
    /// Print a topology as a diagram (Mermaid flowchart or Graphviz DOT)
    /// with the resolved parameters of every link.
    Diagram {
        /// Topology file (TOML).
        file: PathBuf,
        /// Output format.
        #[arg(long, value_enum, default_value_t = diagram::Format::Mermaid)]
        format: diagram::Format,
    },
    /// Run traffic through a topology in real time (default) or virtual time.
    Run(run::RunArgs),
    /// Measure the simulator's own throughput ceiling and timing accuracy.
    Bench {
        #[command(subcommand)]
        which: bench::BenchCommand,
    },
    /// Check the model against closed-form results and the real-time
    /// driver against virtual time (see docs/validation.md).
    Validate(validate::ValidateArgs),
    /// List the built-in link profiles.
    Profiles,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Check { file } => check(&file),
        Command::Diagram { file, format } => diagram::diagram(&file, format),
        Command::Run(args) => run::run(args),
        Command::Bench { which } => bench::bench(which),
        Command::Validate(args) => validate::validate(args),
        Command::Profiles => {
            profiles();
            Ok(())
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn check(file: &Path) -> Result<(), String> {
    let cfg = gns_core::load_config(file).map_err(|e| e.to_string())?;
    let topo = cfg.build().map_err(|e| e.to_string())?;
    print!("{}", topo.describe());
    if !cfg.flows.is_empty() {
        println!("\nflows:");
        for f in &cfg.flows {
            println!(
                "  {:<20} {} -> {} rate {} size {}{}",
                f.name,
                f.from,
                f.to,
                f.rate_label(),
                f.size,
                if f.ipv6 { " ipv6" } else { "" }
            );
        }
    }
    Ok(())
}

fn profiles() {
    use gns_core::{LinkParams, profiles::builtin_profiles};
    for p in builtin_profiles() {
        println!("{}: {}", p.name, p.description);
        for (side, label) in [(0, "a->b"), (1, "b->a")] {
            let mut params = LinkParams::default();
            let no_geo = || Err("no geo".to_string());
            let _ = p.both.apply_to(&mut params, &no_geo);
            let dir = if side == 0 { &p.a_to_b } else { &p.b_to_a };
            let _ = dir.apply_to(&mut params, &no_geo);
            println!("    {label}  {}", params.summary());
        }
    }
}
