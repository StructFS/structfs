//! `fw check`: conformance checks a Block author runs against their own
//! guest (Isotope spec 16, *Conformance*), over `featherweight-conformance`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use featherweight_conformance::split::{
    DEFAULT_MAX_WORK, DEFAULT_NEAR, DEFAULT_PAIRS, DEFAULT_SAMPLE, DEFAULT_SINGLES, MAX_BATCH,
};
use featherweight_conformance::{Point, SplitCheck, Via};
use featherweight_runtime::{CoreWasmEngine, ScriptedStdio};

#[derive(Subcommand)]
pub(crate) enum Check {
    /// Check a turn-driven guest's split invariance (Isotope spec 16, *The
    /// split check*): run it seeded (--seed, default 0) through a
    /// management store, recording: a reference run whose turns end only
    /// where the guest's own returns end them, held and checkpointed at a
    /// horizon and, by default, one count before its end; runs under host
    /// quanta (its own and others); and runs with its turns split before
    /// the last hold at every count where it does work (each operation's
    /// stamp, in each declared unit), near a few of them, at a seeded
    /// sample, past the horizon and at --point, through breakpoints
    /// (limits, as a seek or `until` splits a turn) and through steps, in
    /// interleaved batches and one dense batch of consecutive work counts,
    /// plus close pairs and a few points alone. Each run's operations,
    /// stamps, checkpoints (memory, globals, `/iso` state, counters) and
    /// end are compared with the reference's. Counts with no work are
    /// split only near work counts, at the sample and on the quanta's
    /// grids. For a large guest, --until keeps each run short; a guest
    /// that never finishes needs it.
    /// Exits 0 when every run matches, 1 naming the first that does not
    /// (its unit and count, the operation and what differed; a run that
    /// does not finish in time is one), 2 when the check cannot run. Of
    /// the global flags it takes --seed and --memory-limit; the other run
    /// flags are refused, and --stop-timeout does not apply.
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
    /// Stop every run (the probe included) at [UNIT=]N, held, and compare
    /// there, operations up to it; points are chosen before it. Default:
    /// the last count short of its end at which a straight run works,
    /// every run then going on to its end. A guest that never finishes (a
    /// server) needs --until: without it the check exits 2 once the probe
    /// has not finished within --timeout.
    #[arg(long, value_name = "[UNIT=]N")]
    until: Option<Point>,
    /// Also split at [UNIT=]N. Repeatable.
    #[arg(long = "point", value_name = "[UNIT=]N")]
    points: Vec<Point>,
    /// At most N of the counts where the guest does work, per unit, evenly
    /// spaced when there are more (0: none).
    #[arg(long, value_name = "N", default_value_t = DEFAULT_MAX_WORK)]
    max_work: usize,
    /// Also N counts per unit drawn at random below the horizon: with
    /// --near, the only check of counts where the guest does no work.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_SAMPLE)]
    sample: usize,
    /// Around N seeded work counts per unit, also split the counts just
    /// before and after, and halfway to the next.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_NEAR)]
    near: usize,
    /// Also split N close pairs of stops per unit, each pair alone: a
    /// work count, and a count 1, 2 or a random distance on.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_PAIRS)]
    pairs: usize,
    /// The sample's seed.
    #[arg(long, value_name = "N", default_value_t = 0)]
    sample_seed: u64,
    /// Split only in UNIT (default: every declared unit). Repeatable.
    #[arg(long = "unit", value_name = "UNIT")]
    units: Vec<String>,
    /// Also split N of the points per unit alone, one run each.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_SINGLES)]
    singles: usize,
    /// How turns are split at the points. Through steps, a divergence the
    /// batch's first point alone causes is named at its second (the first
    /// is split by a breakpoint); through limits, at the point itself.
    #[arg(long, value_enum, default_value_t = ViaArg::Both)]
    via: ViaArg,
    /// Compare a run under host quantum N (every ordinary turn's budget).
    /// Repeatable; replaces the default quanta (the guest's own, one less,
    /// one making about seven turns before the horizon, and the largest
    /// prime at or below a sixtieth of it); 0 runs none. More small primes
    /// (`--quantum 89 --quantum 97 …`) widen the coverage of counts where
    /// the guest does no work, a run each.
    #[arg(long, value_name = "N")]
    quantum: Vec<u64>,
    /// Points per run (at most 62, the default): one run of that many
    /// splits, not that many independent checks; a diverging batch is
    /// bisected.
    #[arg(long, value_name = "N", default_value_t = MAX_BATCH)]
    batch: usize,
    /// Give the guest a console fed FILE's bytes, then EOF, in every run.
    #[arg(long, value_name = "FILE", conflicts_with = "open_input")]
    input: Option<PathBuf>,
    /// Give the guest a console whose input stays open and empty (its
    /// readiness never fires), in every run.
    #[arg(long)]
    open_input: bool,
    /// How long the straight and reference runs may take, in seconds;
    /// every other run may take ten times the reference's time and 10 s
    /// more, at most this, and one that takes longer diverges.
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
    // One engine per binding for every run (each starts its epoch ticker on
    // `rt`), with the raised ceiling, as `fw run --memory-limit` has them.
    let engines = match memory_limit {
        None => None,
        Some(bytes) => {
            let _entered = rt.enter();
            let built = CoreWasmEngine::with_limits(1, 10_000, bytes)
                .map_err(|e| e.to_string())
                .and_then(|core| {
                    featherweight_component::ComponentEngine::with_limits(
                        featherweight_runtime::adapter::DEFAULT_EPOCH_INTERVAL,
                        bytes,
                    )
                    .map(|component| (core, component))
                    .map_err(|e| e.to_string())
                });
            match built {
                Ok(engines) => Some(engines),
                Err(e) => {
                    eprintln!("fw: {e}");
                    return 2;
                }
            }
        }
    };
    let check = match split_check(args, seed, engines) {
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

/// The engines `--memory-limit` raises: the core binding's and the
/// component adapter's.
type Engines = (
    Arc<CoreWasmEngine>,
    Arc<featherweight_component::ComponentEngine>,
);

fn split_check(
    args: &SplitArgs,
    seed: u64,
    engines: Option<Engines>,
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
        .singles(args.singles)
        .pairs(args.pairs)
        .near(args.near)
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
    if !args.quantum.is_empty() {
        check = check.quanta(args.quantum.iter().copied().filter(|q| *q > 0));
    }
    // What `fw run` loads: the builtins, component artifacts, and both
    // bindings with the raised ceiling `--memory-limit` gives.
    check = check.configure(move |mut config| {
        featherweight_runtime::register_builtins(&mut config);
        match &engines {
            None => {
                featherweight_component::register(&mut config);
                config
            }
            Some((core, component)) => {
                config.register_loader(Arc::new(
                    featherweight_component::ComponentLoader::with_engine(component.clone()),
                ));
                config.with_core_engine(core.clone())
            }
        }
    });
    Ok(check)
}
