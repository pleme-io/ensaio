use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use super::command::{Evidence, Operator, Runner, now};
use super::config::AwsAccess;
use super::env::OperatorEnvironment;
use super::lease::{self, RunPlan};
use super::snapshot::{self, NaturalState, RestoreDiff};
use crate::fixture::Fixture;
use crate::interp::EnsaioEnvironment;
use crate::types::Verdict;

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Reapable {
    pub lease: String,
    pub run: String,
    pub holder: String,
}

pub fn select(
    leases: &[Value],
    operator: &str,
    run: Option<&str>,
    at: DateTime<Utc>,
) -> Result<Vec<Reapable>, String> {
    let row = |l: &Value| Reapable {
        lease: lease::name_of(l).to_string(),
        run: lease::run_of(l).unwrap_or_default().to_string(),
        holder: lease::holder(l).unwrap_or_default().to_string(),
    };
    if let Some(r) = run {
        let l = leases
            .iter()
            .find(|l| lease::run_of(l) == Some(r))
            .ok_or_else(|| format!("no visita lease for run `{r}`"))?;
        if !lease::held_by(l, operator) {
            return Err(format!(
                "refused: lease `{}` is held by `{}`, not by `{operator}`; a reaper touches only its own operator's leases",
                lease::name_of(l),
                lease::holder(l).unwrap_or("?")
            ));
        }
        return Ok(vec![row(l)]);
    }
    Ok(leases
        .iter()
        .filter(|l| {
            lease::held_by(l, operator) && lease::expired(l, at) && lease::run_of(l).is_some()
        })
        .map(row)
        .collect())
}

#[derive(Serialize, Debug, Clone)]
pub struct ReapReport {
    pub run: String,
    pub at: String,
    pub undone: Vec<String>,
    pub undo_errors: Vec<String>,
    pub restore: RestoreDiff,
    pub verdict: Verdict,
}

pub fn reap(
    env: &OperatorEnvironment<'_>,
    plan: &RunPlan,
    natural: &NaturalState,
) -> Result<ReapReport, String> {
    env.load_ledger(&plan.ledger)?;
    env.set_natural(natural.clone());
    if let Some(l) = &plan.lease {
        env.adopt_lease(l.clone());
    }
    let spec = &plan.spec;
    let placed: Vec<&Fixture> = plan
        .placed
        .iter()
        .filter_map(|n| spec.fixtures.iter().find(|f| &f.name == n))
        .collect();
    let mut undone = Vec::new();
    let mut undo_errors = Vec::new();
    let order = placed
        .iter()
        .rev()
        .filter(|f| f.undo_phase.is_in_order())
        .chain(placed.iter().rev().filter(|f| !f.undo_phase.is_in_order()));
    for f in order {
        match env.clean_fixture(f) {
            Ok(()) => undone.push(f.name.clone()),
            Err(e) => undo_errors.push(format!("{}: {e}", f.name)),
        }
        env.track(
            &placed
                .iter()
                .filter(|p| !undone.contains(&p.name))
                .copied()
                .collect::<Vec<_>>(),
            false,
        );
    }
    for n in &spec.restore {
        if let Some(f) = spec.fixtures.iter().find(|f| &f.name == n) {
            match env.place_fixture(f) {
                Ok(()) => undone.push(format!("restore:{n}")),
                Err(e) => undo_errors.push(format!("restore {n}: {e}")),
            }
        }
    }
    let (restore, _) = super::run::settle_diff(
        env,
        spec,
        natural,
        &snapshot::effective_allow(&spec.allow),
        super::run::settle_of(spec),
        &[],
    );
    if let Err(e) = env.release_lease() {
        undo_errors.push(format!("lease: {e}"));
    }
    env.track(&[], undo_errors.is_empty());
    let verdict = super::run::restored_verdict(natural, &restore, &undo_errors);
    let report = ReapReport {
        run: plan.run.clone(),
        at: now(),
        undone,
        undo_errors,
        restore,
        verdict,
    };
    let ev = env.operator().evidence();
    let _ = ev.write(
        "restore-diff.json",
        serde_json::to_vec_pretty(&report.restore)
            .unwrap_or_default()
            .as_slice(),
    );
    let _ = ev.write(
        "reap.json",
        serde_json::to_vec_pretty(&report)
            .unwrap_or_default()
            .as_slice(),
    );
    Ok(report)
}

pub struct Site<'a> {
    pub runner: &'a dyn Runner,
    pub state: PathBuf,
    pub operator: String,
    pub context: String,
    pub namespace: String,
    pub kubeconfig: Option<PathBuf>,
    pub client_validation: bool,
    pub aws: BTreeMap<String, AwsAccess>,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub run: String,
    pub restored: bool,
    pub line: String,
}

fn stamp() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ").to_string()
}

impl Site<'_> {
    pub fn leases(&self) -> Result<Vec<Value>, String> {
        let scratch = self.state.join("ensaio/visita/reap").join(stamp());
        let ev = Evidence::open(&scratch).map_err(|e| e.to_string())?;
        let lister =
            OperatorEnvironment::new(Operator::new(self.runner, &ev, self.kubeconfig.clone()));
        lister.leases(&self.context, &self.namespace)
    }

    pub fn reap_all(&self, chosen: &[Reapable]) -> Result<Vec<Outcome>, String> {
        let mut out = Vec::new();
        for r in chosen {
            out.push(self.reap_one(r)?);
        }
        Ok(out)
    }

    fn reap_one(&self, r: &Reapable) -> Result<Outcome, String> {
        let dir = lease::run_dir(&self.state, &r.run);
        let not_restored = |line: String| Outcome {
            run: r.run.clone(),
            restored: false,
            line,
        };
        let plan = match lease::read_plan(&dir) {
            Ok(p) => p,
            Err(e) => {
                return Ok(not_restored(format!(
                    "{}: no undo plan ({e}); lease `{}` left in place",
                    r.run, r.lease
                )));
            }
        };
        let natural: NaturalState = match std::fs::read(dir.join("natural-state.json"))
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        {
            Ok(n) => n,
            Err(e) => {
                return Ok(not_restored(format!(
                    "{}: no natural state ({e}); lease `{}` left in place",
                    r.run, r.lease
                )));
            }
        };
        let ev_dir = dir.join(format!("reap-{}", stamp()));
        let ev = Evidence::open(&ev_dir).map_err(|e| e.to_string())?;
        let env = OperatorEnvironment::new(
            Operator::new(self.runner, &ev, self.kubeconfig.clone())
                .with_client_validation(self.client_validation),
        )
        .with_run(&plan.run)
        .with_plan(dir.clone(), plan.clone())
        .with_aws(self.aws.clone());
        let report = reap(&env, &plan, &natural)?;
        let restored = report.verdict.tag() == "held" && report.undo_errors.is_empty();
        Ok(Outcome {
            run: r.run.clone(),
            restored,
            line: format!(
                "{}: {} — undone {:?}, {} differing, {} missing, {} extra; evidence {}",
                r.run,
                report.verdict.tag(),
                report.undone,
                report.restore.differing.len(),
                report.restore.missing.len(),
                report.restore.extra.len(),
                ev_dir.display()
            ),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Watch {
    Every,
    Run(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEnd {
    Released { run: String },
    NeverLeased { run: String },
    Reaped { run: String, restored: bool },
    Stopped,
}

pub fn watch(
    site: &Site<'_>,
    which: &Watch,
    every: Duration,
    grace: Duration,
    stop: &dyn Fn() -> bool,
    report: &mut dyn FnMut(&Outcome),
) -> Result<WatchEnd, String> {
    let began = std::time::Instant::now();
    loop {
        if stop() {
            return Ok(WatchEnd::Stopped);
        }
        let at = chrono::Utc::now();
        match site.leases() {
            Err(e) => report(&Outcome {
                run: String::new(),
                restored: false,
                line: format!(
                    "lease list failed ({e}); retrying in {}",
                    humantime::format_duration(every)
                ),
            }),
            Ok(leases) => match which {
                Watch::Run(run) => {
                    let Some(l) = leases
                        .iter()
                        .find(|l| lease::run_of(l) == Some(run.as_str()))
                    else {
                        let plan = lease::read_plan(&lease::run_dir(&site.state, run)).ok();
                        if plan.is_some_and(|p| p.lease.is_some() || p.finished) {
                            return Ok(WatchEnd::Released { run: run.clone() });
                        }
                        if began.elapsed() >= grace {
                            return Ok(WatchEnd::NeverLeased { run: run.clone() });
                        }
                        continue_after(every, stop);
                        continue;
                    };
                    if lease::held_by(l, &site.operator) && lease::expired(l, at) {
                        let o = site.reap_one(&Reapable {
                            lease: lease::name_of(l).to_string(),
                            run: run.clone(),
                            holder: lease::holder(l).unwrap_or_default().to_string(),
                        })?;
                        report(&o);
                        return Ok(WatchEnd::Reaped {
                            run: run.clone(),
                            restored: o.restored,
                        });
                    }
                }
                Watch::Every => {
                    for o in site.reap_all(&select(&leases, &site.operator, None, at)?)? {
                        report(&o);
                    }
                }
            },
        }
        continue_after(every, stop);
    }
}

fn continue_after(every: Duration, stop: &dyn Fn() -> bool) {
    let until = std::time::Instant::now() + every;
    while std::time::Instant::now() < until && !stop() {
        std::thread::sleep(every.min(Duration::from_millis(200)));
    }
}
