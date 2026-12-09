use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;

use serde::Serialize;
use serde_json::json;
use vendaval::{FaultSpec, FaultTemplate, ScheduleSpec};

use super::faults::{IoFault, NetworkFault, Schedule, Sig};
use super::spec::{Action, Step, VisitaSpec};
use crate::fixture::{Cleanup, Fixture};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleInput {
    pub seed: u64,
    pub duration: Duration,
    pub interval: (Duration, Duration),
    pub hold: (Duration, Duration),
    pub faults: Vec<(String, FaultSpec)>,
    pub max_concurrent: u32,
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
    fn events(&self, input: &ScheduleInput) -> Result<Vec<Event>, String>;
}

pub struct VendavalScheduler;

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn nz64(what: &str, d: Duration) -> Result<NonZeroU64, String> {
    NonZeroU64::new(millis(d)).ok_or_else(|| format!("{what} is zero"))
}

fn identity(f: &FaultSpec) -> FaultSpec {
    f.clone().with_duration_ms(0)
}

impl FaultScheduler for VendavalScheduler {
    fn events(&self, s: &ScheduleInput) -> Result<Vec<Event>, String> {
        let (hold_min, hold_max) = (millis(s.hold.0), millis(s.hold.1));
        let templates: Vec<FaultTemplate> = s
            .faults
            .iter()
            .map(|(_, f)| {
                let mut t =
                    FaultTemplate::new(NonZeroU32::MIN, f.clone().with_duration_ms(hold_min));
                if f.duration_ms().is_some() {
                    t.max_duration_ms = Some(hold_max);
                }
                t
            })
            .collect();
        let spec = ScheduleSpec {
            seed: s.seed,
            duration_ms: nz64(":duration", s.duration)?,
            min_interval_ms: nz64(":interval min", s.interval.0)?,
            max_interval_ms: nz64(":interval max", s.interval.1)?,
            max_concurrency: NonZeroU32::new(s.max_concurrent)
                .ok_or(":max-concurrent 0 places nothing")?,
            templates,
        };
        let plan = spec.generate().map_err(|e| e.to_string())?;
        let mut busy: Vec<(u64, String)> = Vec::new();
        let mut out: Vec<(u64, u8, Event)> = Vec::new();
        for ev in &plan.events {
            let id = identity(&ev.fault);
            let Some((name, _)) = s.faults.iter().find(|(_, f)| identity(f) == id) else {
                return Err(format!(
                    "the generator produced a fault no :faults entry declares: {}",
                    ev.fault.tag()
                ));
            };
            busy.retain(|(end, _)| *end > ev.start_ms);
            if busy.iter().any(|(_, n)| n == name) {
                continue;
            }
            let end = ev.end_ms.max(ev.start_ms);
            busy.push((end, name.clone()));
            out.push((
                ev.start_ms,
                1,
                Event::Start {
                    at_ms: ev.start_ms,
                    fault: name.clone(),
                },
            ));
            out.push((
                end,
                if end == ev.start_ms { 2 } else { 0 },
                Event::Stop {
                    at_ms: end,
                    fault: name.clone(),
                },
            ));
        }
        out.sort_by_key(|(at, order, _)| (*at, *order));
        Ok(out.into_iter().map(|(_, _, e)| e).collect())
    }
}

pub fn fault_spec(name: &str, f: &Fixture) -> Result<FaultSpec, String> {
    let held = !matches!(f.cleanup, Cleanup::Transient { .. });
    let tag = match &f.action {
        Some(Action::NetworkChaos { fault, .. }) => match fault {
            NetworkFault::Partition { .. } => "network_partition",
            NetworkFault::Loss { .. } => "network_loss",
            NetworkFault::Delay { .. } => "network_latency",
            NetworkFault::Bandwidth { .. } => "network_bandwidth",
            NetworkFault::Dns { .. } => "dns_failure",
        },
        Some(Action::IoChaos { fault, methods, .. }) => match fault {
            IoFault::Fault { .. } if methods.iter().any(|m| m == "fsync") => "fsync_failure",
            _ => "disk_io_latency",
        },
        Some(Action::Partition { .. }) => "network_partition",
        Some(Action::TimeChaos { .. }) => "clock_skew",
        Some(Action::StressChaos { .. }) => "resource_pressure",
        Some(Action::FillDisk { .. }) => "disk_fill",
        Some(
            Action::PodChaos { .. }
            | Action::Signal {
                signal: Sig::Stop, ..
            },
        ) => "pod_pause",
        Some(Action::Ec2ForceStop { .. }) => "node_hard_reset",
        Some(Action::DeletePod { .. } | Action::Signal { .. }) => "pod_kill",
        _ if held => "dependency_outage",
        _ => "pod_kill",
    };
    let key = if tag == "network_partition" {
        "a"
    } else {
        "target"
    };
    FaultSpec::from_json(json!({ tag: { key: name } }))
        .map_err(|e| format!("fault `{name}` as a {tag}: {e}"))
}

pub fn input(s: &Schedule, spec: &VisitaSpec) -> Result<ScheduleInput, String> {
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
    let max_concurrent = s.max_concurrent.unwrap_or(1);
    if max_concurrent == 0 {
        return Err(":max-concurrent 0 places nothing".into());
    }
    if s.faults.is_empty() {
        return Err(":faults is empty".into());
    }
    let mut faults = Vec::new();
    for name in &s.faults {
        if faults.iter().any(|(n, _)| n == name) {
            return Err(format!(":faults names `{name}` twice"));
        }
        let f = spec
            .fixtures
            .iter()
            .find(|x| &x.name == name)
            .ok_or_else(|| format!("fault `{name}` is no fixture"))?;
        faults.push((name.clone(), fault_spec(name, f)?));
    }
    Ok(ScheduleInput {
        seed: s.seed,
        duration: d(&s.duration)?,
        interval,
        hold,
        faults,
        max_concurrent,
    })
}

#[must_use]
pub fn steps(s: &ScheduleInput, events: &[Event]) -> Vec<Step> {
    let names: Vec<&str> = s.faults.iter().map(|(n, _)| n.as_str()).collect();
    let mut out = vec![Step::Phase(format!(
        "schedule seed={} faults={} max-concurrent={}",
        s.seed,
        names.join(","),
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
            match input(s, self).and_then(|inp| Ok(steps(&inp, &scheduler.events(&inp)?))) {
                Ok(more) => expanded.extend(more),
                Err(e) => errs.push(format!("step {i} :schedule: {e}")),
            }
        }
        if errs.is_empty() {
            self.steps = expanded;
            Ok(())
        } else {
            Err(errs.join("\n"))
        }
    }
}
