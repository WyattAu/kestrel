//! Percentile budget gate for CI (estate standard §5).
//!
//! A thin wrapper around [percentile-kit]'s report feature: parses the
//! criterion output under `--criterion-dir`, compares it with the
//! committed `--budgets` file (`percentile-budgets.toml`), prints the
//! canonical PASS/FAIL markdown table, and exits non-zero when any
//! gated P50/P99 exceeds its budget beyond `max_regression_pct`. It
//! only reads criterion output that `cargo bench` already wrote — no
//! re-benching — so ci.yml runs it as a cheap second gate right after
//! the bench run.
//!
//! P99.9 tier (audit 2026-12-09): percentile-kit 0.1's `Budget` schema
//! has no `p999` field (and rejects unknown keys), so the committed
//! `[[budget999]]` table — ignored by `check_budgets` — is parsed here
//! and gated directly: observed P99.9 = nearest-rank 0.999 over the
//! bench's `sample.json` per-iteration times (same units, ns), n/a
//! (not gated) when the file or the budget value is absent. The
//! P99.99 read-side lands with percentile-kit itself, not here.
//!
//! [percentile-kit]: https://github.com/WyattAu/percentile-kit
#![allow(clippy::print_stderr, clippy::print_stdout)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use percentile_kit::ReportError;

const USAGE: &str =
    "usage: kestrel-budget-check --criterion-dir <dir> --budgets <percentile-budgets.toml>";

/// Command-line or gate failure.
#[derive(Debug, thiserror::Error)]
enum GateError {
    /// Bad arguments; rendered together with [`USAGE`].
    #[error("{0}\n{USAGE}")]
    Args(String),
    /// percentile-kit found missing/malformed input, or a budget was
    /// breached (`BudgetExceeded`).
    #[error(transparent)]
    Budget(#[from] ReportError),
    /// The budgets file is not readable TOML, or a `[[budget999]]`
    /// entry is malformed/unknown-keyed (the deny-unknown-fields
    /// discipline percentile-kit applies to `[[budget]]`).
    #[error("malformed budgets file: {0}")]
    Malformed(String),
    /// A gated P99.9 exceeded its committed budget beyond the
    /// allowance.
    #[error(
        "P99.9 gate failed: {observed} ns exceeds the committed budget {budget} ns \
         (+{regression_pct:+.1}% vs {max_regression_pct:.1}% allowed) for `{metric}`"
    )]
    P999Exceeded {
        /// Bench directory name whose tail breached.
        metric: String,
        /// Observed P99.9, nanoseconds.
        observed: f64,
        /// Committed P99.9 budget, nanoseconds.
        budget: f64,
        /// Excess over the budget, in percent.
        regression_pct: f64,
        /// Allowed excess, in percent.
        max_regression_pct: f64,
    },
}

/// Parsed command line.
struct Args {
    /// Criterion output root (usually `target/criterion`).
    criterion_dir: PathBuf,
    /// Committed budgets file (`percentile-budgets.toml`).
    budgets: PathBuf,
}

/// Consumes the value following `flag` from the argument iterator.
fn next_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<PathBuf, GateError> {
    args.next()
        .map(PathBuf::from)
        .ok_or_else(|| GateError::Args(format!("`{flag}` requires a value")))
}

/// Parses `--criterion-dir <dir>` and `--budgets <file>` (both required).
fn parse_args(args: impl Iterator<Item = String>) -> Result<Args, GateError> {
    let mut args = args;
    let mut criterion_dir: Option<PathBuf> = None;
    let mut budgets: Option<PathBuf> = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--criterion-dir" => criterion_dir = Some(next_value(&mut args, &flag)?),
            "--budgets" => budgets = Some(next_value(&mut args, &flag)?),
            other => return Err(GateError::Args(format!("unexpected argument `{other}`"))),
        }
    }
    let missing = |name: &str| GateError::Args(format!("missing required flag {name}"));
    Ok(Args {
        criterion_dir: criterion_dir.ok_or_else(|| missing("--criterion-dir"))?,
        budgets: budgets.ok_or_else(|| missing("--budgets"))?,
    })
}

/// Runs the gate: parse criterion output against the budgets, print the
/// markdown table, hard-fail on the first breached P50/P99 budget, then
/// gate the committed P99.9 tier the same way.
fn run(args: &Args) -> Result<(), GateError> {
    let report = percentile_kit::check_budgets(&args.budgets, &args.criterion_dir)?;
    println!("{}", report.to_markdown());
    report.ensure_pass()?;
    run_p999_gate(&args.budgets, &args.criterion_dir)?;
    println!("All percentile budgets within SLA.");
    Ok(())
}

/// One committed P99.9 budget from the kestrel-local `[[budget999]]`
/// table (schema mirrors percentile-kit's `Budget`: `metric`,
/// optional `p999`, `max_regression_pct`; unknown keys are rejected so
/// typos fail loudly).
#[derive(Debug)]
struct P999Budget {
    /// Criterion bench directory name.
    metric: String,
    /// Optional P99.9 budget, nanoseconds (`None` = not gated).
    p999: Option<f64>,
    /// Allowed excess over the budget, in percent.
    max_regression_pct: f64,
}

/// Parses the `[[budget999]]` table out of the committed budgets file.
/// The table is invisible to percentile-kit's `check_budgets` (its
/// `BudgetsFile` schema only names `budget`), which is what lets the
/// tier live in the same file while the published schema stays
/// unchanged.
fn load_budget999(budgets_path: &Path) -> Result<Vec<P999Budget>, GateError> {
    let raw = std::fs::read_to_string(budgets_path).map_err(|e| GateError::Malformed(e.to_string()))?;
    let file: toml::Value = toml::from_str(&raw).map_err(|e| GateError::Malformed(e.to_string()))?;
    let entries = file
        .get("budget999")
        .and_then(toml::Value::as_array)
        .map_or_else(|| Vec::new(), Clone::clone);
    let allowed_keys = ["metric", "p999", "max_regression_pct"];
    let mut budgets = Vec::with_capacity(entries.len());
    for entry in &entries {
        for key in entry.as_table().into_iter().flat_map(|t| t.keys()) {
            if !allowed_keys.contains(&key.as_str()) {
                return Err(GateError::Malformed(format!(
                    "unknown key `{key}` in [[budget999]] (allowed: {allowed_keys:?})"
                )));
            }
        }
        let metric = entry
            .get("metric")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| GateError::Malformed("[[budget999]] entry missing `metric`".into()))?
            .to_string();
        let p999 = entry.get("p999").and_then(toml::Value::as_float);
        let max_regression_pct = entry
            .get("max_regression_pct")
            .and_then(toml::Value::as_float)
            .ok_or_else(|| {
                GateError::Malformed(format!("[[budget999]] `{metric}` missing `max_regression_pct`"))
            })?;
        budgets.push(P999Budget {
            metric,
            p999,
            max_regression_pct,
        });
    }
    Ok(budgets)
}

/// Gates the P99.9 tier: nearest-rank 0.999 over each bench's
/// `sample.json` (the file criterion already wrote; absent file or
/// absent budget value = not gated), printed as its own PASS/FAIL
/// table, then one `P999Exceeded` for the worst breach.
fn run_p999_gate(budgets_path: &Path, criterion_dir: &Path) -> Result<(), GateError> {
    let budgets = load_budget999(budgets_path)?;
    if budgets.is_empty() {
        return Ok(());
    }
    println!("P99.9 gate (nearest-rank over criterion sample.json):");
    println!("| Metric | P99.9 | Regression | Status |");
    println!("|---|---|---|---|");
    let mut breaches: Vec<(String, f64, f64, f64, f64)> = Vec::new();
    for budget in &budgets {
        let Some(budget_ns) = budget.p999 else {
            println!("| {} | n/a | — | SKIP (no p999 budget) |", budget.metric);
            continue;
        };
        let observed = percentile_kit::parse_criterion_sample(
            &criterion_dir.join(&budget.metric).join("new").join("sample.json"),
        )
        .ok()
        .map(|mut per_iter| {
            per_iter.sort_by(f64::total_cmp);
            percentile_kit::nearest_rank(&per_iter, 0.999)
        })
        .flatten();
        let Some(observed) = observed else {
            println!("| {} | n/a | — | SKIP (no sample.json) |", budget.metric);
            continue;
        };
        let regression_pct = (observed - budget_ns) / budget_ns * 100.0;
        let pass = !regression_pct.is_nan() && regression_pct <= budget.max_regression_pct;
        println!(
            "| {} | {:.2} / ≤{:.2} | {regression_pct:+.1}% | {} |",
            budget.metric,
            observed,
            budget_ns,
            if pass { "PASS" } else { "FAIL" }
        );
        if !pass {
            breaches.push((
                budget.metric.clone(),
                observed,
                budget_ns,
                regression_pct,
                budget.max_regression_pct,
            ));
        }
    }
    breaches
        .into_iter()
        .max_by(|a, b| a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal))
        .map_or(
            Ok(()),
            |(metric, observed, budget, regression_pct, max_regression_pct)| {
                Err(GateError::P999Exceeded {
                    metric,
                    observed,
                    budget,
                    regression_pct,
                    max_regression_pct,
                })
            },
        )
}

fn main() -> ExitCode {
    match parse_args(std::env::args().skip(1)).and_then(|args| run(&args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("kestrel-budget-check: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{Args, GateError, run};

    /// The committed `percentile-budgets.toml` must parse against
    /// percentile-kit's real serde schema (`deny_unknown_fields`), so a
    /// typo like `p999` or a stray key fails CI here — before any bench
    /// time is spent. The kestrel-local `[[budget999]]` table (the
    /// P99.9 tier percentile-kit 0.1 cannot express) is validated
    /// manually with the same discipline.
    #[test]
    fn committed_budgets_parse_into_percentile_kit_schema() {
        let raw = include_str!("../../../percentile-budgets.toml");
        let file: toml::Value = toml::from_str(raw).expect("percentile-budgets.toml parses");
        let budgets = file
            .get("budget")
            .and_then(toml::Value::as_array)
            .expect("[[budget]] array present");
        assert!(!budgets.is_empty(), "at least one [[budget]] entry");
        for entry in budgets {
            let budget: percentile_kit::Budget =
                entry.clone().try_into().expect("entry matches schema");
            assert!(!budget.metric.is_empty(), "metric is named");
            assert!(
                budget.p50.is_some() || budget.p99.is_some(),
                "`{}` gates at least one percentile",
                budget.metric
            );
            assert!(
                budget.max_regression_pct.is_finite() && budget.max_regression_pct >= 0.0,
                "`{}` has a sane max_regression_pct",
                budget.metric
            );
        }

        // P99.9 tier: schema, sane values, and every entry names a
        // [[budget]] metric (a tail budget for an unbudgeted bench is a
        // wiring typo).
        let budget999 = file
            .get("budget999")
            .and_then(toml::Value::as_array)
            .expect("[[budget999]] array present");
        assert!(!budget999.is_empty(), "at least one [[budget999]] entry");
        let budgeted: Vec<&str> = budgets
            .iter()
            .filter_map(|e| e.get("metric").and_then(toml::Value::as_str))
            .collect();
        for entry in budget999 {
            for key in entry.as_table().into_iter().flat_map(|t| t.keys()) {
                assert!(
                    matches!(key.as_str(), "metric" | "p999" | "max_regression_pct"),
                    "unknown key `{key}` in [[budget999]]"
                );
            }
            let metric = entry
                .get("metric")
                .and_then(toml::Value::as_str)
                .expect("budget999 metric named");
            assert!(budgeted.contains(&metric), "`{metric}` tail-gates a [[budget]] bench");
            if let Some(p999) = entry.get("p999").and_then(toml::Value::as_float) {
                assert!(p999.is_finite() && p999 > 0.0, "`{metric}` p999 is a positive ns budget");
            }
            let pct = entry
                .get("max_regression_pct")
                .and_then(toml::Value::as_float)
                .expect("budget999 max_regression_pct present");
            assert!(pct.is_finite() && pct >= 0.0, "`{metric}` has a sane max_regression_pct");
        }
    }

    /// End-to-end against a fabricated criterion dir: a budget met
    /// exactly (0% excess) passes, and a P99 breach beyond the
    /// allowance fails — the percentile-kit behavior the CI step
    /// relies on.
    #[test]
    fn gate_passes_at_budget_and_fails_on_p99_breach() {
        let temp = tempfile::tempdir().expect("tempdir");
        let criterion = temp.path().join("criterion");
        let new_dir = criterion.join("ci_gate_probe").join("new");
        std::fs::create_dir_all(&new_dir).expect("mkdir");

        // P50 (median point estimate) = 90.0 ns.
        let estimate = r#"{"confidence_interval":{"confidence_level":0.95,"lower_bound":80.0,"upper_bound":100.0},"point_estimate":90.0,"standard_error":1.0}"#;
        std::fs::write(
            new_dir.join("estimates.json"),
            format!(
                r#"{{"mean":{estimate},"median":{estimate},"slope":{estimate},"std_dev":{{"confidence_interval":{{"confidence_level":0.95,"lower_bound":0.0,"upper_bound":2.0}},"point_estimate":1.0,"standard_error":0.1}}}}"#
            ),
        )
        .expect("write estimates.json");
        // Per-iteration times: 99 x 10.0 ns and one 100.0 ns tail.
        let iters = vec!["1000"; 100].join(",");
        let mut times = vec!["10000"; 99];
        times.push("100000");
        std::fs::write(
            new_dir.join("sample.json"),
            format!(r#"{{"iters":[{iters}],"times":[{}]}}"#, times.join(",")),
        )
        .expect("write sample.json");

        let budgets_path = temp.path().join("percentile-budgets.toml");
        std::fs::write(
            &budgets_path,
            "[[budget]]\nmetric = \"ci_gate_probe\"\np50 = 90.0\np99 = 100.0\nmax_regression_pct = 10.0\n\
             [[budget999]]\nmetric = \"ci_gate_probe\"\np999 = 200.0\nmax_regression_pct = 10.0\n",
        )
        .expect("write budgets");
        let args = Args {
            criterion_dir: criterion.clone(),
            budgets: budgets_path.clone(),
        };
        run(&args).expect("met budgets pass (P50 exactly at budget, P99.9 at half budget)");

        // Tighten P99 below the observed tail: +100% excess must blow
        // past the 10% allowance and fail the gate.
        std::fs::write(
            &budgets_path,
            "[[budget]]\nmetric = \"ci_gate_probe\"\np50 = 90.0\np99 = 5.0\nmax_regression_pct = 10.0\n",
        )
        .expect("rewrite budgets");
        assert!(run(&args).is_err(), "P99 breach must fail the gate");

        // P99 restored: a P99.9 breach (observed 100.0 ns = the single
        // tail sample; nearest-rank 0.999 over 100 samples is rank 100)
        // must fail through the [[budget999]] path even though every
        // P50/P99 budget is met.
        std::fs::write(
            &budgets_path,
            "[[budget]]\nmetric = \"ci_gate_probe\"\np50 = 90.0\np99 = 100.0\nmax_regression_pct = 10.0\n\
             [[budget999]]\nmetric = \"ci_gate_probe\"\np999 = 5.0\nmax_regression_pct = 10.0\n",
        )
        .expect("rewrite budgets");
        let err = run(&args).unwrap_err();
        assert!(
            matches!(err, GateError::P999Exceeded { ref metric, observed, budget, .. }
                if metric == "ci_gate_probe" && observed == 100.0 && budget == 5.0),
            "P99.9 breach must fail the gate, got {err:?}"
        );

        // Unknown keys in [[budget999]] must fail loudly (the
        // deny-unknown-fields discipline the [[budget]] tier gets from
        // percentile-kit).
        std::fs::write(
            &budgets_path,
            "[[budget]]\nmetric = \"ci_gate_probe\"\np50 = 90.0\nmax_regression_pct = 10.0\n\
             [[budget999]]\nmetric = \"ci_gate_probe\"\np99 = 5.0\nmax_regression_pct = 10.0\n",
        )
        .expect("rewrite budgets");
        let err = run(&args).unwrap_err();
        assert!(
            matches!(err, GateError::Malformed(ref msg) if msg.contains("unknown key `p99`")),
            "unknown [[budget999]] key must fail loudly, got {err:?}"
        );
    }
}
