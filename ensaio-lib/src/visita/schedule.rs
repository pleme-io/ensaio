use std::time::Duration;

use serde::Serialize;

use super::chaos::SplitMix;
use super::faults::Schedule;
use super::spec::{Step, VisitaSpec};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleInput {
    pub seed: u64,
    pub duration: Duration,
    pub interval: (Duration, Duration),
    pub hold: (Duration, Duration),
    pub faults: Vec<String>,
    pub max_concurrent: usize,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", tag = "event")]
pub enum Event {
    Start { at_ms: u64, fault: String },
    Stop { at_ms: u64, fault: String },
}

impl Event {
    #[must_use]
    pub fn at_ms(&self) -> u64 {
        match self {
            Self::Start { at_ms, .. } | Self::Stop { at_ms, .. } => *at_ms,
        }
    }
}

pub trait FaultScheduler {
    fn events(&self, input: &ScheduleInput) -> Vec<Event>;
}

pub struct SeededScheduler;

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn between(rng: &mut SplitMix, (lo, hi): (Duration, Duration)) -> u64 {
    let (lo, hi) = (millis(lo), millis(hi));
    lo + rng.below(hi.saturating_sub(lo).saturating_add(1))
}

impl FaultScheduler for SeededScheduler {
    fn events(&self, s: &ScheduleInput) -> Vec<Event> {
        let mut rng = SplitMix::new(s.seed);
        let end = millis(s.duration);
        let mut out = Vec::new();
        let mut active: Vec<(u64, String)> = Vec::new();
        let mut next = between(&mut rng, s.interval);
        loop {
            active.sort();
            let earliest = active.first().map(|(e, _)| *e);
            if earliest.is_some_and(|e| e <= next) {
                let (at_ms, fault) = active.remove(0);
                out.push(Event::Stop { at_ms, fault });
                continue;
            }
            if next >= end {
                break;
            }
            let idle: Vec<&String> = s
                .faults
                .iter()
                .filter(|f| !active.iter().any(|(_, a)| a == *f))
                .collect();
            if active.len() < s.max_concurrent && !idle.is_empty() {
                let i = usize::try_from(rng.below(idle.len() as u64)).unwrap_or(0);
                let fault = idle[i].clone();
                let stop = (next + between(&mut rng, s.hold)).min(end);
                out.push(Event::Start {
                    at_ms: next,
                    fault: fault.clone(),
                });
                active.push((stop.max(next + 1), fault));
            }
            next += between(&mut rng, s.interval).max(1);
        }
        active.sort();
        for (at_ms, fault) in active {
            out.push(Event::Stop { at_ms, fault });
        }
        out
    }
}

pub fn input(s: &Schedule) -> Result<ScheduleInput, String> {
    let d = |x: &str| humantime::parse_duration(x).map_err(|e| format!("`{x}`: {e}"));
    let pair = |key: &str, v: &[String]| -> Result<(Duration, Duration), String> {
        match v {
            [lo, hi] => {
                let (lo, hi) = (d(lo)?, d(hi)?);
                if lo.is_zero() || lo > hi {
                    Err(format!(":{key} ({lo:?} {hi:?}) needs 0 < min <= max"))
                } else {
                    Ok((lo, hi))
                }
            }
            _ => Err(format!(":{key} is (min max), two durations")),
        }
    };
    let interval = pair("interval", &s.interval)?;
    let hold = match &s.hold {
        Some(h) => pair("hold", h)?,
        None => interval,
    };
    let max_concurrent = usize::try_from(s.max_concurrent.unwrap_or(1)).unwrap_or(1);
    if max_concurrent == 0 {
        return Err(":max-concurrent 0 places nothing".into());
    }
    if s.faults.is_empty() {
        return Err(":faults is empty".into());
    }
    let mut seen = std::collections::BTreeSet::new();
    for f in &s.faults {
        if !seen.insert(f) {
            return Err(format!(":faults names `{f}` twice"));
        }
    }
    Ok(ScheduleInput {
        seed: s.seed,
        duration: d(&s.duration)?,
        interval,
        hold,
        faults: s.faults.clone(),
        max_concurrent,
    })
}

#[must_use]
pub fn steps(s: &ScheduleInput, events: &[Event]) -> Vec<Step> {
    let mut out = vec![Step::Phase(format!(
        "schedule seed={} faults={} max-concurrent={}",
        s.seed,
        s.faults.join(","),
        s.max_concurrent
    ))];
    let mut t = 0u64;
    for e in events {
        if e.at_ms() > t {
            out.push(Step::Wait(format!("{}ms", e.at_ms() - t)));
            t = e.at_ms();
        }
        out.push(match e {
            Event::Start { fault, .. } => Step::Place(fault.clone()),
            Event::Stop { fault, .. } => Step::Undo(fault.clone()),
        });
    }
    let end = millis(s.duration);
    if end > t {
        out.push(Step::Wait(format!("{}ms", end - t)));
    }
    out
}

impl VisitaSpec {
    pub fn expand_schedules(&mut self, scheduler: &dyn FaultScheduler) -> Result<(), String> {
        let mut errs = Vec::new();
        let mut expanded = Vec::new();
        for (i, step) in self.steps.iter().enumerate() {
            let Step::Schedule(s) = step else {
                expanded.push(step.clone());
                continue;
            };
            let input = match input(s) {
                Ok(x) => x,
                Err(e) => {
                    errs.push(format!("step {i} :schedule: {e}"));
                    continue;
                }
            };
            for f in &input.faults {
                if !self.fixtures.iter().any(|x| &x.name == f) {
                    errs.push(format!("step {i} :schedule: fault `{f}` is no fixture"));
                }
            }
            expanded.extend(steps(&input, &scheduler.events(&input)));
        }
        if errs.is_empty() {
            self.steps = expanded;
            Ok(())
        } else {
            Err(errs.join("\n"))
        }
    }
}
