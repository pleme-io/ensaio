use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::carve::RUN_LABEL;
use super::faults::{
    ChaosMode, ChaosScope, Direction, FisTemplate, IoFault, Label, NetworkFault, NodeClassRef,
    Pick, Requirement, Toleration, WarmUp, parse_selector,
};
use super::spec::Action;

pub const CHAOS_API: &str = "chaos-mesh.org/v1alpha1";
pub const CHAOS_GROUP: &str = "chaos-mesh.org";
pub const NODEPOOL_LABEL: &str = "karpenter.sh/nodepool";
pub const INJECT_ANNOTATION: &str = "chaos-mesh.org/inject";

fn labels(pairs: &[Label]) -> Value {
    Value::Object(
        pairs
            .iter()
            .map(|l| (l.key.clone(), Value::String(l.value.clone())))
            .collect(),
    )
}

fn toleration(t: &Toleration) -> Value {
    let mut m = Map::new();
    m.insert("key".into(), json!(t.key));
    match &t.value {
        Some(v) => {
            m.insert("operator".into(), json!("Equal"));
            m.insert("value".into(), json!(v));
        }
        None => {
            m.insert("operator".into(), json!("Exists"));
        }
    }
    m.insert(
        "effect".into(),
        json!(t.effect.clone().unwrap_or_else(|| "NoSchedule".into())),
    );
    Value::Object(m)
}

fn requirement(key: &str, values: &[String]) -> Value {
    json!({"key": key, "operator": "In", "values": values})
}

pub struct NodepoolShape<'a> {
    pub name: &'a str,
    pub node_class: &'a NodeClassRef,
    pub taint_key: &'a str,
    pub taint_value: Option<&'a str>,
    pub label_key: &'a str,
    pub label_value: &'a str,
    pub arch: &'a [String],
    pub capacity_types: &'a [String],
    pub instance_categories: &'a [String],
    pub instance_sizes: &'a [String],
    pub requirements: &'a [Requirement],
    pub cpu_limit: String,
    pub memory_limit: &'a str,
    pub ttl: Option<&'a str>,
    pub consolidation: super::faults::Consolidation,
    pub consolidate_after: &'a str,
}

impl<'a> NodepoolShape<'a> {
    #[must_use]
    pub fn of(a: &'a Action) -> Option<Self> {
        match a {
            Action::CarveNodepool {
                name,
                node_class,
                taint_key,
                taint_value,
                label_key,
                label_value,
                arch,
                capacity_types,
                instance_categories,
                instance_sizes,
                requirements,
                cpu_limit,
                memory_limit,
                ttl,
                consolidation,
                consolidate_after,
                sizing,
                ..
            } => Some(Self {
                name,
                node_class,
                taint_key,
                taint_value: taint_value.as_deref(),
                label_key,
                label_value,
                arch,
                capacity_types,
                instance_categories,
                instance_sizes,
                requirements,
                cpu_limit: sizing
                    .as_ref()
                    .and_then(|z| z.cpu_limit().ok())
                    .unwrap_or_else(|| cpu_limit.clone()),
                memory_limit,
                ttl: ttl.as_deref(),
                consolidation: *consolidation,
                consolidate_after: consolidate_after
                    .as_deref()
                    .unwrap_or(super::faults::CONSOLIDATE_AFTER),
            }),
            _ => None,
        }
    }

    #[must_use]
    pub fn taint(&self) -> Value {
        let mut t = Map::new();
        t.insert("key".into(), json!(self.taint_key));
        if let Some(v) = self.taint_value {
            t.insert("value".into(), json!(v));
        }
        t.insert("effect".into(), json!("NoSchedule"));
        Value::Object(t)
    }
}

#[must_use]
pub fn disruption(p: &NodepoolShape<'_>) -> Value {
    match p.consolidation {
        super::faults::Consolidation::Never => json!({
            "consolidationPolicy": "WhenEmpty",
            "consolidateAfter": "Never",
            "budgets": [{"nodes": "0"}],
        }),
        c => json!({
            "consolidationPolicy": c.policy(),
            "consolidateAfter": p.consolidate_after,
            "budgets": [
                {"nodes": "0", "reasons": ["Drifted"]},
                {"nodes": "100%", "reasons": ["Empty", "Underutilized"]},
            ],
        }),
    }
}

#[must_use]
pub fn nodepool_object(p: &NodepoolShape<'_>, run: &str) -> Value {
    let mut reqs = Vec::new();
    for (key, values) in [
        ("kubernetes.io/arch", p.arch),
        ("karpenter.sh/capacity-type", p.capacity_types),
        ("karpenter.k8s.aws/instance-category", p.instance_categories),
        ("karpenter.k8s.aws/instance-size", p.instance_sizes),
    ] {
        if !values.is_empty() {
            reqs.push(requirement(key, values));
        }
    }
    for r in p.requirements {
        let mut m = Map::new();
        m.insert("key".into(), json!(r.key));
        m.insert("operator".into(), json!(r.operator));
        if !r.values.is_empty() {
            m.insert("values".into(), json!(r.values));
        }
        reqs.push(Value::Object(m));
    }
    json!({
        "apiVersion": "karpenter.sh/v1",
        "kind": "NodePool",
        "metadata": {"name": p.name, "labels": {RUN_LABEL: run}},
        "spec": {
            "template": {
                "metadata": {"labels": {p.label_key: p.label_value, RUN_LABEL: run}},
                "spec": {
                    "nodeClassRef": {
                        "group": p.node_class.group,
                        "kind": p.node_class.kind,
                        "name": p.node_class.name,
                    },
                    "taints": [p.taint()],
                    "requirements": reqs,
                    "expireAfter": p.ttl.unwrap_or("Never"),
                },
            },
            "limits": {"cpu": p.cpu_limit, "memory": p.memory_limit},
            "disruption": disruption(p),
        },
    })
}

#[must_use]
pub fn warm_up_object(p: &NodepoolShape<'_>, w: &WarmUp, run: &str) -> Value {
    let name = format!("ensaio-warm-{}", p.name);
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": name, "labels": {RUN_LABEL: run}},
        "spec": {
            "replicas": w.replicas.unwrap_or(1),
            "selector": {"matchLabels": {"ensaio.pleme.io/warm": p.name}},
            "template": {
                "metadata": {"labels": {"ensaio.pleme.io/warm": p.name, RUN_LABEL: run}},
                "spec": {
                    "nodeSelector": {p.label_key: p.label_value},
                    "tolerations": [toleration(&Toleration {
                        key: p.taint_key.to_string(),
                        value: p.taint_value.map(str::to_string),
                        effect: Some("NoSchedule".into()),
                    })],
                    "terminationGracePeriodSeconds": 0,
                    "containers": [{
                        "name": "pause",
                        "image": w.image,
                        "resources": {"requests": {"cpu": "10m", "memory": "16Mi"}},
                    }],
                },
            },
        },
    })
}

#[must_use]
pub fn node_ready(node: &Value) -> bool {
    node.pointer("/status/conditions")
        .and_then(Value::as_array)
        .is_some_and(|cs| {
            cs.iter().any(|c| {
                c.get("type").and_then(Value::as_str) == Some("Ready")
                    && c.get("status").and_then(Value::as_str) == Some("True")
            })
        })
}

#[must_use]
pub fn condition_true(obj: &Value, kind: &str) -> bool {
    obj.pointer("/status/conditions")
        .and_then(Value::as_array)
        .is_some_and(|cs| {
            cs.iter().any(|c| {
                c.get("type").and_then(Value::as_str) == Some(kind)
                    && c.get("status").and_then(Value::as_str) == Some("True")
            })
        })
}

pub struct EngineShape<'a> {
    pub runtime: &'a str,
    pub socket_path: &'a str,
    pub node_selector: &'a [Label],
    pub tolerations: &'a [Toleration],
    pub dns_server: bool,
}

#[must_use]
pub fn engine_values(e: &EngineShape<'_>) -> Value {
    let sel = labels(e.node_selector);
    let tol: Vec<Value> = e.tolerations.iter().map(toleration).collect();
    json!({
        "controllerManager": {
            "enableFilterNamespace": true,
            "nodeSelector": sel,
            "tolerations": tol,
        },
        "chaosDaemon": {
            "runtime": e.runtime,
            "socketPath": e.socket_path,
            "nodeSelector": sel,
            "tolerations": tol,
        },
        "dashboard": {"create": false},
        "dnsServer": {"create": e.dns_server, "nodeSelector": sel, "tolerations": tol},
    })
}

pub fn pin_workloads(objects: &mut [Value], node_selector: &[Label], tolerations: &[Toleration]) {
    let tol: Vec<Value> = tolerations.iter().map(toleration).collect();
    for o in objects.iter_mut() {
        let kind = o.get("kind").and_then(Value::as_str).unwrap_or_default();
        if !matches!(kind, "Deployment" | "DaemonSet" | "StatefulSet" | "Job") {
            continue;
        }
        if let Some(spec) = o
            .pointer_mut("/spec/template/spec")
            .and_then(Value::as_object_mut)
        {
            let sel = spec.entry("nodeSelector").or_insert_with(|| json!({}));
            if let Some(m) = sel.as_object_mut() {
                for l in node_selector {
                    m.insert(l.key.clone(), json!(l.value));
                }
            }
            let ts = spec.entry("tolerations").or_insert_with(|| json!([]));
            if let Some(a) = ts.as_array_mut() {
                a.extend(tol.iter().cloned());
            }
        }
    }
}

pub fn label_run(objects: &mut [Value], run: &str) {
    for o in objects.iter_mut() {
        if let Some(meta) = o.get_mut("metadata").and_then(Value::as_object_mut) {
            let l = meta.entry("labels").or_insert_with(|| json!({}));
            if let Some(m) = l.as_object_mut() {
                m.insert(RUN_LABEL.into(), json!(run));
            }
        }
    }
}

#[must_use]
pub fn engine_namespace(name: &str, run: &str) -> Value {
    json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": name, "labels": {RUN_LABEL: run}}})
}

#[must_use]
pub fn chaos_crds(crds: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = crds
        .iter()
        .filter_map(|c| c.pointer("/metadata/name").and_then(Value::as_str))
        .filter(|n| n.ends_with(&format!(".{CHAOS_GROUP}")))
        .map(str::to_string)
        .collect();
    out.sort();
    out
}

#[must_use]
pub fn chaos_webhooks(configs: &[Value], engine_namespace: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    for c in configs {
        let name = c
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let kind = c.get("kind").and_then(Value::as_str).unwrap_or("webhook");
        let by_name = name.contains("chaos-mesh");
        let by_service = engine_namespace.is_some_and(|ns| {
            c.get("webhooks")
                .and_then(Value::as_array)
                .is_some_and(|ws| {
                    ws.iter().any(|w| {
                        w.pointer("/clientConfig/service/namespace")
                            .and_then(Value::as_str)
                            == Some(ns)
                    })
                })
        });
        let by_group = c
            .get("webhooks")
            .and_then(Value::as_array)
            .is_some_and(|ws| {
                ws.iter().any(|w| {
                    w.get("rules").and_then(Value::as_array).is_some_and(|rs| {
                        rs.iter().any(|r| {
                            r.get("apiGroups")
                                .and_then(Value::as_array)
                                .is_some_and(|g| g.iter().any(|x| x.as_str() == Some(CHAOS_GROUP)))
                        })
                    })
                })
            });
        if by_name || by_service || by_group {
            out.push(format!("{kind}/{name}"));
        }
    }
    out.sort();
    out
}

fn mode_word(m: ChaosMode) -> &'static str {
    match m {
        ChaosMode::One => "one",
        ChaosMode::All => "all",
        ChaosMode::Fixed => "fixed",
        ChaosMode::FixedPercent => "fixed-percent",
        ChaosMode::RandomMaxPercent => "random-max-percent",
    }
}

fn selector_of(namespace: &str, selector: &str) -> Value {
    let pairs = parse_selector(selector).unwrap_or_default();
    let m: Map<String, Value> = pairs.into_iter().map(|(k, v)| (k, json!(v))).collect();
    json!({"namespaces": [namespace], "labelSelectors": m})
}

fn base_spec(
    scope: &ChaosScope,
    duration: Option<&str>,
    containers: &[String],
) -> Map<String, Value> {
    let mut s = Map::new();
    s.insert("mode".into(), json!(mode_word(scope.mode)));
    if let Some(v) = &scope.value {
        s.insert("value".into(), json!(v));
    }
    s.insert(
        "selector".into(),
        selector_of(&scope.namespace, &scope.selector),
    );
    if let Some(d) = duration {
        s.insert("duration".into(), json!(d));
    }
    if !containers.is_empty() {
        s.insert("containerNames".into(), json!(containers));
    }
    s
}

#[must_use]
pub fn chaos_name(fixture: &str) -> String {
    let mut n = format!("ensaio-{}", super::lease::slug(fixture));
    n.truncate(63);
    n.trim_end_matches('-').to_string()
}

#[must_use]
pub fn chaos_object(fixture: &str, a: &Action, run: &str) -> Option<Value> {
    let (kind, scope, spec) = match a {
        Action::PodChaos {
            scope,
            action,
            container_names,
            duration,
            ..
        } => {
            let mut s = base_spec(scope, duration.as_deref(), container_names);
            s.insert("action".into(), serde_json::to_value(action).ok()?);
            ("PodChaos", scope, s)
        }
        Action::NetworkChaos {
            scope,
            fault,
            duration,
            ..
        } => {
            let mut s = base_spec(scope, duration.as_deref(), &[]);
            let kind = match fault {
                NetworkFault::Partition {
                    direction,
                    target_selector,
                    target_namespace,
                } => {
                    s.insert("action".into(), json!("partition"));
                    s.insert(
                        "direction".into(),
                        json!(match direction {
                            Direction::Both => "both",
                            Direction::To => "to",
                            Direction::From => "from",
                        }),
                    );
                    s.insert(
                        "target".into(),
                        json!({"mode": "all", "selector": selector_of(
                            target_namespace.as_deref().unwrap_or(&scope.namespace),
                            target_selector,
                        )}),
                    );
                    "NetworkChaos"
                }
                NetworkFault::Loss { loss, correlation } => {
                    s.insert("action".into(), json!("loss"));
                    s.insert(
                        "loss".into(),
                        json!({"loss": loss, "correlation": correlation.clone().unwrap_or_else(|| "0".into())}),
                    );
                    "NetworkChaos"
                }
                NetworkFault::Delay {
                    latency,
                    jitter,
                    correlation,
                } => {
                    s.insert("action".into(), json!("delay"));
                    s.insert(
                        "delay".into(),
                        json!({
                            "latency": latency,
                            "jitter": jitter.clone().unwrap_or_else(|| "0ms".into()),
                            "correlation": correlation.clone().unwrap_or_else(|| "0".into()),
                        }),
                    );
                    "NetworkChaos"
                }
                NetworkFault::Bandwidth {
                    rate,
                    limit,
                    buffer,
                } => {
                    s.insert("action".into(), json!("bandwidth"));
                    s.insert(
                        "bandwidth".into(),
                        json!({"rate": rate, "limit": limit, "buffer": buffer}),
                    );
                    "NetworkChaos"
                }
                NetworkFault::Dns { action, patterns } => {
                    s.insert("action".into(), serde_json::to_value(action).ok()?);
                    s.insert("patterns".into(), json!(patterns));
                    "DNSChaos"
                }
            };
            (kind, scope, s)
        }
        Action::IoChaos {
            scope,
            volume_path,
            path,
            fault,
            methods,
            percent,
            container_names,
            duration,
            ..
        } => {
            let mut s = base_spec(scope, duration.as_deref(), container_names);
            s.insert("volumePath".into(), json!(volume_path));
            if let Some(p) = path {
                s.insert("path".into(), json!(p));
            }
            match fault {
                IoFault::Latency { delay } => {
                    s.insert("action".into(), json!("latency"));
                    s.insert("delay".into(), json!(delay));
                }
                IoFault::Fault { errno } => {
                    s.insert("action".into(), json!("fault"));
                    s.insert("errno".into(), json!(errno));
                }
            }
            if !methods.is_empty() {
                s.insert("methods".into(), json!(methods));
            }
            s.insert("percent".into(), json!(percent.unwrap_or(100)));
            ("IOChaos", scope, s)
        }
        Action::TimeChaos {
            scope,
            time_offset,
            clock_ids,
            container_names,
            duration,
            ..
        } => {
            let mut s = base_spec(scope, duration.as_deref(), container_names);
            s.insert("timeOffset".into(), json!(time_offset));
            if !clock_ids.is_empty() {
                s.insert("clockIds".into(), json!(clock_ids));
            }
            ("TimeChaos", scope, s)
        }
        Action::StressChaos {
            scope,
            cpu,
            memory,
            container_names,
            duration,
            ..
        } => {
            let mut s = base_spec(scope, duration.as_deref(), container_names);
            let mut st = Map::new();
            if let Some(c) = cpu {
                let mut m = Map::new();
                m.insert("workers".into(), json!(c.workers));
                if let Some(l) = c.load {
                    m.insert("load".into(), json!(l));
                }
                st.insert("cpu".into(), Value::Object(m));
            }
            if let Some(m) = memory {
                st.insert(
                    "memory".into(),
                    json!({"workers": m.workers, "size": m.size}),
                );
            }
            s.insert("stressors".into(), Value::Object(st));
            ("StressChaos", scope, s)
        }
        _ => return None,
    };
    Some(json!({
        "apiVersion": CHAOS_API,
        "kind": kind,
        "metadata": {"name": chaos_name(fixture), "namespace": scope.namespace, "labels": {RUN_LABEL: run}},
        "spec": Value::Object(spec),
    }))
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", tag = "state")]
pub enum Injection {
    Injected { records: usize },
    Pending { why: String },
}

#[must_use]
pub fn injection(cr: &Value) -> Injection {
    let records: Vec<&Value> = cr
        .pointer("/status/experiment/containerRecords")
        .or_else(|| cr.pointer("/status/experiment/records"))
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let injected = records
        .iter()
        .filter(|r| r.get("phase").and_then(Value::as_str) == Some("Injected"))
        .count();
    if condition_true(cr, "AllInjected") && !records.is_empty() {
        return Injection::Injected {
            records: records.len(),
        };
    }
    if !records.is_empty() && injected == records.len() {
        return Injection::Injected { records: injected };
    }
    let phases: Vec<String> = records
        .iter()
        .map(|r| {
            format!(
                "{}={}",
                r.get("id").and_then(Value::as_str).unwrap_or("?"),
                r.get("phase").and_then(Value::as_str).unwrap_or("?")
            )
        })
        .collect();
    Injection::Pending {
        why: if records.is_empty() {
            "no injection record yet (does the selector select a pod in an injectable namespace?)"
                .into()
        } else {
            format!(
                "{injected}/{} injected: {}",
                records.len(),
                phases.join(", ")
            )
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Atom {
    Namespace(String),
    Label(String, String),
}

fn complement(namespace: &str, selector: &[(String, String)]) -> Vec<Atom> {
    std::iter::once(Atom::Namespace(namespace.to_string()))
        .chain(
            selector
                .iter()
                .map(|(k, v)| Atom::Label(k.clone(), v.clone())),
        )
        .collect()
}

fn peer(atoms: &[&Atom]) -> Value {
    let ns: Vec<Value> = atoms
        .iter()
        .filter_map(|a| match a {
            Atom::Namespace(n) => Some(
                json!({"key": "kubernetes.io/metadata.name", "operator": "NotIn", "values": [n]}),
            ),
            Atom::Label(..) => None,
        })
        .collect();
    let pod: Vec<Value> = atoms
        .iter()
        .filter_map(|a| match a {
            Atom::Label(k, v) => Some(json!({"key": k, "operator": "NotIn", "values": [v]})),
            Atom::Namespace(_) => None,
        })
        .collect();
    let mut p = Map::new();
    p.insert(
        "namespaceSelector".into(),
        if ns.is_empty() {
            json!({})
        } else {
            json!({"matchExpressions": ns})
        },
    );
    if !pod.is_empty() {
        p.insert("podSelector".into(), json!({"matchExpressions": pod}));
    }
    Value::Object(p)
}

fn excluding(sets: &[Vec<Atom>]) -> Vec<Value> {
    let mut combos: Vec<Vec<&Atom>> = vec![Vec::new()];
    for set in sets {
        combos = combos
            .iter()
            .flat_map(|c| {
                set.iter().map(move |a| {
                    let mut n = c.clone();
                    n.push(a);
                    n
                })
            })
            .collect();
    }
    combos.iter().map(|c| peer(c)).collect()
}

fn match_labels(pairs: &[(String, String)]) -> Value {
    Value::Object(pairs.iter().map(|(k, v)| (k.clone(), json!(v))).collect())
}

pub struct PartitionShape<'a> {
    pub namespace: &'a str,
    pub selector: &'a str,
    pub peer_namespace: &'a str,
    pub peer_selector: &'a str,
    pub direction: Direction,
    pub deny_dns: bool,
}

pub fn partition_objects(
    p: &PartitionShape<'_>,
    run: &str,
) -> Result<(Vec<Value>, Vec<Value>), String> {
    let a = parse_selector(p.selector)?;
    let b = parse_selector(p.peer_selector)?;
    let dns = complement("kube-system", &[("k8s-app".into(), "kube-dns".into())]);
    let policy = |name: &str, sel: &[(String, String)], ty: &str, peers: Vec<Value>| {
        let key = if ty == "Egress" { "to" } else { "from" };
        json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "NetworkPolicy",
            "metadata": {"name": name, "labels": {RUN_LABEL: run}},
            "spec": {
                "podSelector": {"matchLabels": match_labels(sel)},
                "policyTypes": [ty],
                (ty.to_ascii_lowercase()): [{key: peers}],
            },
        })
    };
    let egress_peers = |other_ns: &str, other: &[(String, String)]| {
        let mut sets = vec![complement(other_ns, other)];
        if p.deny_dns {
            sets.push(dns.clone());
        }
        excluding(&sets)
    };
    let (mut on_a, mut on_b) = (Vec::new(), Vec::new());
    if matches!(p.direction, Direction::To | Direction::Both) {
        on_a.push(policy(
            "ensaio-partition-egress",
            &a,
            "Egress",
            egress_peers(p.peer_namespace, &b),
        ));
        on_b.push(policy(
            "ensaio-partition-ingress",
            &b,
            "Ingress",
            excluding(&[complement(p.namespace, &a)]),
        ));
    }
    if matches!(p.direction, Direction::From | Direction::Both) {
        on_b.push(policy(
            "ensaio-partition-peer-egress",
            &b,
            "Egress",
            egress_peers(p.namespace, &a),
        ));
        on_a.push(policy(
            "ensaio-partition-peer-ingress",
            &a,
            "Ingress",
            excluding(&[complement(p.peer_namespace, &b)]),
        ));
    }
    Ok((on_a, on_b))
}

#[must_use]
pub fn selector_matches(selector: &Value, labels: &Value) -> bool {
    let label = |k: &str| labels.get(k).and_then(Value::as_str);
    let eq = selector
        .get("matchLabels")
        .and_then(Value::as_object)
        .is_none_or(|m| m.iter().all(|(k, v)| label(k) == v.as_str()));
    let exprs = selector
        .get("matchExpressions")
        .and_then(Value::as_array)
        .is_none_or(|es| {
            es.iter().all(|e| {
                let k = e.get("key").and_then(Value::as_str).unwrap_or_default();
                let values: Vec<&str> = e
                    .get("values")
                    .and_then(Value::as_array)
                    .map(|v| v.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                match e.get("operator").and_then(Value::as_str) {
                    Some("In") => label(k).is_some_and(|l| values.contains(&l)),
                    Some("NotIn") => label(k).is_none_or(|l| !values.contains(&l)),
                    Some("Exists") => label(k).is_some(),
                    Some("DoesNotExist") => label(k).is_none(),
                    _ => false,
                }
            })
        });
    eq && exprs
}

#[must_use]
pub fn isolating_policies(
    policies: &[Value],
    pods: &[Value],
    policy_type: &str,
    run: &str,
) -> Vec<String> {
    policies
        .iter()
        .filter(|p| {
            p.pointer(&format!(
                "/metadata/labels/{}",
                RUN_LABEL.replace('/', "~1")
            ))
            .and_then(Value::as_str)
                != Some(run)
        })
        .filter(|p| {
            let types: Vec<&str> = p
                .pointer("/spec/policyTypes")
                .and_then(Value::as_array)
                .map(|t| t.iter().filter_map(Value::as_str).collect())
                .unwrap_or_else(|| vec!["Ingress"]);
            types.contains(&policy_type)
        })
        .filter(|p| {
            let sel = p
                .pointer("/spec/podSelector")
                .cloned()
                .unwrap_or_else(|| json!({}));
            pods.iter().any(|pod| {
                selector_matches(
                    &sel,
                    pod.pointer("/metadata/labels").unwrap_or(&Value::Null),
                )
            })
        })
        .filter_map(|p| {
            p.pointer("/metadata/name")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

pub fn df_available(out: &str) -> Result<u64, String> {
    let mut lines = out.lines().filter(|l| !l.trim().is_empty());
    let header: Vec<&str> = lines
        .next()
        .ok_or("df printed nothing")?
        .split_whitespace()
        .collect();
    let col = header
        .iter()
        .position(|h| h.eq_ignore_ascii_case("available") || h.eq_ignore_ascii_case("avail"))
        .ok_or_else(|| format!("df header has no Available column: {header:?}"))?;
    let unit: u64 = if header
        .iter()
        .any(|h| h.starts_with("1024-blocks") || h.starts_with("1K-blocks"))
    {
        1024
    } else if header.iter().any(|h| h.starts_with("512-blocks")) {
        512
    } else {
        1024
    };
    let row: Vec<&str> = lines
        .next()
        .ok_or("df printed no filesystem row")?
        .split_whitespace()
        .collect();
    row.get(col)
        .and_then(|v| v.parse::<u64>().ok())
        .map(|v| v * unit)
        .ok_or_else(|| format!("df row has no number under Available: {row:?}"))
}

pub struct SplitMix(u64);

impl SplitMix {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }
}

#[must_use]
pub fn pick_pods(names: &[String], pick: &Pick, seed: u64) -> Vec<String> {
    let mut v: Vec<String> = names.to_vec();
    v.sort();
    let mut rng = SplitMix::new(seed);
    for i in (1..v.len()).rev() {
        let bound = u64::try_from(i + 1).unwrap_or(u64::MAX);
        let j = usize::try_from(rng.below(bound)).unwrap_or(0);
        v.swap(i, j);
    }
    let n = match pick {
        Pick::One => 1,
        Pick::All => v.len(),
        Pick::Count(n) => usize::try_from(*n).unwrap_or(usize::MAX),
    };
    v.truncate(n);
    v
}

#[must_use]
pub fn proc_state(stat: &str) -> Option<char> {
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|s| s.chars().next())
}

#[must_use]
pub fn pids(out: &str) -> Vec<u32> {
    let mut v: Vec<u32> = out
        .split_whitespace()
        .filter_map(|t| t.parse().ok())
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

#[must_use]
pub fn fis_template_input(t: &FisTemplate, role_arn: &str, run: &str, client_token: &str) -> Value {
    let pairs = |ps: &[Label]| labels(ps);
    let targets: Map<String, Value> = t
        .targets
        .iter()
        .map(|x| {
            let mut m = Map::new();
            m.insert("resourceType".into(), json!(x.resource_type));
            m.insert("selectionMode".into(), json!(x.selection_mode));
            if !x.resource_tags.is_empty() {
                m.insert("resourceTags".into(), pairs(&x.resource_tags));
            }
            if !x.resource_arns.is_empty() {
                m.insert("resourceArns".into(), json!(x.resource_arns));
            }
            (x.name.clone(), Value::Object(m))
        })
        .collect();
    let actions: Map<String, Value> = t
        .actions
        .iter()
        .map(|x| {
            let mut m = Map::new();
            m.insert("actionId".into(), json!(x.action_id));
            if !x.parameters.is_empty() {
                m.insert("parameters".into(), pairs(&x.parameters));
            }
            if !x.targets.is_empty() {
                m.insert("targets".into(), pairs(&x.targets));
            }
            (x.name.clone(), Value::Object(m))
        })
        .collect();
    json!({
        "clientToken": client_token,
        "description": t.description,
        "roleArn": role_arn,
        "stopConditions": [{"source": "none"}],
        "targets": targets,
        "actions": actions,
        "tags": {RUN_LABEL: run},
    })
}

#[must_use]
pub fn experiment_state(v: &Value) -> Option<(String, String)> {
    let e = v.get("experiment")?;
    let status = e
        .pointer("/state/status")
        .and_then(Value::as_str)?
        .to_string();
    let reason = e
        .pointer("/state/reason")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Some((status, reason))
}

#[must_use]
pub fn instance_id(node: &Value) -> Option<String> {
    let p = node.pointer("/spec/providerID").and_then(Value::as_str)?;
    p.rsplit('/')
        .next()
        .filter(|i| i.starts_with("i-"))
        .map(str::to_string)
}

#[must_use]
pub fn instance_states(v: &Value) -> Vec<(String, String)> {
    v.get("Reservations")
        .and_then(Value::as_array)
        .map(|rs| {
            rs.iter()
                .flat_map(|r| {
                    r.get("Instances")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                })
                .filter_map(|i| {
                    Some((
                        i.get("InstanceId")?.as_str()?.to_string(),
                        i.pointer("/State/Name")?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}
