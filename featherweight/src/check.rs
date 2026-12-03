//! `fw check`: conformance checks a Block author runs against their own
//! guest (Isotope spec 16, *Conformance*), over `featherweight-conformance`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use featherweight_conformance::{split::DEFAULT_MAX_WORK, Point, SplitCheck, Via};
use featherweight_runtime::{CoreWasmEngine, ScriptedStdio};

#[derive(Subcommand)]
pub(crate) enum Check {
    /// Check a turn-driven guest's split invariance (Isotope spec 16,
    /// *Continuation and split invariance*): run it seeded (--seed, default
    /// 0) through a management store, recording, once straight and then
    /// with its turns split at every count where it does work (each
    /// operation's stamp, in each declared unit), a seeded sample and
    /// --point, through breakpoints (limits, as a seek or `until` splits a
    /// turn) and through steps, and compare each run's operations, stamps
    /// and checkpoint (memory, globals, `/iso` state, counters) with the
    /// straight run's. Exits 0 when every split matches, 1 naming the first
    /// that does not (its unit and count, the operation and what differed),
    /// 2 when the check cannot run.
    Split(SplitArgs),
}

#[derive(Args)]
pub(crate) struct SplitArgs {
    /// The guest: a core-wasm artifact (`*.wasm`, binary or text), run
    /// alone as `split/guest`; or an assembly definition (`.json`,
    /// `.yaml`, `.yml`) with --block naming the Block to split.
    artifact: PathBuf,
    /// An argument for the guest (`iso/self/args`). Repeatable.
    #[arg(long = "arg", value_name = "ARG", allow_hyphen_values = true)]
    args: Vec<String>,
    /// With an assembly definition: the top-level Block to split (default:
    /// its public Block).
    #[arg(long, value_name = "NAME")]
    block: Option<String>,
    /// Stop every run at [UNIT=]N, held, and compare there; points are
    /// chosen before it. Default: where a straight run began its last turn,
    /// every run then going on to its end (a guest that never finishes
    /// needs --until).
    #[arg(long, value_name = "[UNIT=]N")]
    until: Option<Point>,
    /// Also split at [UNIT=]N. Repeatable.
    #[arg(long = "point", value_name = "[UNIT=]N")]
    points: Vec<Point>,
    /// At most N of the counts where the guest does work, per unit, evenly
    /// spaced when there are more (0: none).
    #[arg(long, value_name = "N", default_value_t = DEFAULT_MAX_WORK)]
    max_work: usize,
    /// Also N counts per unit drawn at random below the horizon.
    #[arg(long, value_name = "N", default_value_t = 0)]
    sample: usize,
    /// The sample's seed.
    #[arg(long, value_name = "N", default_value_t = 0)]
    sample_seed: u64,
    /// Split only in UNIT (default: every declared unit). Repeatable.
    #[arg(long = "unit", value_name = "UNIT")]
    units: Vec<String>,
    /// How turns are split.
    #[arg(long, value_enum, default_value_t = ViaArg::Both)]
    via: ViaArg,
    /// Points per run (at most 63); a diverging batch is bisected.
    #[arg(long, value_name = "N", default_value_t = 32)]
    batch: usize,
    /// Give the guest a console fed FILE's bytes, then EOF, in every run.
    #[arg(long, value_name = "FILE", conflicts_with = "open_input")]
    input: Option<PathBuf>,
    /// Give the guest a console whose input stays open and empty (its
    /// readiness never fires), in every run.
    #[arg(long)]
    open_input: bool,
    /// How long one run may take, in seconds.
    #[arg(long, value_name = "SECS", default_value_t = 120)]
    timeout: u64,
}

#[derive(Clone, Copy, ValueEnum)]
enum ViaArg {
    Limits,
    Steps,
    Both,
}

/// Run `check`; the process's exit code.
pub(crate) fn run(check: &Check, seed: u64, memory_limit: Option<usize>) -> i32 {
    let Check::Split(args) = check;
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("fw: cannot start the async runtime: {e}");
            return 2;
        }
    };
    // One engine for every run (it starts its epoch ticker on `rt`).
    let engine = match memory_limit {
        None => None,
        Some(bytes) => {
            let _entered = rt.enter();
            match CoreWasmEngine::with_limits(1, 10_000, bytes) {
                Ok(engine) => Some(engine),
                Err(e) => {
                    eprintln!("fw: {e}");
                    return 2;
                }
            }
        }
    };
    let check = match split_check(args, seed, engine) {
        Ok(check) => check,
        Err(message) => {
            eprintln!("fw: {message}");
            return 2;
        }
    };
    match rt.block_on(check.run()) {
        Ok(report) => {
            println!("{report}");
            i32::from(!report.passed())
        }
        Err(e) => {
            eprintln!("fw: check split: {e}");
            2
        }
    }
}

fn split_check(
    args: &SplitArgs,
    seed: u64,
    engine: Option<std::sync::Arc<CoreWasmEngine>>,
) -> Result<SplitCheck, String> {
    let extension = args
        .artifact
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    let mut check = match extension {
        "json" | "yaml" | "yml" => {
            let text = std::fs::read_to_string(&args.artifact)
                .map_err(|e| format!("cannot read {}: {e}", args.artifact.display()))?;
            let definition: serde_json::Value = match extension {
                "json" => serde_json::from_str(&text).map_err(|e| e.to_string())?,
                _ => serde_norway::from_str(&text).map_err(|e| e.to_string())?,
            };
            let block = match &args.block {
                Some(block) => block.clone(),
                None => definition
                    .get("public")
                    .and_then(serde_json::Value::as_str)
                    .ok_or("the definition names no public block: give --block")?
                    .to_string(),
            };
            let base = args
                .artifact
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            SplitCheck::assembly(definition, base, block)
        }
        _ => {
            if args.block.is_some() {
                return Err("--block names a Block of an assembly definition".to_string());
            }
            SplitCheck::new(&args.artifact)
        }
    };
    if !args.args.is_empty() {
        check = check.args(args.args.clone());
    }
    check = check
        .seed(seed)
        .work(args.max_work)
        .sample(args.sample, args.sample_seed)
        .batch(args.batch)
        .timeout(Duration::from_secs(args.timeout))
        .via(match args.via {
            ViaArg::Limits => vec![Via::Limits],
            ViaArg::Steps => vec![Via::Steps],
            ViaArg::Both => vec![Via::Limits, Via::Steps],
        });
    if let Some(until) = &args.until {
        check = check.until(until.clone());
    }
    for point in &args.points {
        check = check.at(point.clone());
    }
    if !args.units.is_empty() {
        check = check.units(args.units.clone());
    }
    if let Some(file) = &args.input {
        let input =
            std::fs::read(file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        check = check.console(move || {
            let console = ScriptedStdio::interactive();
            console.push(&input);
            console.finish();
            console
        });
    } else if args.open_input {
        check = check.console(ScriptedStdio::interactive);
    }
    // What `fw run` loads: the builtins, component artifacts, and the core
    // binding with the raised ceiling `--memory-limit` gives.
    check = check.configure(move |mut config| {
        featherweight_runtime::register_builtins(&mut config);
        featherweight_component::register(&mut config);
        match &engine {
            Some(engine) => config.with_core_engine(engine.clone()),
            None => config,
        }
    });
    Ok(check)
}
