use clap::{Parser, Subcommand};
use nova_scale::{nodes, preserve, suites, trace, SEED};
use std::{io::Write, path::PathBuf, process::ExitCode};

/// Simulate Nova at scale. Each scenario is one JSON record on stdout.
#[derive(Parser)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// The first measured design.
    Baseline {
        #[arg(long, default_value_t = SEED)]
        seed: u64,
        #[arg(long, default_value_t = 50_000, value_parser = clap::value_parser!(u64).range(1..))]
        trials: u64,
    },
    /// Routed search and coordinated replication.
    After {
        #[arg(long, default_value_t = SEED)]
        seed: u64,
    },
    /// Lookup, idle traffic and volunteer choice.
    Discovery {
        #[arg(long, default_value_t = SEED)]
        seed: u64,
    },
    /// Outages of the recorded and ideal layouts.
    Availability {
        #[arg(long, default_value_t = SEED)]
        seed: u64,
    },
    /// Version propagation, preservation groups, loss over time and ranked search.
    Network {
        #[arg(long, default_value_t = SEED)]
        seed: u64,
    },
    /// What compression does to transfers and to the space of volunteers, on lines and devices of every speed.
    Compression {
        #[arg(long, default_value_t = SEED)]
        seed: u64,
    },
    /// Loss from a private preservation group over years, under the shipped repair rules and proposed ones.
    Preserve {
        #[arg(long, default_value_t = SEED)]
        seed: u64,
        #[command(flatten)]
        effort: preserve::Effort,
        /// Run only the scenario with this name.
        #[arg(long)]
        only: Option<String>,
    },
    /// One run of each model, event by event, as a single JSON object for drawing.
    Trace {
        #[arg(long, default_value_t = SEED)]
        seed: u64,
    },
    /// Run a preservation group of real nodes. Use a fresh network namespace.
    Groups(Cli),
    /// Time how soon a group of real nodes replaces a lost member's copies.
    Repair {
        #[command(flatten)]
        cli: Cli,
        #[command(flatten)]
        options: nodes::Repair,
    },
    /// Measure how a seed's introductions rotate among 24 real nodes.
    SeedSample(Cli),
    /// Exchange an index across two subnets. Run through routed.sh.
    Routed(Cli),
    /// Put real nodes on a network that misbehaves. Run through lab.sh. Without a name, list the scenarios.
    #[cfg(target_os = "linux")]
    Lab {
        #[command(flatten)]
        cli: Cli,
        scenario: Option<String>,
    },
}

#[derive(clap::Args)]
struct Cli {
    #[arg(long, default_value = "target/release/nova-cli")]
    cli: PathBuf,
}

fn main() -> ExitCode {
    let emit = |row: serde_json::Value| {
        println!("{row}");
        let _ = std::io::stdout().flush();
    };
    let suite = match Args::parse().command {
        Command::Baseline { seed, trials } => suites::baseline(seed, trials),
        Command::After { seed } => suites::after(seed),
        Command::Discovery { seed } => suites::discovery(seed),
        Command::Availability { seed } => suites::availability(seed),
        Command::Network { seed } => suites::network(seed),
        Command::Compression { seed } => suites::compression(seed),
        Command::Preserve { seed, effort, only } => suites::preserve(seed, effort, only.as_deref()),
        Command::Trace { seed } => {
            emit(trace::trace(seed));
            return ExitCode::SUCCESS;
        }
        Command::Groups(Cli { cli }) => return report(nodes::groups(&cli, emit)),
        Command::Repair { cli: Cli { cli }, options } => return report(nodes::repair(&cli, options, emit)),
        Command::SeedSample(Cli { cli }) => return report(nodes::seed_sample(&cli, emit)),
        Command::Routed(Cli { cli }) => return report(nodes::routed(&cli, emit)),
        #[cfg(target_os = "linux")]
        Command::Lab { cli: Cli { cli }, scenario } => return lab(&cli, scenario.as_deref(), emit),
    };
    for row in suite.run() {
        println!("{row}");
    }
    ExitCode::SUCCESS
}

#[cfg(target_os = "linux")]
fn lab(cli: &std::path::Path, scenario: Option<&str>, emit: impl Fn(serde_json::Value)) -> ExitCode {
    use nova_scale::{lab::Lab, scenarios::ALL};
    let Some(name) = scenario else {
        ALL.iter().for_each(|s| println!("{}", s.name));
        return ExitCode::SUCCESS;
    };
    let Some(found) = ALL.iter().find(|s| s.name == name) else {
        eprintln!("No scenario {name}");
        return ExitCode::FAILURE;
    };
    let begun = std::time::Instant::now();
    let result = Lab::new(cli).and_then(|lab| (found.run)(&lab));
    let seconds = begun.elapsed().as_secs();
    match result {
        Ok(data) => emit(serde_json::json!({"case": name, "ok": true, "seconds": seconds, "result": data})),
        Err(e) => {
            emit(serde_json::json!({"case": name, "ok": false, "seconds": seconds, "error": e}));
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

fn report(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
