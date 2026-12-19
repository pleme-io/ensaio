use serde::{Deserialize, Serialize};

use super::spec::{Action, Step, VisitaSpec};
use crate::fixture::{Cleanup, Effect, Fixture};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub key: String,
    pub value: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct NodeClassRef {
    pub group: String,
    pub kind: String,
    pub name: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Requirement {
    pub key: String,
    pub operator: String,
    #[serde(default)]
    pub values: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Consolidation {
    #[default]
    Never,
    WhenEmpty,
    WhenEmptyOrUnderutilized,
}

impl Consolidation {
    #[must_use]
    pub fn policy(self) -> &'static str {
        match self {
            Self::Never | Self::WhenEmpty => "WhenEmpty",
            Self::WhenEmptyOrUnderutilized => "WhenEmptyOrUnderutilized",
        }
    }
}

pub const CONSOLIDATE_AFTER: &str = "1m";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PoolSizing {
    pub parallelism: u32,
    pub cpu_request: String,
    pub node_cpu: String,
}

impl PoolSizing {
    pub fn cpu_limit(&self) -> Result<String, String> {
        let q = |what: &str, v: &str| {
            breathe_resize::parse("cpu", v)
                .ok_or_else(|| format!(":sizing {what} `{v}` is not a cpu quantity"))
        };
        if self.parallelism == 0 {
            return Err(":sizing :parallelism must be at least 1".into());
        }
        let req = q(":cpu-request", &self.cpu_request)?;
        let node = q(":node-cpu", &self.node_cpu)?;
        if req == 0 || node == 0 {
            return Err(":sizing :cpu-request and :node-cpu must be above zero".into());
        }
        let m = u64::from(self.parallelism) * req + node;
        Ok(if m % 1000 == 0 {
            (m / 1000).to_string()
        } else {
            format!("{m}m")
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct WarmUp {
    pub namespace: String,
    pub image: String,
    #[serde(default)]
    pub replicas: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Toleration {
    pub key: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub effect: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ChaosMode {
    #[default]
    One,
    All,
    Fixed,
    FixedPercent,
    RandomMaxPercent,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ChaosScope {
    pub namespace: String,
    pub selector: String,
    #[serde(default)]
    pub mode: ChaosMode,
    #[serde(default)]
    pub value: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PodChaosAction {
    PodKill,
    PodFailure,
    ContainerKill,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Direction {
    Both,
    To,
    From,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum DnsAction {
    Error,
    Random,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", rename_all_fields = "camelCase")]
pub enum NetworkFault {
    Partition {
        direction: Direction,
        target_selector: String,
        #[serde(default)]
        target_namespace: Option<String>,
    },
    Loss {
        loss: String,
        #[serde(default)]
        correlation: Option<String>,
    },
    Delay {
        latency: String,
        #[serde(default)]
        jitter: Option<String>,
        #[serde(default)]
        correlation: Option<String>,
    },
    Bandwidth {
        rate: String,
        limit: u64,
        buffer: u64,
    },
    Dns {
        action: DnsAction,
        #[serde(default)]
        patterns: Vec<String>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", rename_all_fields = "camelCase")]
pub enum IoFault {
    Latency { delay: String },
    Fault { errno: u32 },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CpuStress {
    pub workers: u32,
    #[serde(default)]
    pub load: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct MemoryStress {
    pub workers: u32,
    pub size: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Pick {
    One,
    All,
    Count(u32),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub container: String,
    pub argv: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Sig {
    Stop,
    Cont,
    Term,
    Kill,
}

impl Sig {
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Stop => "STOP",
            Self::Cont => "CONT",
            Self::Term => "TERM",
            Self::Kill => "KILL",
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FisAction {
    pub name: String,
    pub action_id: String,
    #[serde(default)]
    pub parameters: Vec<Label>,
    #[serde(default)]
    pub targets: Vec<Label>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FisTarget {
    pub name: String,
    pub resource_type: String,
    pub selection_mode: String,
    #[serde(default)]
    pub resource_tags: Vec<Label>,
    #[serde(default)]
    pub resource_arns: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FisTemplate {
    pub description: String,
    pub actions: Vec<FisAction>,
    pub targets: Vec<FisTarget>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Schedule {
    pub seed: u64,
    pub duration: String,
    pub interval: Vec<String>,
    pub faults: Vec<String>,
    #[serde(default)]
    pub hold: Option<Vec<String>>,
    #[serde(default)]
    pub max_concurrent: Option<u32>,
}

pub fn parse_selector(s: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for term in s.split(',') {
        let (k, v) = term
            .split_once('=')
            .filter(|(k, v)| !k.is_empty() && !v.is_empty() && !k.ends_with('!') && !v.contains('='))
            .ok_or_else(|| {
                format!("selector `{s}`: `{term}` is not `key=value` (only equality terms are complementable)")
            })?;
        out.push((k.trim().to_string(), v.trim().to_string()));
    }
    Ok(out)
}

#[must_use]
pub fn parse_bytes(q: &str) -> Option<u64> {
    let q = q.trim();
    let split = q.find(|c: char| !c.is_ascii_digit()).unwrap_or(q.len());
    let (n, unit) = q.split_at(split);
    let n: u64 = n.parse().ok()?;
    let mult: u64 = match unit {
        "" => 1,
        "K" | "k" => 1000,
        "Ki" => 1 << 10,
        "M" => 1_000_000,
        "Mi" => 1 << 20,
        "G" => 1_000_000_000,
        "Gi" => 1 << 30,
        "T" => 1_000_000_000_000,
        "Ti" => 1 << 40,
        "B" => 1,
        "KB" => 1000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        _ => return None,
    };
    n.checked_mul(mult)
}

fn duration_ok(d: &str) -> bool {
    humantime::parse_duration(d).is_ok()
}

fn check_duration(name: &str, d: Option<&String>, errs: &mut Vec<String>) {
    if let Some(d) = d
        && !duration_ok(d)
    {
        errs.push(format!("fixture `{name}`: `{d}` is not a duration"));
    }
}

#[must_use]
pub fn dns_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

fn require_cleanup(f: &Fixture, word: &str, want: &Cleanup, errs: &mut Vec<String>) {
    let ok = match want {
        Cleanup::OwnInverse => matches!(f.cleanup, Cleanup::OwnInverse),
        Cleanup::Transient { .. } => matches!(f.cleanup, Cleanup::Transient { .. }),
        _ => true,
    };
    if !ok {
        let what = match want {
            Cleanup::Transient { .. } => {
                "(:transient (:reason …)) — it has nothing to put back".to_string()
            }
            _ => "own-inverse — its undo removes exactly what it added".to_string(),
        };
        errs.push(format!(
            "fixture `{}`: {word} must declare :cleanup {what}",
            f.name
        ));
    }
}

fn require_effect(f: &Fixture, word: &str, want: Effect, errs: &mut Vec<String>) {
    if f.effect != want {
        let w = match want {
            Effect::Create => "create",
            Effect::Mutate => "mutate",
        };
        errs.push(format!(
            "fixture `{}`: {word} is :effect {w}; declare it",
            f.name
        ));
    }
}

fn first_place(spec: &VisitaSpec, name: &str) -> Option<usize> {
    spec.steps
        .iter()
        .position(|s| matches!(s, Step::Place(n) if n == name))
}

fn transient() -> Cleanup {
    Cleanup::Transient {
        reason: String::new(),
    }
}

impl VisitaSpec {
    #[must_use]
    pub fn nodepool_fixture(&self, name: &str) -> Option<&Action> {
        self.fixtures
            .iter()
            .find(|f| f.name == name)
            .and_then(|f| f.action.as_ref())
            .filter(|a| matches!(a, Action::CarveNodepool { .. }))
    }

    fn engine_fixtures(&self) -> Vec<&Fixture> {
        self.fixtures
            .iter()
            .filter(|f| matches!(f.action, Some(Action::ChaosEngine { .. })))
            .collect()
    }

    fn placed_before(&self, earlier: &str, later: &str) -> bool {
        let f = self.fixtures.iter().find(|f| f.name == later);
        if f.is_some_and(|f| f.after.iter().any(|a| a == earlier)) {
            return true;
        }
        match (first_place(self, earlier), first_place(self, later)) {
            (Some(e), Some(l)) => e < l,
            (_, None) => true,
            (None, Some(_)) => false,
        }
    }

    pub(crate) fn validate_fault(&self, f: &Fixture, action: &Action, errs: &mut Vec<String>) {
        let name = f.name.as_str();
        match action {
            Action::CarveNodepool {
                name: pool,
                node_class,
                taint_key,
                label_key,
                label_value,
                cpu_limit,
                memory_limit,
                ttl,
                warm_up,
                timeout,
                requirements,
                consolidation,
                consolidate_after,
                sizing,
                ..
            } => {
                require_cleanup(f, "carve-nodepool", &Cleanup::OwnInverse, errs);
                require_effect(f, "carve-nodepool", Effect::Create, errs);
                if !dns_label(pool) {
                    errs.push(format!(
                        "fixture `{name}`: nodepool `{pool}` is not a DNS label"
                    ));
                }
                if node_class.group.is_empty()
                    || node_class.kind.is_empty()
                    || node_class.name.is_empty()
                {
                    errs.push(format!(
                        "fixture `{name}`: :node-class needs :group, :kind and :name"
                    ));
                }
                if taint_key.is_empty() || label_key.is_empty() || label_value.is_empty() {
                    errs.push(format!(
                        "fixture `{name}`: carve-nodepool needs :taint-key, :label-key and :label-value"
                    ));
                }
                if (cpu_limit.is_empty() && sizing.is_none()) || memory_limit.is_empty() {
                    errs.push(format!(
                        "fixture `{name}`: carve-nodepool needs :cpu-limit (or :sizing) and :memory-limit — an unbounded pool can buy without end"
                    ));
                }
                match sizing {
                    Some(_) if !cpu_limit.is_empty() => errs.push(format!(
                        "fixture `{name}`: carve-nodepool declares both :cpu-limit and :sizing; the limit has one source"
                    )),
                    Some(z) => {
                        if let Err(e) = z.cpu_limit() {
                            errs.push(format!("fixture `{name}`: {e}"));
                        }
                    }
                    None => {}
                }
                if consolidate_after.is_some() && *consolidation == Consolidation::Never {
                    errs.push(format!(
                        "fixture `{name}`: :consolidate-after needs :consolidation when-empty or when-empty-or-underutilized"
                    ));
                }
                check_duration(name, consolidate_after.as_ref(), errs);
                for r in requirements {
                    if r.key.is_empty()
                        || !["In", "NotIn", "Exists", "DoesNotExist", "Gt", "Lt"]
                            .contains(&r.operator.as_str())
                    {
                        errs.push(format!(
                            "fixture `{name}`: requirement `{}` needs a key and an operator (In, NotIn, Exists, DoesNotExist, Gt, Lt)",
                            r.key
                        ));
                    }
                }
                check_duration(name, ttl.as_ref(), errs);
                check_duration(name, timeout.as_ref(), errs);
                if let Some(w) = warm_up
                    && (w.namespace.is_empty() || w.image.is_empty())
                {
                    errs.push(format!(
                        "fixture `{name}`: :warm-up needs :namespace and :image"
                    ));
                }
                let pools_covered = self
                    .natural_state
                    .iter()
                    .any(|s| s.kinds.iter().any(|k| k.starts_with("nodepool")));
                let nodes_covered = self.natural_state.iter().any(|s| {
                    s.kinds.iter().any(|k| k == "nodes" || k == "node")
                        && s.selector
                            .as_deref()
                            .is_some_and(|sel| sel.contains(label_key))
                });
                if !pools_covered || !nodes_covered {
                    errs.push(format!(
                        "fixture `{name}`: the :natural-state must select nodepools and nodes labelled `{label_key}`, so the restore diff proves the hardware is gone"
                    ));
                }
            }
            Action::ChaosEngine {
                chart,
                version,
                manifest,
                node_selector,
                tolerations,
                socket_path,
                timeout,
                namespace,
                ..
            } => {
                require_cleanup(f, "chaos-engine", &Cleanup::OwnInverse, errs);
                require_effect(f, "chaos-engine", Effect::Create, errs);
                if !dns_label(namespace) {
                    errs.push(format!(
                        "fixture `{name}`: namespace `{namespace}` is not a DNS label"
                    ));
                }
                match (chart, manifest) {
                    (Some(_), None) => {
                        let pinned = version.as_deref().is_some_and(|v| {
                            !v.is_empty()
                                && v != "latest"
                                && v.chars().all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c))
                                && v.chars().next().is_some_and(|c| c.is_ascii_digit() || c == 'v')
                        });
                        if !pinned {
                            errs.push(format!(
                                "fixture `{name}`: a :chart needs a pinned :version (an exact version, no range)"
                            ));
                        }
                    }
                    (None, Some(_)) => {}
                    _ => errs.push(format!(
                        "fixture `{name}`: chaos-engine names exactly one of :chart (rendered by helm template) or :manifest (pre-rendered)"
                    )),
                }
                if node_selector.is_empty() || tolerations.is_empty() {
                    errs.push(format!(
                        "fixture `{name}`: chaos-engine needs :node-selector and :tolerations — the controller and daemon run only on carved hardware"
                    ));
                }
                if !socket_path.starts_with('/') {
                    errs.push(format!(
                        "fixture `{name}`: :socket-path `{socket_path}` is not an absolute path"
                    ));
                }
                check_duration(name, timeout.as_ref(), errs);
                for pool in self.fixtures.iter().filter_map(|p| match &p.action {
                    Some(Action::CarveNodepool {
                        label_key,
                        label_value,
                        taint_key,
                        ..
                    }) => Some((label_key, label_value, taint_key)),
                    _ => None,
                }) {
                    let (lk, lv, tk) = pool;
                    let pinned = node_selector.iter().any(|l| &l.key == lk && &l.value == lv)
                        && tolerations.iter().any(|t| &t.key == tk);
                    if !pinned {
                        errs.push(format!(
                            "fixture `{name}`: the engine must select the carved nodepool (`{lk}={lv}`) and tolerate its taint `{tk}`"
                        ));
                    }
                }
            }
            Action::PodChaos {
                scope,
                duration,
                timeout,
                ..
            }
            | Action::TimeChaos {
                scope,
                duration,
                timeout,
                ..
            }
            | Action::StressChaos {
                scope,
                duration,
                timeout,
                ..
            }
            | Action::NetworkChaos {
                scope,
                duration,
                timeout,
                ..
            }
            | Action::IoChaos {
                scope,
                duration,
                timeout,
                ..
            } => {
                let word = super::config::FixtureClass::of(action).word();
                require_cleanup(f, &word, &Cleanup::OwnInverse, errs);
                require_effect(f, &word, Effect::Create, errs);
                if let Err(e) = parse_selector(&scope.selector) {
                    errs.push(format!("fixture `{name}`: {e}"));
                }
                if scope.namespace.is_empty() {
                    errs.push(format!("fixture `{name}`: :scope names no :namespace"));
                }
                if !matches!(scope.mode, ChaosMode::One | ChaosMode::All) && scope.value.is_none() {
                    errs.push(format!(
                        "fixture `{name}`: :mode {:?} needs a :value",
                        scope.mode
                    ));
                }
                check_duration(name, duration.as_ref(), errs);
                check_duration(name, timeout.as_ref(), errs);
                let engines = self.engine_fixtures();
                if engines.is_empty() {
                    errs.push(format!(
                        "fixture `{name}`: {word} needs a chaos-engine fixture in the trial; a visita never adopts an engine it did not install"
                    ));
                } else if !engines.iter().any(|e| self.placed_before(&e.name, name)) {
                    errs.push(format!(
                        "fixture `{name}`: the chaos-engine must be placed before {word}"
                    ));
                }
                Self::validate_chaos_detail(name, action, errs);
            }
            Action::DeletePod {
                selector,
                pick,
                timeout,
                ..
            } => {
                require_cleanup(f, "delete-pod", &transient(), errs);
                require_effect(f, "delete-pod", Effect::Mutate, errs);
                if let Err(e) = parse_selector(selector) {
                    errs.push(format!("fixture `{name}`: {e}"));
                }
                if matches!(pick, Pick::Count(0)) {
                    errs.push(format!(
                        "fixture `{name}`: :pick (:count 0) deletes nothing"
                    ));
                }
                check_duration(name, timeout.as_ref(), errs);
            }
            Action::Partition {
                selector,
                peer_selector,
                probe,
                timeout,
                ..
            } => {
                require_cleanup(f, "partition", &Cleanup::OwnInverse, errs);
                require_effect(f, "partition", Effect::Create, errs);
                for s in [selector, peer_selector] {
                    if let Err(e) = parse_selector(s) {
                        errs.push(format!("fixture `{name}`: {e}"));
                    }
                }
                if probe.container.is_empty() || probe.argv.is_empty() {
                    errs.push(format!(
                        "fixture `{name}`: :probe needs :container and :argv — a cut nobody tried to cross is not proven"
                    ));
                }
                check_duration(name, timeout.as_ref(), errs);
            }
            Action::FillDisk {
                pod,
                selector,
                path,
                leave_free,
                file,
                container,
                ..
            } => {
                require_cleanup(f, "fill-disk", &Cleanup::OwnInverse, errs);
                require_effect(f, "fill-disk", Effect::Create, errs);
                if pod.is_some() == selector.is_some() {
                    errs.push(format!(
                        "fixture `{name}`: fill-disk names exactly one of :pod or :selector"
                    ));
                }
                if container.is_empty() {
                    errs.push(format!("fixture `{name}`: fill-disk needs :container"));
                }
                if !path.starts_with('/') {
                    errs.push(format!(
                        "fixture `{name}`: :path `{path}` is not an absolute path"
                    ));
                }
                if parse_bytes(leave_free).is_none() {
                    errs.push(format!(
                        "fixture `{name}`: :leave-free `{leave_free}` is not a byte quantity"
                    ));
                }
                if let Some(n) = file
                    && (n.is_empty() || n.contains('/') || n == "." || n == "..")
                {
                    errs.push(format!(
                        "fixture `{name}`: :file `{n}` must be a plain file name inside :path"
                    ));
                }
            }
            Action::Signal {
                pod,
                selector,
                process,
                signal,
                container,
                ..
            } => {
                require_effect(f, "signal", Effect::Mutate, errs);
                if *signal == Sig::Stop {
                    require_cleanup(f, "signal STOP", &Cleanup::OwnInverse, errs);
                } else {
                    require_cleanup(f, &format!("signal {}", signal.word()), &transient(), errs);
                }
                if pod.is_some() == selector.is_some() {
                    errs.push(format!(
                        "fixture `{name}`: signal names exactly one of :pod or :selector"
                    ));
                }
                if container.is_empty() {
                    errs.push(format!("fixture `{name}`: signal needs :container"));
                }
                if process.is_empty() || process.contains('/') || process.len() > 15 {
                    errs.push(format!(
                        "fixture `{name}`: :process `{process}` must be a process name (comm, at most 15 characters)"
                    ));
                }
            }
            Action::AwsFis {
                template_id,
                template,
                role_arn,
                timeout,
                ..
            } => {
                require_cleanup(f, "aws-fis", &Cleanup::OwnInverse, errs);
                require_effect(f, "aws-fis", Effect::Mutate, errs);
                match (template_id, template) {
                    (Some(id), None) if !id.is_empty() => {}
                    (None, Some(t)) => {
                        if !role_arn.as_deref().is_some_and(|r| r.starts_with("arn:")) {
                            errs.push(format!(
                                "fixture `{name}`: a typed :template needs a :role-arn"
                            ));
                        }
                        if t.actions.is_empty() || t.targets.is_empty() {
                            errs.push(format!(
                                "fixture `{name}`: a :template needs :actions and :targets"
                            ));
                        }
                    }
                    _ => errs.push(format!(
                        "fixture `{name}`: aws-fis names exactly one of :template-id or :template"
                    )),
                }
                check_duration(name, timeout.as_ref(), errs);
            }
            Action::Ec2ForceStop {
                nodepool, timeout, ..
            } => {
                require_cleanup(f, "ec2-force-stop", &transient(), errs);
                require_effect(f, "ec2-force-stop", Effect::Mutate, errs);
                if self.nodepool_fixture(nodepool).is_none() {
                    errs.push(format!(
                        "fixture `{name}`: :nodepool `{nodepool}` is not a carve-nodepool fixture; only carved hardware may be stopped"
                    ));
                } else if !self.placed_before(nodepool, name) {
                    errs.push(format!(
                        "fixture `{name}`: :nodepool `{nodepool}` must be placed before it"
                    ));
                }
                check_duration(name, timeout.as_ref(), errs);
            }
            _ => {}
        }
    }

    fn validate_chaos_detail(name: &str, action: &Action, errs: &mut Vec<String>) {
        match action {
            Action::NetworkChaos { fault, .. } => match fault {
                NetworkFault::Partition {
                    target_selector, ..
                } => {
                    if let Err(e) = parse_selector(target_selector) {
                        errs.push(format!("fixture `{name}`: {e}"));
                    }
                }
                NetworkFault::Loss { loss, .. } => {
                    if loss
                        .parse::<f64>()
                        .map_or(true, |l| !(0.0..=100.0).contains(&l))
                    {
                        errs.push(format!(
                            "fixture `{name}`: :loss `{loss}` is not a percentage"
                        ));
                    }
                }
                NetworkFault::Delay {
                    latency, jitter, ..
                } => {
                    for d in std::iter::once(latency).chain(jitter.iter()) {
                        if !duration_ok(d) {
                            errs.push(format!("fixture `{name}`: `{d}` is not a duration"));
                        }
                    }
                }
                NetworkFault::Bandwidth {
                    rate,
                    limit,
                    buffer,
                } => {
                    if rate.is_empty() || *limit == 0 || *buffer == 0 {
                        errs.push(format!(
                            "fixture `{name}`: :bandwidth needs :rate, :limit and :buffer"
                        ));
                    }
                }
                NetworkFault::Dns { patterns, .. } => {
                    if patterns.is_empty() {
                        errs.push(format!(
                            "fixture `{name}`: :dns needs :patterns — an empty list would break every lookup"
                        ));
                    }
                }
            },
            Action::IoChaos {
                volume_path,
                fault,
                percent,
                ..
            } => {
                if !volume_path.starts_with('/') {
                    errs.push(format!(
                        "fixture `{name}`: :volume-path `{volume_path}` is not an absolute path"
                    ));
                }
                if let IoFault::Latency { delay } = fault
                    && !duration_ok(delay)
                {
                    errs.push(format!("fixture `{name}`: `{delay}` is not a duration"));
                }
                if percent.is_some_and(|p| p == 0 || p > 100) {
                    errs.push(format!("fixture `{name}`: :percent must be 1..100"));
                }
            }
            Action::TimeChaos { time_offset, .. } => {
                let t = time_offset.trim_start_matches('-');
                if !duration_ok(t) {
                    errs.push(format!(
                        "fixture `{name}`: :time-offset `{time_offset}` is not a duration"
                    ));
                }
            }
            Action::StressChaos { cpu, memory, .. } => {
                if cpu.is_none() && memory.is_none() {
                    errs.push(format!(
                        "fixture `{name}`: stress-chaos needs :cpu or :memory"
                    ));
                }
                if let Some(m) = memory
                    && parse_bytes(&m.size).is_none()
                    && !m.size.ends_with('%')
                {
                    errs.push(format!(
                        "fixture `{name}`: :size `{}` is not a byte quantity or a percentage",
                        m.size
                    ));
                }
            }
            _ => {}
        }
    }
}
