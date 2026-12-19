use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::PathBuf;

use ensaio::visita::chaos;
use ensaio::visita::cli::prepare;
use ensaio::visita::command::{Evidence, Exec, Operator, Runner};
use ensaio::visita::config::{AwsAccess, FixtureClass, VisitaConfig};
use ensaio::visita::faults::{Direction, Pick};
use ensaio::visita::ledger::{self, LedgerChecker, VendavalChecker};
use ensaio::visita::schedule::{self, FaultScheduler, VendavalScheduler};
use ensaio::visita::{Action, OperatorEnvironment, Step, VisitaSpec, run};
use ensaio::{CertVerdict, Verdict, load_one};
use serde_json::{Value, json};

const KINDS: &[(&str, bool)] = &[
    ("Namespace", true),
    ("Node", true),
    ("NodePool", true),
    ("EC2NodeClass", true),
    ("CustomResourceDefinition", true),
    ("MutatingWebhookConfiguration", true),
    ("ValidatingWebhookConfiguration", true),
    ("ClusterRole", true),
    ("ClusterRoleBinding", true),
    ("Deployment", false),
    ("DaemonSet", false),
    ("Service", false),
    ("ServiceAccount", false),
    ("ConfigMap", false),
    ("Pod", false),
    ("NetworkPolicy", false),
    ("ResourceQuota", false),
    ("LimitRange", false),
    ("Lease", false),
    ("PodChaos", false),
    ("NetworkChaos", false),
    ("DNSChaos", false),
    ("IOChaos", false),
    ("TimeChaos", false),
    ("StressChaos", false),
];

fn plural(k: &str) -> String {
    let l = k.to_ascii_lowercase();
    if let Some(stem) = l.strip_suffix('y') {
        format!("{stem}ies")
    } else if l.ends_with('s') {
        l
    } else {
        format!("{l}s")
    }
}

fn kind_of(resource: &str) -> (&'static str, bool) {
    let seg = resource.split('.').next().unwrap().to_ascii_lowercase();
    KINDS
        .iter()
        .find(|(k, _)| k.to_ascii_lowercase() == seg || plural(k) == seg)
        .copied()
        .unwrap_or_else(|| panic!("fake lab: unknown resource {resource}"))
}

fn cluster_scoped(kind: &str) -> bool {
    KINDS.iter().any(|(k, cs)| *k == kind && *cs)
}

fn selects(o: &Value, sel: &str) -> bool {
    sel.split(',').all(|term| match term.split_once('=') {
        Some((k, v)) => o["metadata"]["labels"][k].as_str() == Some(v),
        None => o["metadata"]["labels"].get(term).is_some(),
    })
}

#[derive(Default)]
struct Lab {
    objects: RefCell<BTreeMap<(String, String, String), Value>>,
    calls: RefCell<Vec<Vec<String>>>,
    uids: Cell<u32>,
    nodes_stuck: Cell<bool>,
    chaos_blind: Cell<bool>,
    sticky: RefCell<Vec<String>>,
    helm_out: RefCell<String>,
    free: Cell<u64>,
    files: RefCell<BTreeMap<String, u64>>,
    procs: RefCell<BTreeMap<u32, (String, char)>>,
    ledger_out: RefCell<String>,
    fis: RefCell<BTreeMap<String, String>>,
    templates: RefCell<Vec<String>>,
    instances: RefCell<BTreeMap<String, String>>,
    inert: RefCell<Vec<&'static str>>,
}

fn ok(s: String) -> Exec {
    Exec {
        status: 0,
        stdout: s,
        stderr: String::new(),
    }
}

fn fail(code: i32, e: &str) -> Exec {
    Exec {
        status: code,
        stdout: String::new(),
        stderr: e.into(),
    }
}

impl Lab {
    fn put(&self, ns: &str, mut obj: Value) {
        let kind = obj["kind"].as_str().unwrap().to_string();
        let name = obj["metadata"]["name"].as_str().unwrap().to_string();
        let ns = if cluster_scoped(&kind) {
            String::new()
        } else {
            ns.to_string()
        };
        if obj["apiVersion"].is_null() {
            obj["apiVersion"] = json!("v1");
        }
        if obj["metadata"]["uid"].is_null() {
            self.uids.set(self.uids.get() + 1);
            obj["metadata"]["uid"] = json!(format!("uid-{}", self.uids.get()));
        }
        self.objects.borrow_mut().insert((ns, kind, name), obj);
    }

    fn get(&self, ns: &str, kind: &str, name: &str) -> Option<Value> {
        let ns = if cluster_scoped(kind) { "" } else { ns };
        self.objects
            .borrow()
            .get(&(ns.to_string(), kind.to_string(), name.to_string()))
            .cloned()
    }

    fn all(&self, kind: &str) -> Vec<Value> {
        self.objects
            .borrow()
            .iter()
            .filter(|((_, k, _), _)| k == kind)
            .map(|(_, o)| o.clone())
            .collect()
    }

    fn writes(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|a| {
                a.iter().any(|x| {
                    [
                        "create",
                        "delete",
                        "patch",
                        "annotate",
                        "stop-instances",
                        "start-experiment",
                    ]
                    .contains(&x.as_str())
                }) || (a.iter().any(|x| x == "exec")
                    && !a
                        .iter()
                        .any(|x| ["df", "pgrep", "cat", "probe", "verify"].contains(&x.as_str())))
            })
            .count()
    }

    fn tick(&self) {
        let pools = self.all("NodePool");
        let deployments = self.all("Deployment");
        for (key, o) in self.objects.borrow_mut().iter_mut() {
            match key.1.as_str() {
                "Deployment" => {
                    o["status"] = json!({"conditions": [{"type": "Available", "status": "True"}]});
                }
                "DaemonSet" => {
                    o["status"] = json!({"desiredNumberScheduled": 1, "numberReady": 1});
                }
                "NodePool" => {
                    o["status"] = json!({"conditions": [{"type": "Ready", "status": "True"}]});
                }
                k if k.ends_with("Chaos") && !self.chaos_blind.get() => {
                    o["status"] = json!({"conditions": [{"type": "AllInjected", "status": "True"}],
                        "experiment": {"containerRecords": [{"id": "lab/app-0", "phase": "Injected"}]}});
                }
                _ => {}
            }
        }
        for p in &pools {
            let name = p["metadata"]["name"].as_str().unwrap();
            let labels = &p["spec"]["template"]["metadata"]["labels"];
            let taint = &p["spec"]["template"]["spec"]["taints"][0]["key"];
            let wanted = deployments.iter().any(|d| {
                let pod = &d["spec"]["template"]["spec"];
                pod["nodeSelector"]
                    .as_object()
                    .is_some_and(|s| !s.is_empty() && s.iter().all(|(k, v)| &labels[k] == v))
                    && pod["tolerations"]
                        .as_array()
                        .is_some_and(|ts| ts.iter().any(|t| &t["key"] == taint))
            });
            let has = self
                .all("Node")
                .iter()
                .any(|n| n["metadata"]["labels"][chaos::NODEPOOL_LABEL] == name);
            if wanted && !has {
                let mut l = labels.clone();
                l[chaos::NODEPOOL_LABEL] = json!(name);
                self.put(
                    "",
                    json!({"kind": "Node", "metadata": {"name": format!("{name}-node-1"), "labels": l},
                           "spec": {"providerID": "aws:///zone-a/i-0123456789abcdef0"},
                           "status": {"conditions": [{"type": "Ready", "status": "True"}]}}),
                );
            }
        }
        if !self.nodes_stuck.get() {
            let live: Vec<String> = pools
                .iter()
                .map(|p| p["metadata"]["name"].as_str().unwrap().to_string())
                .collect();
            self.objects.borrow_mut().retain(|(_, k, _), o| {
                k != "Node"
                    || o["metadata"]["labels"][chaos::NODEPOOL_LABEL]
                        .as_str()
                        .is_none_or(|p| live.iter().any(|l| l == p))
            });
        }
    }

    fn exec(&self, pod: &str, argv: &[String]) -> Exec {
        let a: Vec<&str> = argv.iter().map(String::as_str).collect();
        match a.as_slice() {
            ["df", "-P", "-k", path] => ok(format!(
                "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vdb 10485760 1 {} 1% {path}\n",
                self.free.get() / 1024
            )),
            ["fallocate", "-l", n, file] => {
                let n: u64 = if self.inert.borrow().contains(&"fallocate") {
                    0
                } else {
                    n.parse().unwrap()
                };
                self.free.set(self.free.get() - n);
                self.files.borrow_mut().insert((*file).to_string(), n);
                ok(String::new())
            }
            ["rm", "-f", "--", file] => {
                if let Some(n) = self.files.borrow_mut().remove(*file) {
                    self.free.set(self.free.get() + n);
                }
                ok(String::new())
            }
            ["pgrep", "-x", name] => {
                let pids: Vec<String> = self
                    .procs
                    .borrow()
                    .iter()
                    .filter(|(_, (n, _))| n == name)
                    .map(|(p, _)| p.to_string())
                    .collect();
                if pids.is_empty() {
                    fail(1, "")
                } else {
                    ok(pids.join("\n"))
                }
            }
            ["kill", "-s", sig, pids @ ..] => {
                let mut procs = self.procs.borrow_mut();
                for p in pids {
                    let p: u32 = p.parse().unwrap();
                    match *sig {
                        "STOP" => procs.get_mut(&p).unwrap().1 = 'T',
                        "CONT" => procs.get_mut(&p).unwrap().1 = 'S',
                        _ => {
                            procs.remove(&p);
                        }
                    }
                }
                ok(String::new())
            }
            ["cat", stat] => {
                let pid: u32 = stat
                    .trim_start_matches("/proc/")
                    .trim_end_matches("/stat")
                    .parse()
                    .unwrap();
                match self.procs.borrow().get(&pid) {
                    Some((n, s)) => ok(format!("{pid} ({n}) {s} 1 1 1")),
                    None => fail(1, "No such file"),
                }
            }
            ["probe", ..] => {
                let cut = !self.inert.borrow().contains(&"cni")
                    && self.all("NetworkPolicy").iter().any(|p| {
                        p["metadata"]["name"]
                            .as_str()
                            .is_some_and(|n| n.starts_with("ensaio-partition"))
                    });
                if cut {
                    fail(1, "connection timed out")
                } else {
                    ok("open".into())
                }
            }
            ["verify", ..] => ok(self.ledger_out.borrow().clone()),
            other => panic!("fake lab: exec in {pod}: {other:?}"),
        }
    }

    fn aws(&self, a: &[String]) -> Exec {
        let i = a.iter().position(|x| x == "json").unwrap() + 1;
        let arg = |k: &str| {
            a.iter()
                .position(|x| x == k)
                .map(|p| a[p + 1].clone())
                .unwrap()
        };
        match (a[i].as_str(), a[i + 1].as_str()) {
            ("fis", "create-experiment-template") => {
                let id = format!("EXT{}", self.templates.borrow().len() + 1);
                self.templates.borrow_mut().push(id.clone());
                ok(json!({"experimentTemplate": {"id": id}}).to_string())
            }
            ("fis", "get-experiment-template") => {
                let id = arg("--id");
                if self.templates.borrow().contains(&id) {
                    ok(json!({"experimentTemplate": {"id": id}}).to_string())
                } else {
                    fail(254, "ResourceNotFoundException")
                }
            }
            ("fis", "delete-experiment-template") => {
                let id = arg("--id");
                self.templates.borrow_mut().retain(|t| t != &id);
                ok(json!({"experimentTemplate": {"id": id}}).to_string())
            }
            ("fis", "start-experiment") => {
                let id = format!("EXP{}", self.fis.borrow().len() + 1);
                self.fis.borrow_mut().insert(id.clone(), "running".into());
                ok(
                    json!({"experiment": {"id": id, "state": {"status": "initiating"}}})
                        .to_string(),
                )
            }
            ("fis", "get-experiment") => {
                let id = arg("--id");
                let s = self.fis.borrow().get(&id).cloned().unwrap();
                ok(
                    json!({"experiment": {"id": id, "state": {"status": s, "reason": ""}}})
                        .to_string(),
                )
            }
            ("fis", "stop-experiment") => {
                self.fis.borrow_mut().insert(arg("--id"), "stopped".into());
                ok("{}".into())
            }
            ("ec2", "stop-instances") => {
                let id = arg("--instance-ids");
                assert!(a.contains(&"--force".to_string()));
                if !self.inert.borrow().contains(&"ec2") {
                    self.instances.borrow_mut().insert(id, "stopping".into());
                }
                ok("{}".into())
            }
            ("ec2", "describe-instances") => {
                let id = arg("--instance-ids");
                let s = self
                    .instances
                    .borrow()
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| "running".into());
                ok(json!({"Reservations": [{"Instances": [{"InstanceId": id, "State": {"Name": s}}]}]}).to_string())
            }
            other => panic!("fake lab: aws {other:?}"),
        }
    }
}

impl Runner for Lab {
    fn run(&self, argv: &[String]) -> Exec {
        self.calls.borrow_mut().push(argv.to_vec());
        match argv[0].as_str() {
            "helm" => return ok(self.helm_out.borrow().clone()),
            "aws" => return self.aws(argv),
            _ => {}
        }
        self.tick();
        let notfound = |what: &str| {
            fail(
                1,
                &format!("Error from server (NotFound): \"{what}\" not found"),
            )
        };
        let ns = argv[4].clone();
        match argv[5].as_str() {
            "get" if argv[7] != "-o" => {
                let (kind, cs) = kind_of(&argv[6]);
                let ns = if cs { String::new() } else { ns };
                match self
                    .objects
                    .borrow()
                    .get(&(ns, kind.into(), argv[7].clone()))
                {
                    Some(o) => ok(o.to_string()),
                    None => notfound(&argv[7]),
                }
            }
            "get" => {
                let kinds: Vec<(&str, bool)> = argv[6].split(',').map(kind_of).collect();
                let sel = argv
                    .iter()
                    .position(|a| a == "-l")
                    .map(|i| argv[i + 1].clone());
                let items: Vec<Value> = self
                    .objects
                    .borrow()
                    .iter()
                    .filter(|((n, k, _), _)| {
                        kinds.iter().any(|(kk, cs)| kk == k && (*cs || *n == ns))
                    })
                    .filter(|(_, o)| sel.as_deref().is_none_or(|s| selects(o, s)))
                    .map(|(_, o)| o.clone())
                    .collect();
                ok(json!({"kind": "List", "items": items}).to_string())
            }
            "create" => {
                let list: Value =
                    serde_json::from_str(&std::fs::read_to_string(&argv[7]).unwrap()).unwrap();
                let mut made = Vec::new();
                for o in list["items"].as_array().unwrap() {
                    let kind = o["kind"].as_str().unwrap();
                    let name = o["metadata"]["name"].as_str().unwrap();
                    let at = o["metadata"]["namespace"]
                        .as_str()
                        .map_or(ns.clone(), str::to_string);
                    if self.get(&at, kind, name).is_some() {
                        return fail(
                            1,
                            &format!(
                                "Error from server (AlreadyExists): {kind} \"{name}\" already exists"
                            ),
                        );
                    }
                    self.put(&at, o.clone());
                    made.push(self.get(&at, kind, name).unwrap());
                }
                ok(json!({"kind": "List", "items": made}).to_string())
            }
            "delete" => {
                let (kind, cs) = kind_of(&argv[6]);
                if self.sticky.borrow().iter().any(|k| k == kind) {
                    return ok(String::new());
                }
                let key = (
                    if cs { String::new() } else { ns },
                    kind.to_string(),
                    argv[7].clone(),
                );
                let gone = self.objects.borrow_mut().remove(&key);
                if kind == "Namespace" {
                    self.objects
                        .borrow_mut()
                        .retain(|(n, _, _), _| n != &argv[7]);
                }
                match gone {
                    Some(_) => ok(String::new()),
                    None => notfound(&argv[7]),
                }
            }
            "exec" => {
                let pod = argv[6].clone();
                if self.get(&ns, "Pod", &pod).is_none() {
                    return notfound(&pod);
                }
                let dash = argv.iter().position(|a| a == "--").unwrap();
                self.exec(&pod, &argv[dash + 1..])
            }
            other => panic!("fake lab: verb {other}"),
        }
    }
}

fn pod(name: &str, labels: Value) -> Value {
    json!({"kind": "Pod", "metadata": {"name": name, "labels": labels},
           "spec": {"containers": [{"name": "app"}]},
           "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}]}})
}

fn seeded() -> Lab {
    let l = Lab::default();
    l.free.set(8 << 30);
    l.put(
        "",
        json!({"kind": "Namespace", "metadata": {"name": "lab"}}),
    );
    l.put(
        "",
        json!({"apiVersion": "karpenter.k8s.aws/v1", "kind": "EC2NodeClass", "metadata": {"name": "lab-class"}}),
    );
    l.put("lab", pod("app-0", json!({"app": "app"})));
    l.put("lab", pod("app-1", json!({"app": "app"})));
    l.put("lab", pod("app-2", json!({"app": "app"})));
    l.put("lab", pod("sink-0", json!({"app": "sink"})));
    l.put(
        "lab",
        json!({"kind": "ConfigMap", "metadata": {"name": "anchor"}, "data": {"k": "v"}}),
    );
    l.procs.borrow_mut().insert(1, ("pause".into(), 'S'));
    l.procs.borrow_mut().insert(42, ("worker".into(), 'S'));
    *l.helm_out.borrow_mut() = HELM_OUT.into();
    l
}

const HELM_OUT: &str = r"
apiVersion: apiextensions.k8s.io/v1
kind: CustomResourceDefinition
metadata:
  name: podchaos.chaos-mesh.org
---
apiVersion: v1
kind: ServiceAccount
metadata:
  name: chaos-controller-manager
  namespace: lab-chaos
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: chaos-controller-manager
  namespace: lab-chaos
spec:
  template:
    spec:
      containers: [{name: manager, image: example/manager}]
---
apiVersion: apps/v1
kind: DaemonSet
metadata:
  name: chaos-daemon
  namespace: lab-chaos
spec:
  template:
    spec:
      containers: [{name: daemon, image: example/daemon}]
---
apiVersion: admissionregistration.k8s.io/v1
kind: MutatingWebhookConfiguration
metadata:
  name: chaos-mesh-mutation
webhooks:
  - name: admission-webhook.chaos-mesh.org
    clientConfig: {service: {name: chaos-mesh-controller-manager, namespace: lab-chaos}}
";

const NATURAL: &str = r#":natural-state ((:context "lab-ctx" :namespace "lab" :kinds ("pods"))
                  (:context "lab-ctx" :namespace "default" :kinds ("nodepools.karpenter.sh") :selector "ensaio.pleme.io/run")
                  (:context "lab-ctx" :namespace "default" :kinds ("nodes") :selector "lab.example/pool")
                  (:context "lab-ctx" :namespace "default" :kinds ("namespaces") :selector "ensaio.pleme.io/run")
                  (:context "lab-ctx" :namespace "default" :kinds ("customresourcedefinitions") :selector "ensaio.pleme.io/run")
                  (:context "lab-ctx" :namespace "lab" :kinds ("networkpolicies")))"#;

const POOL: &str = r#"(:name "pool" :effect create :cleanup own-inverse
  :action (:carve-nodepool (:context "lab-ctx" :name "lab-isolated"
           :node-class (:group "karpenter.k8s.aws" :kind "EC2NodeClass" :name "lab-class")
           :taint-key "lab.example/isolated" :taint-value "true"
           :label-key "lab.example/pool" :label-value "lab-isolated"
           :arch ("arm64") :capacity-types ("on-demand") :instance-categories ("m" "c") :instance-sizes ("large")
           :cpu-limit "16" :memory-limit "64Gi" :ttl "4h"
           :warm-up (:namespace "lab" :image "example/pause:1") :timeout "30s")))"#;

const ENGINE: &str = r#"(:name "engine" :effect create :cleanup own-inverse :after ("pool")
  :action (:chaos-engine (:context "lab-ctx" :namespace "lab-chaos" :chart "chaos-mesh" :repo "https://charts.example" :version "2.7.2"
           :node-selector ((:key "lab.example/pool" :value "lab-isolated"))
           :tolerations ((:key "lab.example/isolated" :value "true"))
           :socket-path "/run/containerd/containerd.sock" :timeout "30s")))"#;

fn spec(fixtures: &str, steps: &str) -> VisitaSpec {
    load_one::<VisitaSpec>(&format!(
        r#"(defvisita :name "faults" :claim "c" {NATURAL} :fixtures ({fixtures}) :steps ({steps}))"#
    ))
    .unwrap()
}

fn spec_with(fixtures: &str, steps: &str, assertions: &str) -> VisitaSpec {
    load_one::<VisitaSpec>(&format!(
        r#"(defvisita :name "faults" :claim "c" {NATURAL} :fixtures ({fixtures}) :assertions ({assertions}) :steps ({steps}))"#
    ))
    .unwrap()
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "ensaio-fault-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn aws() -> BTreeMap<String, AwsAccess> {
    BTreeMap::from([(
        "lab-ctx".to_string(),
        AwsAccess {
            profile: Some("lab".into()),
            region: Some("region-1".into()),
        },
    )])
}

fn run_on(l: &Lab, s: &VisitaSpec, tag: &str) -> (ensaio::visita::VisitaReport, PathBuf) {
    s.validate(&["lab-ctx".into()]).unwrap();
    let dir = scratch(tag);
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(l, &ev, None))
        .with_run("fault-run")
        .with_aws(aws());
    (run(s, &env).unwrap(), dir)
}

fn certified(r: &ensaio::visita::VisitaReport) {
    assert_eq!(
        r.receipt.verdict,
        CertVerdict::Certified,
        "aborted={:?} undo={:?} restore={:#?} results={:#?}",
        r.aborted,
        r.undo_errors,
        r.restore,
        r.results
    );
}

fn refusal(s: &VisitaSpec) -> String {
    s.validate(&["lab-ctx".into()]).unwrap_err()
}

#[test]
fn nodepool_renders_taint_label_limits_requirements_and_no_consolidation() {
    let s = spec(POOL, "");
    let a = s.fixtures[0].action.as_ref().unwrap();
    let shape = chaos::NodepoolShape::of(a).unwrap();
    let p = chaos::nodepool_object(&shape, "run-1");
    assert_eq!(p["apiVersion"], "karpenter.sh/v1");
    assert_eq!(p["metadata"]["name"], "lab-isolated");
    let t = &p["spec"]["template"];
    assert_eq!(
        t["spec"]["taints"],
        json!([{"key": "lab.example/isolated", "value": "true", "effect": "NoSchedule"}])
    );
    assert_eq!(t["metadata"]["labels"]["lab.example/pool"], "lab-isolated");
    assert_eq!(t["spec"]["nodeClassRef"]["name"], "lab-class");
    assert_eq!(t["spec"]["expireAfter"], "4h");
    let reqs = t["spec"]["requirements"].as_array().unwrap();
    assert!(
        reqs.contains(&json!({"key": "kubernetes.io/arch", "operator": "In", "values": ["arm64"]}))
    );
    assert!(reqs.contains(&json!({"key": "karpenter.k8s.aws/instance-category", "operator": "In", "values": ["m", "c"]})));
    assert_eq!(p["spec"]["limits"], json!({"cpu": "16", "memory": "64Gi"}));
    assert_eq!(p["spec"]["disruption"]["budgets"], json!([{"nodes": "0"}]));
    assert_eq!(p["spec"]["disruption"]["consolidateAfter"], "Never");
}

#[test]
fn carve_nodepool_warms_a_node_and_proves_the_hardware_gone() {
    let l = seeded();
    let (r, dir) = run_on(&l, &spec(POOL, r#"(:place "pool")"#), "pool");
    certified(&r);
    let steps = std::fs::read_to_string(dir.join("steps.jsonl")).unwrap();
    assert!(
        steps.contains("\"ready-nodes\":[\"lab-isolated-node-1\"]"),
        "{steps}"
    );
    assert!(steps.contains("\"nodes-gone\":true"));
    assert!(l.all("NodePool").is_empty() && l.all("Node").is_empty());
    assert!(
        l.get("lab", "Deployment", "ensaio-warm-lab-isolated")
            .is_none()
    );
}

#[test]
fn nodes_that_outlive_their_nodepool_fail_the_undo_and_the_diff() {
    let l = seeded();
    l.nodes_stuck.set(true);
    let (r, _) = run_on(
        &l,
        &spec(&POOL.replace("30s", "1s"), r#"(:place "pool")"#),
        "pool-stuck",
    );
    assert_ne!(r.receipt.verdict, CertVerdict::Certified);
    assert!(
        r.undo_errors
            .iter()
            .any(|e| e.contains("outlived it") && e.contains("lab-isolated-node-1")),
        "{:?}",
        r.undo_errors
    );
    assert!(
        r.restore
            .extra
            .iter()
            .any(|e| e.contains("Node/lab-isolated-node-1")),
        "{:?}",
        r.restore
    );
}

#[test]
fn carve_nodepool_is_refused_without_a_natural_state_over_its_hardware_or_limits() {
    let s = load_one::<VisitaSpec>(&format!(
        r#"(defvisita :name "x" :claim "c" :natural-state ((:context "lab-ctx" :namespace "lab" :kinds ("pods"))) :fixtures ({POOL}) :steps ())"#
    ))
    .unwrap();
    assert!(refusal(&s).contains("must select nodepools and nodes labelled `lab.example/pool`"));
    let s = load_one::<VisitaSpec>(&format!(
        r#"(defvisita :name "x" :claim "c" :natural-state ((:context "lab-ctx" :namespace "default" :kinds ("nodepools.karpenter.sh")) (:context "lab-ctx" :namespace "default" :kinds ("nodes") :selector "other")) :fixtures ({POOL}) :steps ())"#
    ))
    .unwrap();
    assert!(refusal(&s).contains("must select nodepools and nodes labelled"));
    let s = spec(&POOL.replace(":cpu-limit \"16\"", ":cpu-limit \"\""), "");
    assert!(refusal(&s).contains("unbounded pool"));
    let s = spec(
        &POOL.replace("own-inverse", "(:transient (:reason \"x\"))"),
        "",
    );
    assert!(refusal(&s).contains("carve-nodepool must declare :cleanup own-inverse"));
}

#[test]
fn a_missing_node_class_refuses_the_run_before_anything_is_written() {
    let l = seeded();
    l.objects
        .borrow_mut()
        .retain(|(_, k, _), _| k != "EC2NodeClass");
    let s = spec(POOL, r#"(:place "pool")"#);
    let dir = scratch("noclass");
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&l, &ev, None)).with_run("fault-run");
    let e = run(&s, &env).unwrap_err();
    assert!(e.contains("node class"), "{e}");
    assert_eq!(l.writes(), 0);
}

#[test]
fn chaos_engine_installs_pinned_and_scoped_then_removes_every_object() {
    let l = seeded();
    let s = spec(
        &format!("{POOL} {ENGINE}"),
        r#"(:place "pool") (:place "engine")"#,
    );
    let (r, dir) = run_on(&l, &s, "engine");
    certified(&r);
    let values: Value = serde_json::from_slice(
        &std::fs::read(dir.join("engine-values-place-engine.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(values["controllerManager"]["enableFilterNamespace"], true);
    assert_eq!(
        values["chaosDaemon"]["socketPath"],
        "/run/containerd/containerd.sock"
    );
    assert_eq!(
        values["chaosDaemon"]["nodeSelector"]["lab.example/pool"],
        "lab-isolated"
    );
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest-place-engine.json")).unwrap())
            .unwrap();
    let items = manifest["items"].as_array().unwrap();
    assert_eq!(items[0]["kind"], "Namespace");
    let ds = items.iter().find(|o| o["kind"] == "DaemonSet").unwrap();
    assert_eq!(
        ds["spec"]["template"]["spec"]["nodeSelector"]["lab.example/pool"],
        "lab-isolated"
    );
    assert_eq!(
        ds["spec"]["template"]["spec"]["tolerations"][0]["key"],
        "lab.example/isolated"
    );
    assert!(
        items
            .iter()
            .all(|o| o["metadata"]["labels"]["ensaio.pleme.io/run"] == "fault-run")
    );
    assert!(l.all("CustomResourceDefinition").is_empty());
    assert!(l.all("MutatingWebhookConfiguration").is_empty());
    assert!(l.get("", "Namespace", "lab-chaos").is_none());
}

#[test]
fn an_existing_chaos_install_refuses_the_run_before_any_write() {
    let l = seeded();
    l.put(
        "",
        json!({"kind": "CustomResourceDefinition", "metadata": {"name": "networkchaos.chaos-mesh.org"}}),
    );
    let s = spec(
        &format!("{POOL} {ENGINE}"),
        r#"(:place "pool") (:place "engine")"#,
    );
    let dir = scratch("adopt");
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&l, &ev, None)).with_run("fault-run");
    let e = run(&s, &env).unwrap_err();
    assert!(
        e.contains("never adopts") && e.contains("networkchaos.chaos-mesh.org"),
        "{e}"
    );
    assert_eq!(l.writes(), 0);
}

#[test]
fn a_webhook_left_behind_is_a_hard_failure_of_the_undo() {
    let l = seeded();
    l.sticky
        .borrow_mut()
        .push("MutatingWebhookConfiguration".into());
    let s = spec(
        &format!("{POOL} {ENGINE}").replace("30s", "2s"),
        r#"(:place "pool") (:place "engine")"#,
    );
    let (r, _) = run_on(&l, &s, "webhook");
    assert_ne!(r.receipt.verdict, CertVerdict::Certified);
    assert!(
        r.undo_errors.iter().any(|e| e.contains("HARD FAILURE")
            && e.contains("MutatingWebhookConfiguration/chaos-mesh-mutation")),
        "{:?}",
        r.undo_errors
    );
}

#[test]
fn chaos_engine_is_refused_unpinned_unversioned_or_with_two_sources() {
    let s = spec(
        &format!("{POOL} {}", ENGINE.replace(":version \"2.7.2\"", "")),
        "",
    );
    assert!(refusal(&s).contains("pinned :version"));
    let s = spec(
        &format!("{POOL} {}", ENGINE.replace("lab-isolated\"))", "other\"))")),
        "",
    );
    assert!(refusal(&s).contains("must select the carved nodepool"));
    let s = spec(
        &format!(
            "{POOL} {}",
            ENGINE.replace(
                ":chart \"chaos-mesh\"",
                ":chart \"chaos-mesh\" :manifest \"x.yaml\""
            )
        ),
        "",
    );
    assert!(refusal(&s).contains("exactly one of :chart"));
}

const CHAOS_SCOPE: &str = r#":scope (:namespace "lab" :selector "app=app" :mode fixed :value "1")"#;

fn chaos_fixture(kind: &str, body: &str) -> String {
    format!(
        r#"(:name "{kind}" :effect create :cleanup own-inverse
  :action (:{kind} (:context "lab-ctx" {CHAOS_SCOPE} {body} :duration "30s" :timeout "5s")))"#
    )
}

fn chaos_cases() -> Vec<(&'static str, String)> {
    vec![
        ("pod-chaos", chaos_fixture("pod-chaos", ":action pod-kill")),
        (
            "network-chaos",
            chaos_fixture(
                "network-chaos",
                r#":fault (:partition (:direction both :target-selector "app=sink"))"#,
            ),
        ),
        (
            "io-chaos",
            chaos_fixture(
                "io-chaos",
                r#":volume-path "/data" :path "/data/**" :fault (:fault (:errno 5)) :methods ("fsync") :percent 50"#,
            ),
        ),
        (
            "time-chaos",
            chaos_fixture("time-chaos", r#":time-offset "-10m""#),
        ),
        (
            "stress-chaos",
            chaos_fixture(
                "stress-chaos",
                r#":cpu (:workers 2 :load 80) :memory (:workers 1 :size "256MB")"#,
            ),
        ),
    ]
}

#[test]
fn each_chaos_fixture_renders_its_custom_resource() {
    let all: String = chaos_cases()
        .into_iter()
        .map(|(_, f)| f)
        .collect::<Vec<_>>()
        .join(" ");
    let s = spec(&format!("{POOL} {ENGINE} {all}"), "");
    let r = |n: &str| {
        let f = s.fixtures.iter().find(|f| f.name == n).unwrap();
        chaos::chaos_object(&f.name, f.action.as_ref().unwrap(), "run-1").unwrap()
    };
    let p = r("pod-chaos");
    assert_eq!(
        (p["kind"].as_str(), p["spec"]["action"].as_str()),
        (Some("PodChaos"), Some("pod-kill"))
    );
    assert_eq!(
        p["spec"]["selector"],
        json!({"namespaces": ["lab"], "labelSelectors": {"app": "app"}})
    );
    assert_eq!(
        (p["spec"]["mode"].as_str(), p["spec"]["value"].as_str()),
        (Some("fixed"), Some("1"))
    );
    assert_eq!(p["metadata"]["name"], "ensaio-pod-chaos");
    let n = r("network-chaos");
    assert_eq!(n["spec"]["direction"], "both");
    assert_eq!(
        n["spec"]["target"]["selector"]["labelSelectors"]["app"],
        "sink"
    );
    let i = r("io-chaos");
    assert_eq!(
        (
            i["kind"].as_str(),
            i["spec"]["errno"].as_u64(),
            i["spec"]["methods"][0].as_str()
        ),
        (Some("IOChaos"), Some(5), Some("fsync"))
    );
    assert_eq!(r("time-chaos")["spec"]["timeOffset"], "-10m");
    let st = r("stress-chaos");
    assert_eq!(
        st["spec"]["stressors"],
        json!({"cpu": {"workers": 2, "load": 80}, "memory": {"workers": 1, "size": "256MB"}})
    );
    for (fault, kind, field) in [
        (r#"(:loss (:loss "25"))"#, "NetworkChaos", "loss"),
        (
            r#"(:delay (:latency "100ms" :jitter "10ms"))"#,
            "NetworkChaos",
            "delay",
        ),
        (
            r#"(:bandwidth (:rate "1mbps" :limit 100 :buffer 10000))"#,
            "NetworkChaos",
            "bandwidth",
        ),
        (
            r#"(:dns (:action error :patterns ("sink.lab.*")))"#,
            "DNSChaos",
            "patterns",
        ),
    ] {
        let f = chaos_fixture("network-chaos", &format!(":fault {fault}"));
        let s = spec(&format!("{POOL} {ENGINE} {f}"), "");
        let a = s.fixtures[2].action.as_ref().unwrap();
        let o = chaos::chaos_object("n", a, "run-1").unwrap();
        assert_eq!(o["kind"], kind, "{fault}");
        assert!(o["spec"].get(field).is_some(), "{fault}: {o}");
        s.validate(&["lab-ctx".into()]).unwrap();
    }
}

#[test]
fn each_chaos_fixture_is_injected_checked_and_deleted_by_uid() {
    for (name, f) in chaos_cases() {
        let l = seeded();
        let s = spec(
            &format!("{POOL} {ENGINE} {f}"),
            &format!(r#"(:place "pool") (:place "engine") (:place "{name}") (:undo "{name}")"#),
        );
        let (r, dir) = run_on(&l, &s, name);
        certified(&r);
        assert!(
            std::fs::read_to_string(dir.join("steps.jsonl"))
                .unwrap()
                .contains("\"injected-records\":1"),
            "{name}"
        );
        for k in [
            "PodChaos",
            "NetworkChaos",
            "IOChaos",
            "TimeChaos",
            "StressChaos",
        ] {
            assert!(l.all(k).is_empty(), "{name}: {k} left");
        }
    }
}

#[test]
fn a_chaos_that_never_injects_fails_its_placement_and_is_still_removed() {
    let l = seeded();
    l.chaos_blind.set(true);
    let (_, f) = &chaos_cases()[0];
    let s = spec(
        &format!("{POOL} {ENGINE} {}", f.replace("5s", "1s")),
        r#"(:place "pool") (:place "engine") (:place "pod-chaos")"#,
    );
    let (r, _) = run_on(&l, &s, "blind");
    assert!(
        r.aborted
            .as_deref()
            .unwrap()
            .contains("no injection record"),
        "{:?}",
        r.aborted
    );
    assert!(l.all("PodChaos").is_empty());
}

#[test]
fn a_chaos_fixture_without_an_engine_placed_first_is_refused() {
    let (_, f) = &chaos_cases()[0];
    assert!(refusal(&spec(f, "")).contains("needs a chaos-engine fixture"));
    let s = spec(
        &format!("{POOL} {} {f}", ENGINE.replace(":after (\"pool\")", "")),
        r#"(:place "pod-chaos") (:place "engine")"#,
    );
    assert!(refusal(&s).contains("must be placed before pod-chaos"));
    let bad = f.replace(":mode fixed :value \"1\"", ":mode fixed");
    assert!(refusal(&spec(&format!("{POOL} {ENGINE} {bad}"), "")).contains("needs a :value"));
}

const DELETE: &str = r#"(:name "kill" :effect mutate :cleanup (:transient (:reason "its controller replaces it"))
  :action (:delete-pod (:context "lab-ctx" :namespace "lab" :selector "app=app" :pick (:count 2) :seed 7 :grace-period 0 :force #t :timeout "2s")))"#;

#[test]
fn delete_pod_picks_by_seed_and_proves_the_pods_are_gone() {
    let names: Vec<String> = ["app-0", "app-1", "app-2"]
        .iter()
        .map(ToString::to_string)
        .collect();
    let a = chaos::pick_pods(&names, &Pick::Count(2), 7);
    assert_eq!(a, chaos::pick_pods(&names, &Pick::Count(2), 7));
    assert_ne!(
        chaos::pick_pods(&names, &Pick::All, 1),
        chaos::pick_pods(&names, &Pick::All, 2)
    );
    assert_eq!(chaos::pick_pods(&names, &Pick::All, 3).len(), 3);
    let l = seeded();
    let s = load_one::<VisitaSpec>(&format!(
        r#"(defvisita :name "d" :claim "c" :natural-state ((:context "lab-ctx" :namespace "lab" :kinds ("configmaps") :names ("anchor"))) :fixtures ({DELETE}) :steps ((:place "kill")))"#
    ))
    .unwrap();
    let (r, dir) = run_on(&l, &s, "delete");
    certified(&r);
    let calls = l.calls.borrow();
    let deletes: Vec<&Vec<String>> = calls
        .iter()
        .filter(|c| c.contains(&"delete".to_string()))
        .collect();
    assert_eq!(deletes.len(), 2);
    assert!(
        deletes
            .iter()
            .all(|c| c.contains(&"--grace-period=0".to_string())
                && c.contains(&"--force".to_string()))
    );
    let deleted: Vec<String> = deletes.iter().map(|c| c[7].clone()).collect();
    assert_eq!(deleted, a);
    assert!(
        std::fs::read_to_string(dir.join("steps.jsonl"))
            .unwrap()
            .contains("\"pods-now\"")
    );
}

#[test]
fn delete_pod_must_be_transient_and_may_not_ask_for_more_pods_than_exist() {
    let bad = DELETE.replace(
        "(:transient (:reason \"its controller replaces it\"))",
        "own-inverse",
    );
    assert!(refusal(&spec(&bad, "")).contains("delete-pod must declare :cleanup (:transient"));
    let l = seeded();
    let s = spec(
        &DELETE.replace("(:count 2)", "(:count 9)"),
        r#"(:place "kill")"#,
    );
    let (r, _) = run_on(&l, &s, "delete-many");
    assert!(r.aborted.as_deref().unwrap().contains("asks for 9 pods"));
    assert_eq!(l.writes(), 0);
}

const PARTITION: &str = r#"(:name "cut" :effect create :cleanup own-inverse
  :action (:partition (:context "lab-ctx" :namespace "lab" :selector "app=app" :peer-selector "app=sink"
           :direction to :deny-dns #t :probe (:container "app" :argv ("probe" "sink:80")) :timeout "2s")))"#;

#[test]
fn partition_admits_everything_but_the_peer_and_optionally_dns() {
    let (on_a, on_b) = chaos::partition_objects(
        &chaos::PartitionShape {
            namespace: "lab",
            selector: "app=app",
            peer_namespace: "lab",
            peer_selector: "app=sink,tier=x",
            direction: Direction::To,
            deny_dns: true,
        },
        "run-1",
    )
    .unwrap();
    assert_eq!(on_a.len(), 1);
    assert_eq!(on_b.len(), 1);
    let eg = &on_a[0]["spec"];
    assert_eq!(eg["policyTypes"], json!(["Egress"]));
    let peers = eg["egress"][0]["to"].as_array().unwrap();
    assert_eq!(peers.len(), 3 * 2);
    let admits = |ns: &str, labels: Value| {
        peers.iter().any(|p| {
            chaos::selector_matches(
                &p["namespaceSelector"],
                &json!({"kubernetes.io/metadata.name": ns}),
            ) && chaos::selector_matches(p.get("podSelector").unwrap_or(&json!({})), &labels)
        })
    };
    assert!(!admits("lab", json!({"app": "sink", "tier": "x"})));
    assert!(!admits("kube-system", json!({"k8s-app": "kube-dns"})));
    assert!(admits("lab", json!({"app": "other"})));
    assert!(admits("lab", json!({"app": "sink", "tier": "y"})));
    assert!(admits("elsewhere", json!({"app": "sink", "tier": "x"})));
    assert_eq!(
        on_b[0]["spec"]["ingress"][0]["from"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let (a, b) = chaos::partition_objects(
        &chaos::PartitionShape {
            namespace: "lab",
            selector: "app=app",
            peer_namespace: "lab",
            peer_selector: "app=sink",
            direction: Direction::Both,
            deny_dns: false,
        },
        "run-1",
    )
    .unwrap();
    assert_eq!((a.len(), b.len()), (2, 2));
}

#[test]
fn partition_proves_the_cut_with_the_probe_and_removes_its_policies() {
    let l = seeded();
    let (r, dir) = run_on(&l, &spec(PARTITION, r#"(:place "cut")"#), "cut");
    certified(&r);
    assert!(
        std::fs::read_to_string(dir.join("steps.jsonl"))
            .unwrap()
            .contains("\"probe-exit-after\":1")
    );
    assert!(l.all("NetworkPolicy").is_empty());
}

#[test]
fn partition_refuses_pods_another_policy_already_isolates() {
    let l = seeded();
    l.put(
        "lab",
        json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": {"name": "ensaio-fence-deny"},
               "spec": {"podSelector": {}, "policyTypes": ["Ingress", "Egress"]}}),
    );
    let (r, _) = run_on(&l, &spec(PARTITION, r#"(:place "cut")"#), "cut-fenced");
    let why = r.aborted.unwrap();
    assert!(
        why.contains("ensaio-fence-deny (Egress)") && why.contains("network-chaos"),
        "{why}"
    );
    assert_eq!(l.writes(), 0);
}

const FILL: &str = r#"(:name "fill" :effect create :cleanup own-inverse
  :action (:fill-disk (:context "lab-ctx" :namespace "lab" :pod "app-0" :container "app" :path "/data" :leave-free "64Mi")))"#;

#[test]
fn fill_disk_leaves_the_declared_bytes_free_and_gives_them_back() {
    assert_eq!(
        chaos::df_available(
            "Filesystem 1024-blocks Used Available Capacity Mounted on\noverlay 100 40 60 40% /\n"
        )
        .unwrap(),
        60 * 1024
    );
    let l = seeded();
    let (r, dir) = run_on(&l, &spec(FILL, r#"(:place "fill")"#), "fill");
    certified(&r);
    let steps = std::fs::read_to_string(dir.join("steps.jsonl")).unwrap();
    assert!(
        steps.contains(&format!("\"free-after\":{}", 64u64 << 20)),
        "{steps}"
    );
    assert_eq!(l.free.get(), 8 << 30);
    assert!(l.files.borrow().is_empty());
}

#[test]
fn fill_disk_refuses_a_volume_already_below_the_mark() {
    let l = seeded();
    l.free.set(1 << 20);
    let (r, _) = run_on(&l, &spec(FILL, r#"(:place "fill")"#), "fill-low");
    assert!(r.aborted.unwrap().contains("already at or below"));
    assert_eq!(l.writes(), 0);
    assert!(refusal(&spec(&FILL.replace("/data", "data"), "")).contains("not an absolute path"));
}

fn signal(sig: &str, cleanup: &str, extra: &str) -> String {
    format!(
        r#"(:name "sig" :effect mutate :cleanup {cleanup}
  :action (:signal (:context "lab-ctx" :namespace "lab" :pod "app-0" :container "app" :process "worker" :signal {sig} {extra})))"#
    )
}

#[test]
fn signal_stop_is_undone_by_cont_and_checked_in_proc() {
    let l = seeded();
    let s = spec(&signal("stop", "own-inverse", ""), r#"(:place "sig")"#);
    let (r, dir) = run_on(&l, &s, "stop");
    certified(&r);
    let steps = std::fs::read_to_string(dir.join("steps.jsonl")).unwrap();
    assert!(steps.contains("\"state\":\"T\""), "{steps}");
    assert!(steps.contains("\"continued\":[42]"));
    assert_eq!(l.procs.borrow()[&42].1, 'S');
}

#[test]
fn signal_refuses_pid_one_and_needs_the_right_cleanup() {
    let l = seeded();
    let s = spec(
        &signal("term", "(:transient (:reason \"restarts\"))", "").replace("worker", "pause"),
        r#"(:place "sig")"#,
    );
    let (r, _) = run_on(&l, &s, "pid1");
    assert!(r.aborted.unwrap().contains("PID 1"));
    assert_eq!(l.writes(), 0);
    assert!(
        refusal(&spec(
            &signal("stop", "(:transient (:reason \"x\"))", ""),
            ""
        ))
        .contains("signal STOP must declare :cleanup own-inverse")
    );
    assert!(
        refusal(&spec(&signal("kill", "own-inverse", ""), ""))
            .contains("signal KILL must declare :cleanup (:transient")
    );
    let s = spec(
        &signal("kill", "(:transient (:reason \"x\"))", ""),
        r#"(:place "sig")"#,
    );
    let (r, _) = run_on(&l, &s, "kill");
    certified(&r);
    assert!(!l.procs.borrow().contains_key(&42));
}

const FIS: &str = r#"(:name "fis" :effect mutate :cleanup own-inverse
  :action (:aws-fis (:context "lab-ctx" :role-arn "arn:aws:iam::000000000000:role/lab-fis"
           :template (:description "stop one lab instance"
                      :actions ((:name "stop" :action-id "aws:ec2:stop-instances" :targets ((:key "Instances" :value "lab"))))
                      :targets ((:name "lab" :resource-type "aws:ec2:instance" :selection-mode "COUNT(1)"
                                 :resource-tags ((:key "lab.example/pool" :value "lab-isolated")))))
           :timeout "5s")))"#;

#[test]
fn aws_fis_creates_starts_stops_and_deletes_its_own_template() {
    let l = seeded();
    let (r, _) = run_on(&l, &spec(FIS, r#"(:place "fis")"#), "fis");
    certified(&r);
    assert_eq!(l.fis.borrow()["EXP1"], "stopped");
    assert!(l.templates.borrow().is_empty());
    let calls = l.calls.borrow();
    let create = calls
        .iter()
        .find(|c| c.contains(&"create-experiment-template".to_string()))
        .unwrap();
    assert_eq!(
        &create[..6],
        [
            "aws",
            "--profile",
            "lab",
            "--region",
            "region-1",
            "--output"
        ]
    );
    let input: Value = serde_json::from_str(create.last().unwrap()).unwrap();
    assert_eq!(input["roleArn"], "arn:aws:iam::000000000000:role/lab-fis");
    assert_eq!(
        input["targets"]["lab"]["resourceTags"]["lab.example/pool"],
        "lab-isolated"
    );
    assert_eq!(input["stopConditions"], json!([{"source": "none"}]));
}

#[test]
fn aws_fixtures_need_target_credentials_never_spec_ones() {
    let cfg = registry();
    let s = spec(FIS, "").clone();
    let mut no_aws = cfg.clone();
    no_aws.targets.get_mut("lab").unwrap().aws = None;
    let e = prepare(s.clone(), &no_aws, &[], &["lab".into()], &[], 0)
        .err()
        .unwrap();
    assert!(e.contains("credentials come from the target config"), "{e}");
    assert!(prepare(s, &cfg, &[], &["lab".into()], &[], 0).is_ok());
    let l = seeded();
    let s = spec(FIS, r#"(:place "fis")"#);
    let dir = scratch("noaws");
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&l, &ev, None)).with_run("fault-run");
    assert!(run(&s, &env).unwrap_err().contains("never from the spec"));
}

#[test]
fn ec2_force_stop_stops_an_instance_of_the_carved_pool_only() {
    let stop = r#"(:name "stop" :effect mutate :cleanup (:transient (:reason "the pool replaces it"))
  :action (:ec2-force-stop (:context "lab-ctx" :nodepool "pool" :timeout "2s")))"#;
    let l = seeded();
    let (r, dir) = run_on(
        &l,
        &spec(
            &format!("{POOL} {stop}"),
            r#"(:place "pool") (:place "stop")"#,
        ),
        "ec2",
    );
    certified(&r);
    assert_eq!(l.instances.borrow()["i-0123456789abcdef0"], "stopping");
    assert!(
        std::fs::read_to_string(dir.join("steps.jsonl"))
            .unwrap()
            .contains("\"state\":\"stopping\"")
    );
    let bad = stop.replace(":nodepool \"pool\"", ":nodepool \"other\"");
    assert!(
        refusal(&spec(&format!("{POOL} {bad}"), ""))
            .contains("only carved hardware may be stopped")
    );
}

fn registry() -> VisitaConfig {
    let dir = scratch("cfg");
    let p = dir.join("visita.yaml");
    let allow: Vec<String> = FixtureClass::ALL.iter().map(|c| c.word()).collect();
    std::fs::write(
        &p,
        format!(
            "targets:\n  lab:\n    context: lab-ctx\n    tier: development\n    namespace: lab\n    aws:\n      profile: lab\n      region: region-1\n    carve:\n      allow: [{}]\n",
            allow.join(", ")
        ),
    )
    .unwrap();
    VisitaConfig::from_layers(&[shikumi::ProgressiveLayer::try_from_config_override(&p).unwrap()])
        .unwrap()
}

#[test]
fn every_new_class_is_tier_guarded() {
    let mut cfg = registry();
    let words = [
        "carve-nodepool",
        "chaos-engine",
        "pod-chaos",
        "network-chaos",
        "io-chaos",
        "time-chaos",
        "stress-chaos",
        "delete-pod",
        "partition",
        "fill-disk",
        "signal",
        "aws-fis",
        "ec2-force-stop",
    ];
    let all: Vec<String> = FixtureClass::ALL.iter().map(|c| c.word()).collect();
    for w in words {
        assert!(all.contains(&w.to_string()), "{w}");
    }
    cfg.targets
        .get_mut("lab")
        .unwrap()
        .carve
        .allow
        .retain(|c| c.word() != "pod-chaos");
    let (_, f) = &chaos_cases()[0];
    let e = prepare(
        spec(&format!("{POOL} {ENGINE} {f}"), ""),
        &cfg,
        &[],
        &["lab".into()],
        &[],
        0,
    )
    .err()
    .unwrap();
    assert!(e.contains("does not allow class `pod-chaos`"), "{e}");
}

fn sched(extra: &str) -> String {
    format!(
        r#"(:schedule (:seed 11 :duration "10m" :interval ("30s" "90s") :hold ("20s" "60s") :faults ("kill" "cut") :max-concurrent 1 {extra}))"#
    )
}

#[test]
fn a_schedule_expands_at_load_into_ordinary_steps_reproducibly() {
    let cfg = registry();
    let fixtures = format!("{DELETE} {PARTITION}");
    let a = prepare(
        spec(&fixtures, &sched("")),
        &cfg,
        &[],
        &["lab".into()],
        &[],
        0,
    )
    .unwrap()
    .spec;
    let b = prepare(
        spec(&fixtures, &sched("")),
        &cfg,
        &[],
        &["lab".into()],
        &[],
        0,
    )
    .unwrap()
    .spec;
    assert_eq!(a.steps, b.steps);
    assert!(a.steps.iter().all(|s| !matches!(s, Step::Schedule(_))));
    let places = a
        .steps
        .iter()
        .filter(|s| matches!(s, Step::Place(_)))
        .count();
    let undos = a
        .steps
        .iter()
        .filter(|s| matches!(s, Step::Undo(_)))
        .count();
    assert!(places >= 3, "{:?}", a.steps);
    assert_eq!(places, undos);
    let total: u128 = a
        .steps
        .iter()
        .filter_map(|s| match s {
            Step::Wait(d) => Some(humantime::parse_duration(d).unwrap().as_millis()),
            _ => None,
        })
        .sum();
    assert_eq!(total, 600_000);
    let c = prepare(
        spec(&fixtures, &sched("").replace(":seed 11", ":seed 12")),
        &cfg,
        &[],
        &["lab".into()],
        &[],
        0,
    )
    .unwrap()
    .spec;
    let moves = |s: &VisitaSpec| -> Vec<Step> {
        s.steps
            .iter()
            .filter(|x| !matches!(x, Step::Phase(_)))
            .cloned()
            .collect()
    };
    assert_ne!(moves(&a), moves(&c));
}

#[test]
fn a_bad_schedule_is_refused_at_load() {
    let cfg = registry();
    let fixtures = format!("{DELETE} {PARTITION}");
    for (bad, want) in [
        (
            sched("").replace("(\"30s\" \"90s\")", "(\"90s\" \"30s\")"),
            "min <= max",
        ),
        (
            sched("").replace("\"kill\" \"cut\"", "\"kill\" \"nope\""),
            "`nope` is no fixture",
        ),
        (
            sched("").replace(":max-concurrent 1", ":max-concurrent 0"),
            "places nothing",
        ),
    ] {
        let e = prepare(spec(&fixtures, &bad), &cfg, &[], &["lab".into()], &[], 0)
            .err()
            .unwrap();
        assert!(e.contains(want), "{e}");
    }
    assert!(refusal(&spec(&fixtures, &sched(""))).contains("not expanded"));
}

#[test]
fn the_vendaval_scheduler_never_overlaps_a_fault_and_respects_max_concurrent() {
    let faults: Vec<(String, vendaval::FaultSpec)> = ["a", "b", "c", "d"]
        .iter()
        .map(|n| {
            (
                (*n).to_string(),
                vendaval::FaultSpec::from_json(json!({"pod_pause": {"target": n}})).unwrap(),
            )
        })
        .collect();
    let input = schedule::ScheduleInput {
        seed: 5,
        duration: std::time::Duration::from_secs(1800),
        interval: (
            std::time::Duration::from_secs(5),
            std::time::Duration::from_secs(40),
        ),
        hold: (
            std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(300),
        ),
        faults,
        max_concurrent: 2,
    };
    let events = VendavalScheduler.events(&input).unwrap();
    assert_eq!(events, VendavalScheduler.events(&input).unwrap());
    let mut active: Vec<String> = Vec::new();
    let mut peak = 0;
    for e in &events {
        match e {
            schedule::Event::Start { fault, .. } => {
                assert!(!active.contains(fault), "{fault} started twice");
                active.push(fault.clone());
            }
            schedule::Event::Stop { fault, .. } => active.retain(|a| a != fault),
        }
        peak = peak.max(active.len());
    }
    assert_eq!(peak, 2);
    assert!(active.is_empty());
    assert!(events.windows(2).all(|w| w[0].at_ms() <= w[1].at_ms()));
    let names: std::collections::BTreeSet<&str> = events
        .iter()
        .map(|e| match e {
            schedule::Event::Start { fault, .. } | schedule::Event::Stop { fault, .. } => {
                fault.as_str()
            }
        })
        .collect();
    assert_eq!(names.len(), 4, "{names:?}");
}

#[test]
fn each_fixture_maps_to_a_vendaval_fault_named_by_the_fixture() {
    let s = spec(&format!("{DELETE} {PARTITION} {FILL}"), "");
    let kinds: Vec<(String, bool)> = s
        .fixtures
        .iter()
        .map(|f| {
            let spec = schedule::fault_spec(&f.name, f).unwrap();
            (spec.tag().to_string(), spec.duration_ms().is_some())
        })
        .collect();
    assert_eq!(
        kinds,
        [
            ("pod_kill".to_string(), false),
            ("network_partition".to_string(), true),
            ("disk_fill".to_string(), true)
        ]
    );
    let a = schedule::fault_spec("kill", &s.fixtures[0]).unwrap();
    let b = schedule::fault_spec("other", &s.fixtures[0]).unwrap();
    assert_ne!(a, b);
}

const LEDGER: &str = r#"(:id "ledger" :kind DeliveryLedger :target "sinks" :context "lab-ctx" :target-namespace "lab"
  :pod "sink-0" :container "app" :command ("verify" "--json") :planted-gap "1/0/7" :max-duplicates 1)"#;

fn keys(v: &[u64]) -> Vec<String> {
    v.iter().map(|n| format!("1/0/{n}")).collect()
}

fn ledger_out(acked: &[u64], sink: &[u64]) -> String {
    json!({"acked": keys(acked), "sinks": {"store": keys(sink), "index": keys(sink)}}).to_string()
}

fn judged(acked: &[u64], sink: &[u64], max_dup: u64) -> ledger::Judged {
    ledger::judge(
        &ledger::read(&ledger_out(acked, sink)).unwrap(),
        &VendavalChecker,
        ledger::parse_gap("1/0/7").unwrap(),
        max_dup,
    )
}

#[test]
fn the_vendaval_checker_finds_missing_duplicates_unexpected_and_gaps() {
    let acked: Vec<u64> = (1..=10).collect();
    let j = judged(&acked, &[1, 2, 2, 5, 6, 8, 9, 10, 99], 5);
    let r = &j.reports[0];
    assert_eq!((r.missing, r.duplicates, r.unexpected), (3, 1, 1));
    assert_eq!(r.missing_keys.len(), 2);
    assert!(
        matches!(&j.verdict, Verdict::Falsified { findings, .. } if findings.iter().any(|f| f.as_str().contains("never delivered: 1/0/3-4"))),
        "{:?}",
        j.verdict
    );
    let typed = json!({"acked": [{"producer": 1, "incarnation": 0, "sequence": 7, "streamSeq": 70}],
                       "sinks": {"s": [{"producer": 1, "incarnation": 0, "sequence": 8}]}});
    let l = ledger::read(&typed.to_string()).unwrap();
    assert_eq!(l.acked.len(), 1);
    assert!(ledger::read(r#"{"acked": ["x"], "sinks": {"s": []}}"#).is_err());
    assert!(ledger::parse_gap("1/0/3-9").is_ok());
    assert!(ledger::parse_gap("planted-0").is_err());
}

#[test]
fn delivery_ledger_holds_only_with_no_loss_and_a_seen_planted_gap() {
    let acked: Vec<u64> = (1..=9).collect();
    let mut ok_sink: Vec<u64> = acked.iter().copied().filter(|x| *x != 7).collect();
    ok_sink.push(3);
    let held = judged(&acked, &ok_sink, 1).verdict;
    assert!(matches!(held, Verdict::Held { .. }), "{held:?}");
    let lossy: Vec<u64> = ok_sink.iter().copied().filter(|x| *x != 4).collect();
    let v = judged(&acked, &lossy, 1).verdict;
    assert!(
        matches!(&v, Verdict::Falsified { findings, .. } if findings.iter().any(|f| f.as_str().contains("never delivered: 1/0/4"))),
        "{v:?}"
    );
    assert!(matches!(
        judged(&acked, &ok_sink, 0).verdict,
        Verdict::Falsified { .. }
    ));
    let blind = judged(&acked, &acked, 1).verdict;
    assert!(
        matches!(&blind, Verdict::Skipped { reason } if reason.contains("blind")),
        "{blind:?}"
    );
    let l = seeded();
    *l.ledger_out.borrow_mut() = ledger_out(&acked, &ok_sink);
    let s = spec_with("", r#"(:observe "ledger")"#, LEDGER);
    let (r, dir) = run_on(&l, &s, "ledger");
    certified(&r);
    assert!(dir.join("ledger-ledger.json").exists());
}

struct DeafChecker;

impl LedgerChecker for DeafChecker {
    fn check(
        &self,
        acks: &vendaval::ledger::AckLedger,
        sink: &str,
        _: vendaval::ledger::Deliveries,
    ) -> vendaval::ledger::SinkReport {
        let mut r = acks.check(sink, vendaval::ledger::Deliveries::new());
        r.missing = 1;
        r.missing_keys.retain(|k| k.first <= 7 && 7 <= k.last);
        r
    }
}

#[test]
fn a_checker_that_cannot_say_no_fails_its_positive_control() {
    let acked: Vec<u64> = (1..=9).collect();
    let ok_sink: Vec<u64> = acked.iter().copied().filter(|x| *x != 7).collect();
    let v = ledger::judge(
        &ledger::read(&ledger_out(&acked, &ok_sink)).unwrap(),
        &DeafChecker,
        ledger::parse_gap("1/0/7").unwrap(),
        0,
    )
    .verdict;
    assert!(
        matches!(&v, Verdict::Skipped { reason } if reason.contains("positive control")),
        "{v:?}"
    );
}

#[test]
fn delivery_ledger_without_a_positive_control_is_refused_at_load() {
    let s = spec_with(
        "",
        r#"(:observe "ledger")"#,
        &LEDGER.replace(":planted-gap \"1/0/7\"", ""),
    );
    assert!(refusal(&s).contains(":planted-gap (the positive control"));
}

#[test]
fn the_public_example_composes_every_layer_and_loads_through_the_guard() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../specs/lab-chaos-delivery.visita.lisp");
    let s = load_one::<VisitaSpec>(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let mut cfg = registry();
    cfg.targets.get_mut("lab").unwrap().context = "lab-ctx".into();
    let loaded = prepare(s, &cfg, &[], &["lab".into()], &[], 0).unwrap();
    let classes: Vec<FixtureClass> = loaded
        .spec
        .fixtures
        .iter()
        .map(|f| FixtureClass::of(f.action.as_ref().unwrap()))
        .collect();
    for c in [
        FixtureClass::CarveNamespace,
        FixtureClass::Fence,
        FixtureClass::CarveNodepool,
        FixtureClass::ChaosEngine,
        FixtureClass::ApplyManifest,
    ] {
        assert!(classes.contains(&c), "{c:?}");
    }
    assert!(
        loaded
            .spec
            .assertions
            .iter()
            .any(|a| a.kind == ensaio::AssertionKind::DeliveryLedger)
    );
    assert!(
        loaded
            .spec
            .steps
            .iter()
            .any(|s| matches!(s, Step::Wait(w) if w.ends_with("ms")))
    );
    assert!(matches!(
        loaded.spec.fixtures.iter().find_map(|f| f.action.as_ref().filter(|a| matches!(a, Action::CarveNamespace { .. }))),
        Some(Action::CarveNamespace { annotations, .. }) if annotations.iter().any(|a| a.key == chaos::INJECT_ANNOTATION)
    ));
}

#[test]
fn a_fault_that_did_not_take_effect_fails_its_placement() {
    let l = seeded();
    l.sticky.borrow_mut().push("Pod".into());
    let (r, _) = run_on(&l, &spec(DELETE, r#"(:place "kill")"#), "inert-delete");
    assert!(r.aborted.unwrap().contains("uid unchanged"));

    let l = seeded();
    l.inert.borrow_mut().push("cni");
    let (r, _) = run_on(&l, &spec(PARTITION, r#"(:place "cut")"#), "inert-cut");
    assert!(r.aborted.unwrap().contains("still connects"));
    assert!(l.all("NetworkPolicy").is_empty());

    let l = seeded();
    l.inert.borrow_mut().push("fallocate");
    let (r, _) = run_on(&l, &spec(FILL, r#"(:place "fill")"#), "inert-fill");
    assert!(r.aborted.unwrap().contains("did not take effect"));

    let stop = r#"(:name "stop" :effect mutate :cleanup (:transient (:reason "the pool replaces it"))
  :action (:ec2-force-stop (:context "lab-ctx" :nodepool "pool" :timeout "1s")))"#;
    let l = seeded();
    l.inert.borrow_mut().push("ec2");
    let (r, _) = run_on(
        &l,
        &spec(
            &format!("{POOL} {stop}"),
            r#"(:place "pool") (:place "stop")"#,
        ),
        "inert-ec2",
    );
    assert!(r.aborted.unwrap().contains("is running"));
    assert!(l.all("NodePool").is_empty());
}

#[test]
fn a_consolidating_load_pool_renders_underutilized_with_a_short_consolidate_after() {
    let s = spec(
        &POOL.replace(
            ":cpu-limit \"16\"",
            ":cpu-limit \"16\" :consolidation when-empty-or-underutilized",
        ),
        "",
    );
    s.validate(&["lab-ctx".into()]).unwrap();
    let a = s.fixtures[0].action.as_ref().unwrap();
    let p = chaos::nodepool_object(&chaos::NodepoolShape::of(a).unwrap(), "run-1");
    let d = &p["spec"]["disruption"];
    assert_eq!(d["consolidationPolicy"], "WhenEmptyOrUnderutilized");
    assert_eq!(d["consolidateAfter"], "1m");
    assert_eq!(
        d["budgets"],
        json!([{"nodes": "0", "reasons": ["Drifted"]}, {"nodes": "100%", "reasons": ["Empty", "Underutilized"]}])
    );
    assert!(ensaio::visita::extend::budget_closed(&p));
    let s = spec(
        &POOL.replace(
            ":cpu-limit \"16\"",
            ":cpu-limit \"16\" :consolidation when-empty-or-underutilized :consolidate-after \"30s\"",
        ),
        "",
    );
    let a = s.fixtures[0].action.as_ref().unwrap();
    let p = chaos::nodepool_object(&chaos::NodepoolShape::of(a).unwrap(), "run-1");
    assert_eq!(p["spec"]["disruption"]["consolidateAfter"], "30s");
    let s = spec(
        &POOL.replace(
            ":cpu-limit \"16\"",
            ":cpu-limit \"16\" :consolidate-after \"30s\"",
        ),
        "",
    );
    assert!(refusal(&s).contains(":consolidate-after needs :consolidation"));
}

#[test]
fn a_pool_cpu_limit_derives_from_parallelism_times_request_plus_one_node() {
    let sized = POOL.replace(
        ":cpu-limit \"16\"",
        ":sizing (:parallelism 6 :cpu-request \"7\" :node-cpu \"16\")",
    );
    let s = spec(&sized, "");
    s.validate(&["lab-ctx".into()]).unwrap();
    let a = s.fixtures[0].action.as_ref().unwrap();
    let p = chaos::nodepool_object(&chaos::NodepoolShape::of(a).unwrap(), "run-1");
    assert_eq!(p["spec"]["limits"]["cpu"], "58");
    let s = spec(
        &POOL.replace(
            ":cpu-limit \"16\"",
            ":sizing (:parallelism 3 :cpu-request \"3500m\" :node-cpu \"16\")",
        ),
        "",
    );
    let a = s.fixtures[0].action.as_ref().unwrap();
    let p = chaos::nodepool_object(&chaos::NodepoolShape::of(a).unwrap(), "run-1");
    assert_eq!(p["spec"]["limits"]["cpu"], "26500m");
    let both = POOL.replace(
        ":cpu-limit \"16\"",
        ":cpu-limit \"16\" :sizing (:parallelism 6 :cpu-request \"7\" :node-cpu \"16\")",
    );
    assert!(refusal(&spec(&both, "")).contains("both :cpu-limit and :sizing"));
    let zero = POOL.replace(
        ":cpu-limit \"16\"",
        ":sizing (:parallelism 0 :cpu-request \"7\" :node-cpu \"16\")",
    );
    assert!(refusal(&spec(&zero, "")).contains(":parallelism must be at least 1"));
}

#[test]
fn a_frozen_pool_budget_is_closed_and_an_open_drift_budget_is_not() {
    let closed = json!({"spec": {"disruption": {"budgets": [{"nodes": "0"}]}}});
    let open = json!({"spec": {"disruption": {"budgets": [{"nodes": "10%"}]}}});
    let empty_only =
        json!({"spec": {"disruption": {"budgets": [{"nodes": "0", "reasons": ["Empty"]}]}}});
    assert!(ensaio::visita::extend::budget_closed(&closed));
    assert!(!ensaio::visita::extend::budget_closed(&open));
    assert!(!ensaio::visita::extend::budget_closed(&empty_only));
}
