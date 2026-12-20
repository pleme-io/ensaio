use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use ensaio::visita::cli::prepare;
use ensaio::visita::command::{Evidence, Exec, Operator, Runner};
use ensaio::visita::config::{FixtureClass, VisitaConfig};
use ensaio::visita::extend::{self, Ask, ExtendError, Refusal};
use ensaio::visita::lease::{self, LeaseRequest, RunPlan};
use ensaio::visita::tier::TierRefusal;
use ensaio::visita::{OperatorEnvironment, Selection, VisitaSpec, run, snapshot};
use ensaio::{CertVerdict, load_one};
use serde_json::{Value, json};

#[derive(Default)]
struct Cluster {
    objects: RefCell<BTreeMap<(String, String, String), Value>>,
    calls: RefCell<Vec<Vec<String>>>,
    uids: RefCell<u32>,
    deletes_ignored: RefCell<bool>,
}

fn kind_of(resource: &str) -> (&'static str, bool) {
    match resource {
        "leases.coordination.k8s.io" | "lease.v1.coordination.k8s.io" | "lease" => ("Lease", false),
        "namespace" | "namespaces" => ("Namespace", true),
        "node" | "nodes" => ("Node", true),
        "resourcequota" => ("ResourceQuota", false),
        "limitrange" => ("LimitRange", false),
        "networkpolicy.v1.networking.k8s.io" | "networkpolicies" => ("NetworkPolicy", false),
        "endpoints" => ("Endpoints", false),
        "service" => ("Service", false),
        "applications.argoproj.io" => ("Application", false),
        "applicationsets.argoproj.io" => ("ApplicationSet", false),
        "configmap" | "configmaps" => ("ConfigMap", false),
        "serviceaccount" => ("ServiceAccount", false),
        "cronjob.v1.batch" => ("CronJob", false),
        "clusterrole.v1.rbac.authorization.k8s.io" => ("ClusterRole", true),
        "clusterrolebinding.v1.rbac.authorization.k8s.io" => ("ClusterRoleBinding", true),
        "nodepool.v1.karpenter.sh" | "nodepools.karpenter.sh" => ("NodePool", true),
        "nodeclaims.karpenter.sh" => ("NodeClaim", true),
        other => panic!("fake cluster: unknown resource {other}"),
    }
}

fn cluster_scoped(kind: &str) -> bool {
    matches!(
        kind,
        "Namespace" | "Node" | "NodePool" | "NodeClaim" | "ClusterRole" | "ClusterRoleBinding"
    )
}

fn merge(target: &mut Value, patch: &Value) {
    if let Value::Object(p) = patch {
        if !target.is_object() {
            *target = json!({});
        }
        let t = target.as_object_mut().unwrap();
        for (k, v) in p {
            if v.is_null() {
                t.remove(k);
            } else {
                merge(t.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
    } else {
        *target = patch.clone();
    }
}

fn selects(o: &Value, sel: &str) -> bool {
    sel.split(',').all(|term| match term.split_once('=') {
        Some((k, v)) => o["metadata"]["labels"][k].as_str() == Some(v),
        None => o["metadata"]["labels"].get(term).is_some(),
    })
}

impl Cluster {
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
            *self.uids.borrow_mut() += 1;
            obj["metadata"]["uid"] = json!(format!("uid-{}", self.uids.borrow()));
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

    fn count(&self, kind: &str) -> usize {
        self.objects
            .borrow()
            .keys()
            .filter(|(_, k, _)| k == kind)
            .count()
    }

    fn writes(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|a| {
                a.iter()
                    .any(|x| ["create", "delete", "patch", "annotate"].contains(&x.as_str()))
            })
            .count()
    }
}

impl Runner for Cluster {
    fn run(&self, argv: &[String]) -> Exec {
        self.calls.borrow_mut().push(argv.to_vec());
        let ok = |s: String| Exec {
            status: 0,
            stdout: s,
            stderr: String::new(),
        };
        let notfound = |what: &str| Exec {
            status: 1,
            stdout: String::new(),
            stderr: format!("Error from server (NotFound): \"{what}\" not found"),
        };
        assert_eq!(argv[1], "--context");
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
                        return Exec {
                            status: 1,
                            stdout: String::new(),
                            stderr: format!(
                                "Error from server (AlreadyExists): {kind} \"{name}\" already exists"
                            ),
                        };
                    }
                    self.put(&at, o.clone());
                    made.push(self.get(&at, kind, name).unwrap());
                }
                ok(json!({"kind": "List", "items": made}).to_string())
            }
            "delete" => {
                if *self.deletes_ignored.borrow() {
                    return ok(String::new());
                }
                let (kind, cs) = kind_of(&argv[6]);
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
            "patch" => {
                assert_eq!(argv[8..11], ["--type", "merge", "-p"]);
                let (kind, cs) = kind_of(&argv[6]);
                let key = (
                    if cs { String::new() } else { ns },
                    kind.to_string(),
                    argv[7].clone(),
                );
                let patch: Value = serde_json::from_str(&argv[11]).unwrap();
                let mut objs = self.objects.borrow_mut();
                match objs.get_mut(&key) {
                    Some(o) => {
                        merge(o, &patch);
                        ok(String::new())
                    }
                    None => notfound(&argv[7]),
                }
            }
            "annotate" => {
                let (kind, _) = kind_of(&argv[7]);
                let mut objs = self.objects.borrow_mut();
                let o = objs.get_mut(&(ns, kind.into(), argv[8].clone())).unwrap();
                let kv = &argv[9];
                if let Some(k) = kv.strip_suffix('-') {
                    if let Some(a) = o["metadata"]["annotations"].as_object_mut() {
                        a.remove(k);
                    }
                } else {
                    let (k, v) = kv.split_once('=').unwrap();
                    merge(&mut o["metadata"], &json!({"annotations": {k: v}}));
                }
                ok(String::new())
            }
            other => panic!("fake cluster: verb {other}"),
        }
    }
}

fn seeded() -> Cluster {
    let c = Cluster::default();
    c.put(
        "",
        json!({"kind": "Namespace", "metadata": {"name": "lab"}}),
    );
    c.put(
        "lab",
        json!({"kind": "ConfigMap", "metadata": {"name": "anchor"}, "data": {"k": "v"}}),
    );
    c.put(
        "default",
        json!({"kind": "Endpoints", "metadata": {"name": "kubernetes"},
               "subsets": [{"addresses": [{"ip": "10.0.0.1"}], "ports": [{"port": 6443}]}]}),
    );
    c.put(
        "web",
        json!({"kind": "Service", "metadata": {"name": "api", "namespace": "web"},
               "spec": {"selector": {"app": "api"}, "ports": [{"port": 80, "targetPort": 8080, "protocol": "TCP"}]}}),
    );
    c.put(
        "",
        json!({"kind": "Node", "metadata": {"name": "node-b", "labels": {"pool": "lab"}},
               "spec": {"taints": [{"key": "other", "effect": "NoSchedule"}]}}),
    );
    c.put("", json!({"kind": "Node", "metadata": {"name": "node-a", "labels": {"pool": "lab"}}, "spec": {}}));
    c.put(
        "argocd",
        json!({"kind": "Application", "metadata": {"name": "plain"},
               "spec": {"syncPolicy": {"automated": {"prune": true, "selfHeal": true}, "syncOptions": ["CreateNamespace=true"]}}}),
    );
    c.put(
        "argocd",
        json!({"kind": "Application", "metadata": {"name": "owned",
               "ownerReferences": [{"kind": "ApplicationSet", "name": "fleet"}]},
               "spec": {"syncPolicy": {"automated": {}}}}),
    );
    c.put(
        "argocd",
        json!({"kind": "ApplicationSet", "metadata": {"name": "fleet"}, "spec": {}}),
    );
    c
}

const NATURAL: &str = r#":natural-state ((:context "lab-ctx" :namespace "lab" :kinds ("configmaps") :names ("anchor"))
                  (:context "lab-ctx" :namespace "default" :kinds ("namespaces") :selector "ensaio.pleme.io/run")
                  (:context "lab-ctx" :namespace "lab" :kinds ("networkpolicies"))
                  (:context "lab-ctx" :namespace "default" :kinds ("nodes"))
                  (:context "lab-ctx" :namespace "argocd" :kinds ("applications.argoproj.io"))
                  (:context "lab-ctx" :namespace "carved" :kinds ("resourcequota" "limitrange")))"#;

fn spec(fixtures: &str, steps: &str) -> VisitaSpec {
    load_one::<VisitaSpec>(&format!(
        r#"(defvisita :name "carve" :claim "c" {NATURAL} :fixtures ({fixtures}) :steps ({steps}))"#
    ))
    .unwrap()
}

const CARVE_NS: &str = r#"(:name "ns" :effect create :cleanup own-inverse
  :action (:carve-namespace (:context "lab-ctx" :name "carved"
           :quota ((:name "pods" :value "10"))
           :limit-default ((:name "cpu" :value "500m"))
           :limit-default-request ((:name "cpu" :value "100m")) :timeout "5s")))"#;

const FENCE: &str = r#"(:name "fence" :effect create :cleanup own-inverse
  :action (:fence (:context "lab-ctx" :namespace "lab"
           :egress (dns api-server (:service (:namespace "web" :name "api")))
           :ingress ((:namespace "web")) :timeout "5s")))"#;

const NODE: &str = r#"(:name "node" :effect mutate :cleanup own-inverse
  :action (:carve-node (:context "lab-ctx" :selector "pool=lab"
           :taint-key "ensaio.pleme.io/carved" :taint-value "lab" :label-key "ensaio.pleme.io/carved" :label-value "lab")))"#;

fn pause(app: &str) -> String {
    format!(
        r#"(:name "pause" :effect mutate :cleanup own-inverse
  :action (:argocd-pause (:context "lab-ctx" :namespace "argocd" :application "{app}")))"#
    )
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "ensaio-carve-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run_on(c: &Cluster, s: &VisitaSpec, tag: &str) -> ensaio::visita::VisitaReport {
    let dir = scratch(tag);
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(c, &ev, None)).with_run("carve-run");
    let r = run(s, &env).unwrap();
    s.validate(&["lab-ctx".into()]).unwrap();
    r
}

#[test]
fn carve_namespace_creates_a_labelled_quota_bound_namespace_and_takes_it_back() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    s.validate(&["lab-ctx".into()]).unwrap();
    let dir = scratch("ns");
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None)).with_run("carve-run");
    let r = run(&s, &env).unwrap();
    assert_eq!(
        r.receipt.verdict,
        CertVerdict::Certified,
        "{:#?}",
        r.restore
    );
    let created = std::fs::read_to_string(dir.join("steps.jsonl")).unwrap();
    assert!(
        created.contains("\"kind\":\"ResourceQuota\"")
            && created.contains("\"kind\":\"LimitRange\"")
    );
    assert!(c.get("", "Namespace", "carved").is_none());
    assert_eq!(c.count("ResourceQuota"), 0);
}

#[test]
fn carve_namespace_is_refused_before_any_write_when_the_namespace_exists() {
    let c = seeded();
    c.put(
        "",
        json!({"kind": "Namespace", "metadata": {"name": "carved"}}),
    );
    let r = run_on(&c, &spec(CARVE_NS, r#"(:place "ns")"#), "ns-exists");
    assert!(
        r.aborted.as_deref().unwrap().contains("already exist"),
        "{:?}",
        r.aborted
    );
    assert_eq!(c.writes(), 0);
    assert!(c.get("", "Namespace", "carved").is_some());
}

#[test]
fn negative_control_a_namespace_left_behind_is_caught_by_the_diff() {
    let c = seeded();
    *c.deletes_ignored.borrow_mut() = true;
    let r = run_on(&c, &spec(CARVE_NS, r#"(:place "ns")"#), "ns-left");
    assert_ne!(r.receipt.verdict, CertVerdict::Certified);
    assert!(
        r.restore
            .extra
            .iter()
            .any(|e| e.contains("Namespace/carved")),
        "{:?}",
        r.restore.extra
    );
}

#[test]
fn fence_renders_default_deny_plus_declared_peers_and_removes_them() {
    let c = seeded();
    let s = spec(FENCE, r#"(:place "fence")"#);
    let dir = scratch("fence");
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None)).with_run("carve-run");
    let fixture = &s.fixtures[0];
    ensaio::EnsaioEnvironment::place_fixture(&env, fixture).unwrap();
    let deny = c.get("lab", "NetworkPolicy", "ensaio-fence-deny").unwrap();
    assert_eq!(deny["spec"]["policyTypes"], json!(["Ingress", "Egress"]));
    let egress = c
        .get("lab", "NetworkPolicy", "ensaio-fence-egress")
        .unwrap();
    let rules = egress["spec"]["egress"].as_array().unwrap();
    assert_eq!(rules.len(), 3);
    assert_eq!(rules[1]["to"][0]["ipBlock"]["cidr"], "10.0.0.1/32");
    assert_eq!(rules[1]["ports"][0]["port"], 6443);
    assert_eq!(
        rules[2]["to"][0]["podSelector"]["matchLabels"]["app"],
        "api"
    );
    assert_eq!(rules[2]["ports"][0]["port"], 8080);
    let ingress = c
        .get("lab", "NetworkPolicy", "ensaio-fence-ingress")
        .unwrap();
    assert_eq!(
        ingress["spec"]["ingress"][0]["from"][0]["namespaceSelector"]["matchLabels"]["kubernetes.io/metadata.name"],
        "web"
    );
    ensaio::EnsaioEnvironment::clean_fixture(&env, fixture).unwrap();
    assert_eq!(c.count("NetworkPolicy"), 0);
    let r = run_on(&c, &s, "fence-run");
    assert_eq!(
        r.receipt.verdict,
        CertVerdict::Certified,
        "{:#?}",
        r.restore
    );
}

#[test]
fn fence_refuses_a_service_without_a_selector_before_any_write() {
    let c = seeded();
    c.put(
        "web",
        json!({"kind": "Service", "metadata": {"name": "api", "namespace": "web"}, "spec": {}}),
    );
    let r = run_on(&c, &spec(FENCE, r#"(:place "fence")"#), "fence-nosel");
    assert!(r.aborted.as_deref().unwrap().contains("no pod selector"));
    assert_eq!(c.writes(), 0);
}

#[test]
fn carve_node_adds_exactly_one_noschedule_taint_and_label_and_removes_only_those() {
    let c = seeded();
    let s = spec(NODE, r#"(:place "node")"#);
    let dir = scratch("node");
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None));
    let f = &s.fixtures[0];
    ensaio::EnsaioEnvironment::place_fixture(&env, f).unwrap();
    let a = c.get("", "Node", "node-a").unwrap();
    assert_eq!(
        a["spec"]["taints"],
        json!([{"key": "ensaio.pleme.io/carved", "value": "lab", "effect": "NoSchedule"}])
    );
    assert_eq!(a["metadata"]["labels"]["ensaio.pleme.io/carved"], "lab");
    assert!(
        c.get("", "Node", "node-b").unwrap()["metadata"]["labels"]
            .get("ensaio.pleme.io/carved")
            .is_none()
    );
    assert!(
        !c.calls
            .borrow()
            .iter()
            .any(|a| a.iter().any(|x| x == "cordon" || x == "drain"))
    );
    ensaio::EnsaioEnvironment::clean_fixture(&env, f).unwrap();
    let a = c.get("", "Node", "node-a").unwrap();
    assert!(a["spec"].get("taints").is_none());
    assert_eq!(a["metadata"]["labels"], json!({"pool": "lab"}));
    let r = run_on(&c, &s, "node-run");
    assert_eq!(
        r.receipt.verdict,
        CertVerdict::Certified,
        "{:#?}",
        r.restore
    );
}

#[test]
fn carve_node_keeps_taints_it_did_not_add() {
    let c = seeded();
    let n = c.get("", "Node", "node-a").unwrap();
    let mut n = n;
    n["spec"]["taints"] = json!([{"key": "keep", "effect": "NoExecute"}]);
    c.put("", n);
    let r = run_on(&c, &spec(NODE, r#"(:place "node")"#), "node-keep");
    assert_eq!(
        r.receipt.verdict,
        CertVerdict::Certified,
        "{:#?}",
        r.restore
    );
    assert_eq!(
        c.get("", "Node", "node-a").unwrap()["spec"]["taints"],
        json!([{"key": "keep", "effect": "NoExecute"}])
    );
}

#[test]
fn carve_node_refuses_a_node_already_carrying_the_key() {
    let c = seeded();
    let mut n = c.get("", "Node", "node-a").unwrap();
    n["metadata"]["labels"]["ensaio.pleme.io/carved"] = json!("someone");
    c.put("", n);
    let r = run_on(&c, &spec(NODE, r#"(:place "node")"#), "node-held");
    assert!(
        r.aborted
            .as_deref()
            .unwrap()
            .contains("already carries the label")
    );
    assert_eq!(c.writes(), 0);
}

#[test]
fn argocd_pause_removes_automated_and_restores_the_sync_policy_exactly() {
    let c = seeded();
    let s = spec(&pause("plain"), r#"(:place "pause")"#);
    let dir = scratch("pause");
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None));
    let f = &s.fixtures[0];
    let before = c.get("argocd", "Application", "plain").unwrap();
    ensaio::EnsaioEnvironment::place_fixture(&env, f).unwrap();
    let paused = c.get("argocd", "Application", "plain").unwrap();
    assert!(paused["spec"]["syncPolicy"].get("automated").is_none());
    assert_eq!(
        paused["spec"]["syncPolicy"]["syncOptions"],
        json!(["CreateNamespace=true"])
    );
    let mut drifted = paused;
    drifted["spec"]["syncPolicy"]["retry"] = json!({"limit": 2});
    c.put("argocd", drifted);
    ensaio::EnsaioEnvironment::clean_fixture(&env, f).unwrap();
    assert_eq!(
        c.get("argocd", "Application", "plain").unwrap()["spec"],
        before["spec"]
    );
    let r = run_on(&c, &s, "pause-run");
    assert_eq!(
        r.receipt.verdict,
        CertVerdict::Certified,
        "{:#?}",
        r.restore
    );
}

#[test]
fn argocd_pause_refuses_an_applicationset_app_whose_set_drops_the_annotation() {
    let c = seeded();
    let r = run_on(
        &c,
        &spec(&pause("owned"), r#"(:place "pause")"#),
        "pause-owned",
    );
    let why = r.aborted.unwrap();
    assert!(
        why.contains("ApplicationSet `fleet`") && why.contains("preservedFields"),
        "{why}"
    );
    assert_eq!(c.writes(), 0);
}

#[test]
fn argocd_pause_uses_skip_reconcile_when_the_set_preserves_it() {
    let c = seeded();
    c.put(
        "argocd",
        json!({"kind": "ApplicationSet", "metadata": {"name": "fleet"},
               "spec": {"preservedFields": {"annotations": ["argocd.argoproj.io/skip-reconcile"]}}}),
    );
    let s = spec(&pause("owned"), r#"(:place "pause")"#);
    let dir = scratch("pause-skip");
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None));
    let f = &s.fixtures[0];
    ensaio::EnsaioEnvironment::place_fixture(&env, f).unwrap();
    let app = c.get("argocd", "Application", "owned").unwrap();
    assert_eq!(
        app["metadata"]["annotations"]["argocd.argoproj.io/skip-reconcile"],
        "true"
    );
    assert_eq!(app["spec"]["syncPolicy"], json!({"automated": {}}));
    ensaio::EnsaioEnvironment::clean_fixture(&env, f).unwrap();
    let app = c.get("argocd", "Application", "owned").unwrap();
    assert!(
        app["metadata"]["annotations"]
            .get("argocd.argoproj.io/skip-reconcile")
            .is_none()
    );
}

#[test]
fn carve_fixtures_must_declare_their_own_inverse() {
    for (f, word) in [
        (
            NODE.replace("own-inverse", "restore-from-snapshot"),
            "carve-node",
        ),
        (
            CARVE_NS.replace("own-inverse", "(:transient (:reason \"x\"))"),
            "carve-namespace",
        ),
        (
            pause("plain").replace("own-inverse", "(:retained (:reason \"x\"))"),
            "argocd-pause",
        ),
    ] {
        let err = spec(&f, r#"(:place "x")"#)
            .validate(&["lab-ctx".into()])
            .unwrap_err();
        assert!(
            err.contains(&format!("{word} must declare :cleanup own-inverse")),
            "{err}"
        );
    }
    let bad = FENCE.replace(":ingress ((:namespace \"web\"))", ":ingress (api-server)");
    assert!(
        spec(&bad, "")
            .validate(&["lab-ctx".into()])
            .unwrap_err()
            .contains("api-server is an egress peer")
    );
    let bad = CARVE_NS.replace(":effect create", ":effect mutate");
    assert!(
        spec(&bad, "")
            .validate(&["lab-ctx".into()])
            .unwrap_err()
            .contains("declare :effect create")
    );
}

fn config(yaml: &str) -> VisitaConfig {
    let dir = scratch("cfg");
    let p = dir.join("visita.yaml");
    std::fs::write(&p, yaml).unwrap();
    VisitaConfig::from_layers(&[shikumi::ProgressiveLayer::try_from_config_override(&p).unwrap()])
        .unwrap()
}

const REGISTRY: &str = r"
targets:
  lab:
    context: lab-ctx
    tier: development
    namespace: lab
    carve:
      allow: [carve-namespace, fence, carve-node]
  prod:
    context: prod-ctx
    tier: production
    carve:
      allow: [annotate]
      requiresWindow: true
      windowTag: prod-window
";

#[test]
fn config_folds_prescribed_defaults_under_the_registry_file() {
    let c = config(REGISTRY);
    assert!(c.lease.enabled);
    assert_eq!(c.lease.ttl, "1h");
    assert_eq!(c.targets["lab"].carve.allow.len(), 3);
    assert_eq!(c.target_for_context("prod-ctx").unwrap().0, "prod");
    assert_eq!(c.lease_namespace(&c.targets["lab"]), "lab");
    c.check().unwrap();
    let dir = scratch("cfg2");
    let a = dir.join("a.yaml");
    let b = dir.join("b.yaml");
    std::fs::write(&a, REGISTRY).unwrap();
    std::fs::write(
        &b,
        "targets:\n  extra:\n    context: x\n    tier: staging\nlease:\n  ttl: 30m\n",
    )
    .unwrap();
    let merged = VisitaConfig::from_layers(&[
        shikumi::ProgressiveLayer::try_from_config_override(&a).unwrap(),
        shikumi::ProgressiveLayer::try_from_config_override(&b).unwrap(),
    ])
    .unwrap();
    assert_eq!(merged.targets.len(), 3);
    assert_eq!(merged.lease.ttl, "30m");
    assert!(merged.lease.enabled);
}

#[test]
fn the_extension_cap_defaults_to_twelve_hours_and_is_configurable() {
    let c = config(REGISTRY);
    assert_eq!(c.extend.cap(), Duration::from_secs(12 * 3600));
    assert_eq!(c.extend.poll_every(), Duration::from_secs(30));
    let c = config(&format!("{REGISTRY}extend:\n  maxTotal: 6h\n  poll: 5s\n"));
    assert_eq!(c.extend.cap(), Duration::from_secs(6 * 3600));
    assert_eq!(c.extend.poll_every(), Duration::from_secs(5));
    let bad = config(&format!("{REGISTRY}extend:\n  maxTotal: soon\n"));
    assert!(bad.check().unwrap_err().contains("extend.maxTotal `soon`"));
}

#[test]
fn config_refuses_unknown_keys_and_a_production_target_without_a_window() {
    let dir = scratch("cfg3");
    let p = dir.join("v.yaml");
    std::fs::write(&p, "targets:\n  t:\n    context: c\n    tier: production\n    carve:\n      allow: [annotate]\n").unwrap();
    let c = VisitaConfig::from_layers(&[
        shikumi::ProgressiveLayer::try_from_config_override(&p).unwrap()
    ])
    .unwrap();
    assert!(c.check().unwrap_err().contains("production"));
    std::fs::write(&p, "targetz: {}\n").unwrap();
    assert!(
        VisitaConfig::from_layers(&[
            shikumi::ProgressiveLayer::try_from_config_override(&p).unwrap()
        ])
        .is_err()
    );
}

#[test]
fn every_fixture_class_has_a_word_and_maps_from_its_action() {
    let words: Vec<String> = FixtureClass::ALL.iter().map(|c| c.word()).collect();
    assert!(words.iter().all(|w| !w.is_empty()));
    assert!(
        words.contains(&"carve-namespace".to_string())
            && words.contains(&"argocd-pause".to_string())
    );
    let s = spec(&format!("{CARVE_NS} {FENCE} {NODE} {}", pause("plain")), "");
    let classes: Vec<FixtureClass> = s
        .fixtures
        .iter()
        .map(|f| FixtureClass::of(f.action.as_ref().unwrap()))
        .collect();
    assert_eq!(
        classes,
        [
            FixtureClass::CarveNamespace,
            FixtureClass::Fence,
            FixtureClass::CarveNode,
            FixtureClass::ArgocdPause
        ]
    );
}

#[test]
fn tier_guard_refuses_a_class_the_target_does_not_allow_naming_target_tier_and_class() {
    let cfg = config(REGISTRY);
    let err = prepare(
        spec(&pause("plain"), ""),
        &cfg,
        &["lab-ctx".into()],
        &[],
        &[],
        0,
    )
    .err()
    .unwrap();
    assert!(
        err.contains("target `lab`")
            && err.contains("Development")
            && err.contains("`argocd-pause`"),
        "{err}"
    );
    let refusals = ensaio::visita::tier::check(&spec(&pause("plain"), ""), &cfg, &[], 0);
    assert!(matches!(
        &refusals[..],
        [TierRefusal::ClassNotAllowed {
            class: FixtureClass::ArgocdPause,
            ..
        }]
    ));
    assert!(prepare(spec(CARVE_NS, ""), &cfg, &["lab-ctx".into()], &[], &[], 0).is_ok());
}

#[test]
fn a_raw_context_outside_the_registry_keeps_working_unguarded() {
    let cfg = config(REGISTRY);
    let mut s = spec(&pause("plain").replace("lab-ctx", "other-ctx"), "");
    s.natural_state.push(Selection {
        context: "other-ctx".into(),
        namespace: "argocd".into(),
        kinds: vec!["applications.argoproj.io".into()],
        names: Vec::new(),
        selector: None,
        keep_status: Vec::new(),
    });
    let l = prepare(
        s,
        &cfg,
        &["lab-ctx".into(), "other-ctx".into()],
        &[],
        &[],
        0,
    )
    .unwrap();
    assert_eq!(l.target.unwrap().0, "lab");
}

const PROD: &str = r#"(defvisita :name "p" :claim "c" :target "prod"
  :natural-state ((:namespace "ns" :kinds ("configmaps")))
  :fixtures ((:name "a" :effect mutate :cleanup restore-from-snapshot
              :action (:annotate (:namespace "ns" :resource "configmap" :name "x" :key "k" :value "v"))))
  :steps ((:place "a")))"#;

fn window(tag: &str, start: &str, end: &str) -> guardrail::model::ChangeWindow {
    serde_json::from_value(json!({"name": "w", "tag": tag, "start": start, "end": end})).unwrap()
}

#[test]
fn a_window_bound_target_writes_only_inside_an_open_window() {
    let cfg = config(REGISTRY);
    let at = guardrail::windows::parse_utc("2026-10-14T12:00:00Z").unwrap();
    let s = load_one::<VisitaSpec>(PROD).unwrap();
    let err = prepare(s.clone(), &cfg, &[], &["prod".into()], &[], at)
        .err()
        .unwrap();
    assert!(
        err.contains("requires a change window")
            && err.contains("prod-window")
            && err.contains("Production"),
        "{err}"
    );
    let shut = [window(
        "prod-window",
        "2026-10-14T00:00:00Z",
        "2026-10-14T06:00:00Z",
    )];
    assert!(prepare(s.clone(), &cfg, &[], &["prod".into()], &shut, at).is_err());
    let other = [window(
        "someone-else",
        "2026-10-14T00:00:00Z",
        "2026-10-15T00:00:00Z",
    )];
    assert!(prepare(s.clone(), &cfg, &[], &["prod".into()], &other, at).is_err());
    let open = [window(
        "prod-window",
        "2026-10-14T11:00:00Z",
        "2026-10-14T13:00:00Z",
    )];
    let l = prepare(s, &cfg, &[], &["prod".into()], &open, at).unwrap();
    assert_eq!(l.spec.natural_state[0].context, "prod-ctx");
    assert!(l.spec.contexts().iter().all(|c| c == "prod-ctx"));
}

#[test]
fn a_spec_target_must_be_named_on_the_command_line_and_known() {
    let cfg = config(REGISTRY);
    let s = load_one::<VisitaSpec>(PROD).unwrap();
    assert!(
        prepare(s.clone(), &cfg, &["prod-ctx".into()], &[], &[], 0)
            .err()
            .unwrap()
            .contains("pass --target prod")
    );
    let unknown =
        load_one::<VisitaSpec>(&PROD.replace(":target \"prod\"", ":target \"nope\"")).unwrap();
    assert!(
        prepare(unknown, &cfg, &[], &["prod".into()], &[], 0)
            .err()
            .unwrap()
            .contains("not in the visita target registry")
    );
    let none = load_one::<VisitaSpec>(&PROD.replace(":target \"prod\"", "")).unwrap();
    assert!(
        none.validate(&[])
            .unwrap_err()
            .contains(":context is empty")
    );
}

#[test]
fn window_files_are_read_from_the_guardrail_directory() {
    let dir = scratch("windows");
    std::fs::write(
        dir.join("jira.json"),
        r#"{"changeWindows":[{"name":"CHG-1","tag":"prod-window","start":"2026-10-14T11:00:00Z","end":"2026-10-14T13:00:00Z"}]}"#,
    )
    .unwrap();
    std::fs::write(dir.join("notes.txt"), "ignored").unwrap();
    let ws = ensaio::visita::tier::open_windows(&dir);
    assert_eq!(ws.len(), 1);
    assert!(ensaio::visita::tier::open_windows(&dir.join("absent")).is_empty());
}

fn lease_req(s: &VisitaSpec, operator: &str, run: &str, ttl: Duration) -> LeaseRequest {
    LeaseRequest::new(s, "lab-ctx", "lab", operator, run, ttl)
}

#[test]
fn a_run_holds_a_visible_lease_and_releases_it_last() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let dir = scratch("lease");
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None))
        .with_run("carve-r1")
        .with_lease(lease_req(&s, "alice", "carve-r1", Duration::from_secs(600)));
    let r = run(&s, &env).unwrap();
    assert_eq!(
        r.receipt.verdict,
        CertVerdict::Certified,
        "{:#?}",
        r.restore
    );
    let calls = c.calls.borrow();
    let create_lease = calls
        .iter()
        .position(|a| a[5] == "create" && a[4] == "lab")
        .unwrap();
    let first_ns_write = calls
        .iter()
        .position(|a| a[5] == "create" && a[4] == "carved")
        .unwrap();
    assert!(create_lease < first_ns_write);
    let release = calls.iter().rposition(|a| a[5] == "delete").unwrap();
    assert!(calls[release][6].starts_with("lease"));
    assert_eq!(c.count("Lease"), 0);
}

#[test]
fn a_lease_carries_holder_expiry_and_scope() {
    let s = spec(CARVE_NS, "");
    let req = lease_req(&s, "alice", "carve-r1", Duration::from_secs(60));
    let now = chrono::Utc::now();
    let o = req.object(now);
    assert_eq!(o["spec"]["holderIdentity"], "alice/carve-r1");
    assert_eq!(lease::scope_of(&o), req.scope);
    assert!(req.scope.contains("ns/carved"));
    assert!(!lease::expired(&o, now));
    assert!(lease::expired(&o, now + chrono::Duration::seconds(61)));
    assert_eq!(
        lease::run_id("Qual Carve!", now).len(),
        "qual-carve-".len() + 16
    );
}

#[test]
fn another_unexpired_lease_over_the_same_selection_refuses_the_run_before_any_write() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let theirs =
        lease_req(&s, "bob", "theirs", Duration::from_secs(600)).object(chrono::Utc::now());
    c.put("lab", theirs);
    let dir = scratch("lease-clash");
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None)).with_lease(lease_req(
        &s,
        "alice",
        "mine",
        Duration::from_secs(600),
    ));
    let err = run(&s, &env).err().unwrap();
    assert!(err.contains("held by `bob/theirs`"), "{err}");
    assert_eq!(c.writes(), 0);
}

#[test]
fn an_expired_or_disjoint_lease_does_not_block() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let past = chrono::Utc::now() - chrono::Duration::hours(3);
    c.put(
        "lab",
        lease_req(&s, "bob", "old", Duration::from_secs(60)).object(past),
    );
    let other = spec(&FENCE.replace("\"lab\"", "\"elsewhere\""), "");
    let mut disjoint = lease_req(&other, "carol", "apart", Duration::from_secs(600));
    disjoint.scope = ["ns/elsewhere".to_string()].into_iter().collect();
    c.put("lab", disjoint.object(chrono::Utc::now()));
    let dir = scratch("lease-ok");
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None)).with_lease(lease_req(
        &s,
        "alice",
        "mine",
        Duration::from_secs(600),
    ));
    assert_eq!(
        run(&s, &env).unwrap().receipt.verdict,
        CertVerdict::Certified
    );
    assert_eq!(c.count("Lease"), 2);
}

#[test]
fn the_reaper_finishes_a_dead_run_from_its_persisted_plan_and_proves_the_restore() {
    let c = seeded();
    let s = spec(
        &format!("{CARVE_NS} {NODE}"),
        r#"(:place "ns") (:place "node")"#,
    );
    let run_dir = held_run(
        &c,
        &s,
        "reap",
        "carve-dead",
        Duration::from_secs(1),
        Value::Null,
    );
    assert!(c.get("", "Namespace", "carved").is_some());
    let mut l = c.get("lab", "Lease", "visita-carve-dead").unwrap();
    l["metadata"]["annotations"][lease::EXPIRES] = json!("2020-01-01T00:00:00.000000Z");
    c.put("lab", l);
    let leases: Vec<Value> = c
        .objects
        .borrow()
        .values()
        .filter(|o| o["kind"] == "Lease")
        .cloned()
        .collect();
    assert!(
        ensaio::visita::reap::select(&leases, "bob", Some("carve-dead"), chrono::Utc::now())
            .unwrap_err()
            .contains("held by `alice/carve-dead`")
    );
    assert!(
        ensaio::visita::reap::select(&leases, "bob", None, chrono::Utc::now())
            .unwrap()
            .is_empty()
    );
    let chosen = ensaio::visita::reap::select(&leases, "alice", None, chrono::Utc::now()).unwrap();
    assert_eq!(chosen[0].run, "carve-dead");
    let plan = lease::read_plan(&run_dir).unwrap();
    assert_eq!(plan.placed, ["ns", "node"]);
    assert!(plan.lease.is_some());
    let natural: snapshot::NaturalState =
        serde_json::from_slice(&std::fs::read(run_dir.join("natural-state.json")).unwrap())
            .unwrap();
    let ev = Evidence::open(&run_dir.join("reap")).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None))
        .with_plan(run_dir.clone(), plan.clone());
    let report = ensaio::visita::reap::reap(&env, &plan, &natural).unwrap();
    assert_eq!(report.verdict.tag(), "held", "{report:#?}");
    assert!(c.get("", "Namespace", "carved").is_none());
    assert_eq!(c.count("Lease"), 0);
    assert!(
        c.get("", "Node", "node-a").unwrap()["spec"]
            .get("taints")
            .is_none()
    );
    assert!(lease::read_plan(&run_dir).unwrap().finished);
    assert!(run_dir.join("reap/reap.json").exists());
}

#[test]
fn the_engenho_qualifications_load_and_the_guard_control_refuses() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../specs");
    let layer =
        shikumi::ProgressiveLayer::try_from_config_override(root.join("fixtures/qual-visita.yaml"))
            .unwrap();
    let cfg = VisitaConfig::from_layers(&[layer]).unwrap();
    for name in ["namespace", "fence", "node", "argocd-pause", "reap"] {
        let src =
            std::fs::read_to_string(root.join(format!("qual-carve-{name}.visita.lisp"))).unwrap();
        let l = prepare(
            load_one::<VisitaSpec>(&src).unwrap(),
            &cfg,
            &[],
            &["lab".into()],
            &[],
            0,
        )
        .unwrap();
        assert_eq!(l.target.unwrap().0, "lab", "{name}");
    }
    let src = std::fs::read_to_string(root.join("qual-carve-guard-refused.visita.lisp")).unwrap();
    let err = prepare(
        load_one::<VisitaSpec>(&src).unwrap(),
        &cfg,
        &[],
        &["lab-locked".into()],
        &[],
        0,
    )
    .err()
    .unwrap();
    assert!(
        err.contains("does not allow class `carve-node`")
            && err.contains("no window tagged `lab-locked`"),
        "{err}"
    );
}

#[test]
fn negative_control_a_reap_that_cannot_undo_is_not_held() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let dir = scratch("reap-neg");
    let ev = Evidence::open(&dir).unwrap();
    let op = Operator::new(&c, &ev, None);
    let natural = snapshot::capture(&op, &s.natural_state, "natural-state").unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None));
    ensaio::EnsaioEnvironment::place_fixture(&env, &s.fixtures[0]).unwrap();
    let plan = RunPlan {
        run: "r".into(),
        operator: "alice".into(),
        target: None,
        lease: None,
        spec: s.clone(),
        placed: vec!["ns".into()],
        ledger: env.ledger(),
        finished: false,
    };
    *c.deletes_ignored.borrow_mut() = true;
    let env2 = OperatorEnvironment::new(Operator::new(&c, &ev, None));
    let report = ensaio::visita::reap::reap(&env2, &plan, &natural).unwrap();
    assert_ne!(report.verdict.tag(), "held");
}

#[test]
fn the_runner_loss_qualifications_load_through_the_tier_guard() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../specs");
    let layer =
        shikumi::ProgressiveLayer::try_from_config_override(root.join("fixtures/qual-visita.yaml"))
            .unwrap();
    let cfg = VisitaConfig::from_layers(&[layer]).unwrap();
    for name in ["recovers", "escalates", "off", "test-failure"] {
        let src = std::fs::read_to_string(root.join(format!("qual-runnerloss-{name}.visita.lisp")))
            .unwrap();
        let spec = load_one::<VisitaSpec>(&src)
            .unwrap_or_else(|e| panic!("{name}: {e}"))
            .relative_to(&root);
        let l = prepare(spec, &cfg, &[], &["ci".into()], &[], 0)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(l.target.unwrap().0, "ci", "{name}");
    }
}

#[test]
fn a_target_that_does_not_allow_delete_runner_pod_refuses_the_loss_trials() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../specs");
    let layer =
        shikumi::ProgressiveLayer::try_from_config_override(root.join("fixtures/qual-visita.yaml"))
            .unwrap();
    let cfg = VisitaConfig::from_layers(&[layer]).unwrap();
    let src = std::fs::read_to_string(root.join("qual-runnerloss-recovers.visita.lisp")).unwrap();
    let dispatch_only = ["ci-no-delete".to_string()];
    let retarget = |s: &str| s.replace(r#":target "ci""#, r#":target "ci-no-delete""#);
    assert!(src.contains(r#":target "ci""#), "the spec names its target");
    let err = prepare(
        load_one::<VisitaSpec>(&retarget(&src)).unwrap(),
        &cfg,
        &[],
        &dispatch_only,
        &[],
        0,
    )
    .err()
    .unwrap();
    assert!(
        err.contains("does not allow class `delete-runner-pod`"),
        "{err}"
    );
    let src =
        std::fs::read_to_string(root.join("qual-runnerloss-test-failure.visita.lisp")).unwrap();
    prepare(
        load_one::<VisitaSpec>(&retarget(&src)).unwrap(),
        &cfg,
        &[],
        &dispatch_only,
        &[],
        0,
    )
    .expect("the test-failure trial deletes nothing, so a dispatch-only target runs it");
}

fn plan_for(s: &VisitaSpec, run: &str, ledger: Value) -> RunPlan {
    RunPlan {
        run: run.into(),
        operator: "alice".into(),
        target: Some("lab".into()),
        lease: None,
        spec: s.clone(),
        placed: Vec::new(),
        ledger,
        finished: false,
    }
}

fn held_run(
    c: &Cluster,
    s: &VisitaSpec,
    tag: &str,
    run: &str,
    ttl: Duration,
    ledger: Value,
) -> PathBuf {
    let run_dir = lease::run_dir(&scratch(tag), run);
    let ev = Evidence::open(&run_dir).unwrap();
    let op = Operator::new(c, &ev, None);
    let natural = snapshot::capture(&op, &s.natural_state, "natural-state").unwrap();
    ev.write("natural-state.json", &serde_json::to_vec(&natural).unwrap())
        .unwrap();
    let env = OperatorEnvironment::new(Operator::new(c, &ev, None))
        .with_run(run)
        .with_lease(lease_req(s, "alice", run, ttl))
        .with_plan(run_dir.clone(), plan_for(s, run, Value::Null));
    env.acquire_lease().unwrap();
    let placed: Vec<&ensaio::fixture::Fixture> = s.fixtures.iter().collect();
    for f in &placed {
        ensaio::EnsaioEnvironment::place_fixture(&env, f).unwrap();
    }
    env.track(&placed, false);
    if !ledger.is_null() {
        let mut plan = lease::read_plan(&run_dir).unwrap();
        for (k, v) in ledger.as_object().unwrap() {
            plan.ledger[k] = v.clone();
        }
        lease::write_plan(&run_dir, &plan).unwrap();
    }
    run_dir
}

fn extend_run(
    c: &Cluster,
    run_dir: &std::path::Path,
    ask: Ask,
    cap: Duration,
    allow_node_expiry: bool,
) -> Result<extend::ExtendReport, ExtendError> {
    let plan = lease::read_plan(run_dir).unwrap();
    let ev = Evidence::open(&run_dir.join("extend")).unwrap();
    let env = OperatorEnvironment::new(Operator::new(c, &ev, None))
        .with_run(&plan.run)
        .with_plan(run_dir.to_path_buf(), plan.clone());
    env.extend(&plan, ask, cap, allow_node_expiry, "alice")
}

fn step_lines(dir: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("steps.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn mutation(dir: &std::path::Path, step: &str) -> Value {
    step_lines(dir)
        .into_iter()
        .find(|l| l["step"] == step)
        .unwrap_or_else(|| panic!("no `{step}` line in {}", dir.display()))
}

const H: Duration = Duration::from_secs(3600);

#[test]
fn a_running_wait_holds_until_an_extended_deadline() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns") (:wait "300ms")"#);
    let run_dir = lease::run_dir(&scratch("hold"), "carve-hold");
    let ev = Evidence::open(&run_dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None))
        .with_run("carve-hold")
        .with_plan(run_dir.clone(), plan_for(&s, "carve-hold", Value::Null))
        .with_hold_poll(Duration::from_millis(20));
    let d = run_dir.clone();
    let writer = std::thread::spawn(move || {
        while extend::read_hold(&d).is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let until = chrono::Utc::now() + chrono::Duration::milliseconds(1500);
        extend::write_hold(&d, until, "extend").unwrap();
        until
    });
    let r = run(&s, &env).unwrap();
    let until = writer.join().unwrap();
    assert_eq!(
        r.receipt.verdict,
        CertVerdict::Certified,
        "{:#?}",
        r.restore
    );
    assert!(chrono::Utc::now() >= until);
    let wait = r.steps.iter().find(|x| x.step == "wait 300ms").unwrap();
    assert!(
        wait.outcome.starts_with("ok, extended to"),
        "{}",
        wait.outcome
    );
}

#[test]
fn a_renewal_never_moves_the_lease_before_an_extended_deadline() {
    let s = spec(CARVE_NS, "");
    let req = lease_req(&s, "alice", "carve-r1", Duration::from_secs(60));
    let now = chrono::Utc::now();
    let later = now + chrono::Duration::hours(5);
    let p = req.renew_patch(now, Some(later));
    assert_eq!(
        p["metadata"]["annotations"][lease::EXPIRES],
        lease::micro(later)
    );
    let p = req.renew_patch(now, None);
    assert_eq!(
        p["metadata"]["annotations"][lease::EXPIRES],
        lease::micro(req.expires(now))
    );
}

#[test]
fn extend_renews_the_lease_records_the_write_and_the_run_stays_reapable() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "extend",
        "carve-ext",
        Duration::from_secs(600),
        Value::Null,
    );
    let before = lease::expires_at(&c.get("lab", "Lease", "visita-carve-ext").unwrap()).unwrap();
    let r = extend_run(&c, &run_dir, Ask::By(H), 12 * H, false).unwrap();
    let live = c.get("lab", "Lease", "visita-carve-ext").unwrap();
    let after = lease::expires_at(&live).unwrap();
    assert_eq!(lease::micro(after), r.until);
    assert!(after >= before + chrono::Duration::hours(1));
    assert_eq!(live["metadata"]["annotations"][extend::DEADLINE], r.until);
    assert_eq!(lease::micro(extend::read_hold(&run_dir).unwrap()), r.until);
    let line = mutation(&run_dir.join("extend"), "extend:lease");
    assert_eq!(line["mutates"], true);
    assert_eq!(line["status"], 0);
    assert!(
        line["argv"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a == "patch")
    );

    let leases: Vec<Value> = c
        .objects
        .borrow()
        .values()
        .filter(|o| o["kind"] == "Lease")
        .cloned()
        .collect();
    let now = chrono::Utc::now();
    assert!(
        ensaio::visita::reap::select(&leases, "alice", None, now)
            .unwrap()
            .is_empty()
    );
    assert!(
        !ensaio::visita::reap::select(&leases, "alice", None, after + chrono::Duration::seconds(1))
            .unwrap()
            .is_empty()
    );
    let plan = lease::read_plan(&run_dir).unwrap();
    let natural: snapshot::NaturalState =
        serde_json::from_slice(&std::fs::read(run_dir.join("natural-state.json")).unwrap())
            .unwrap();
    let ev = Evidence::open(&run_dir.join("reap")).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None))
        .with_plan(run_dir.clone(), plan.clone());
    let report = ensaio::visita::reap::reap(&env, &plan, &natural).unwrap();
    assert_eq!(report.verdict.tag(), "held", "{report:#?}");
    assert_eq!(c.count("Lease"), 0);
    assert!(c.get("", "Namespace", "carved").is_none());
}

#[test]
fn an_extension_past_the_cap_or_not_later_is_refused_before_any_write() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "cap",
        "carve-cap",
        Duration::from_secs(600),
        Value::Null,
    );
    let lease_before = c.get("lab", "Lease", "visita-carve-cap").unwrap();
    let writes = c.writes();
    match extend_run(&c, &run_dir, Ask::By(2 * H), H, false) {
        Err(ExtendError::Refused(Refusal::PastCap { cap, .. })) => assert_eq!(cap, "1h"),
        other => panic!("{other:?}"),
    }
    let past = chrono::Utc::now() - chrono::Duration::minutes(1);
    assert!(matches!(
        extend_run(&c, &run_dir, Ask::Until(past), 12 * H, false),
        Err(ExtendError::Refused(Refusal::NotLater { .. }))
    ));
    assert_eq!(c.writes(), writes);
    assert_eq!(
        c.get("lab", "Lease", "visita-carve-cap").unwrap(),
        lease_before
    );
    assert!(extend::read_hold(&run_dir).is_none());
    assert!(
        step_lines(&run_dir.join("extend"))
            .iter()
            .all(|l| l["mutates"] != true)
    );
}

fn pool(c: &Cluster, name: &str, expire_after: &str, budget: &str) {
    c.put(
        "",
        json!({"apiVersion": "karpenter.sh/v1", "kind": "NodePool", "metadata": {"name": name},
               "spec": {"template": {"spec": {"expireAfter": expire_after}},
                        "disruption": {"budgets": [{"nodes": budget}]}}}),
    );
}

fn claim(c: &Cluster, name: &str, pool: &str, node: &str, age_h: i64, expire_after: &str) {
    let born = chrono::Utc::now() - chrono::Duration::hours(age_h);
    c.put(
        "",
        json!({"apiVersion": "karpenter.sh/v1", "kind": "NodeClaim",
               "metadata": {"name": name, "labels": {extend::NODEPOOL_LABEL: pool},
                            "creationTimestamp": born.to_rfc3339()},
               "spec": {"expireAfter": expire_after},
               "status": {"nodeName": node}}),
    );
}

fn pools_ledger(names: &[&str]) -> Value {
    let m: serde_json::Map<String, Value> = names
        .iter()
        .map(|n| {
            (
                format!("place:{n}"),
                json!({"context": "lab-ctx", "name": n, "timeout": {"secs": 1, "nanos": 0}}),
            )
        })
        .collect();
    json!({"nodepools": m})
}

#[test]
fn extend_patches_nodepool_expire_after_and_names_nodes_that_expire_first() {
    let c = seeded();
    pool(&c, "bench-sut", "3h", "0");
    pool(&c, "bench-forever", "Never", "0");
    claim(&c, "bench-sut-a", "bench-sut", "ip-10-0-0-1", 2, "3h");
    claim(
        &c,
        "bench-forever-a",
        "bench-forever",
        "ip-10-0-0-2",
        2,
        "Never",
    );
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "pool",
        "carve-pool",
        Duration::from_secs(600),
        pools_ledger(&["bench-sut", "bench-forever", "bench-gone"]),
    );
    let until = chrono::Utc::now() + chrono::Duration::hours(4);
    let writes = c.writes();
    let refusal = extend_run(&c, &run_dir, Ask::Until(until), 12 * H, false).unwrap_err();
    match &refusal {
        ExtendError::Refused(Refusal::NodesExpireFirst { nodes, .. }) => {
            assert_eq!(nodes.len(), 1);
            assert_eq!(nodes[0].node, "ip-10-0-0-1");
            assert_eq!(nodes[0].pool, "bench-sut");
            assert!(nodes[0].expires.is_some());
        }
        other => panic!("{other:?}"),
    }
    assert!(refusal.to_string().contains("ip-10-0-0-1"));
    assert_eq!(c.writes(), writes);
    assert_eq!(
        c.get("", "NodePool", "bench-sut").unwrap()["spec"]["template"]["spec"]["expireAfter"],
        "3h"
    );

    let r = extend_run(&c, &run_dir, Ask::Until(until), 12 * H, true).unwrap();
    let v = c.get("", "NodePool", "bench-sut").unwrap()["spec"]["template"]["spec"]["expireAfter"]
        .as_str()
        .unwrap()
        .to_string();
    let mins: u64 = v.strip_suffix('m').unwrap().parse().unwrap();
    assert!((239..=241).contains(&mins), "{v}");
    assert_eq!(
        c.get("", "NodePool", "bench-forever").unwrap()["spec"]["template"]["spec"]["expireAfter"],
        "Never"
    );
    assert_eq!(r.pools.len(), 2);
    assert!(r.nodes.iter().any(|n| n.node == "ip-10-0-0-1"));
    let line = mutation(&run_dir.join("extend"), "extend:nodepool:bench-sut");
    assert_eq!(line["mutates"], true);
    assert_eq!(line["status"], 0);
    assert!(
        step_lines(&run_dir.join("extend"))
            .iter()
            .all(|l| l["step"] != "extend:nodepool:bench-forever")
    );
}

#[test]
fn extend_refuses_a_pool_whose_budget_would_let_drift_replace_its_nodes() {
    let c = seeded();
    pool(&c, "bench-open", "3h", "10%");
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "budget",
        "carve-budget",
        Duration::from_secs(600),
        pools_ledger(&["bench-open"]),
    );
    let writes = c.writes();
    assert!(matches!(
        extend_run(&c, &run_dir, Ask::By(4 * H), 12 * H, true),
        Err(ExtendError::Refused(Refusal::PoolDisruptable { .. }))
    ));
    assert_eq!(c.writes(), writes);
}

#[test]
fn extend_picks_the_one_lease_this_operator_holds() {
    let s = spec(CARVE_NS, "");
    let now = chrono::Utc::now();
    let mine = lease_req(&s, "alice", "r1", Duration::from_secs(60)).object(now);
    let theirs = lease_req(&s, "bob", "r2", Duration::from_secs(60)).object(now);
    assert_eq!(
        extend::pick_run(&[mine.clone(), theirs.clone()], "alice", None).unwrap(),
        "r1"
    );
    let second = lease_req(&s, "alice", "r3", Duration::from_secs(60)).object(now);
    assert!(
        extend::pick_run(&[mine, second], "alice", None)
            .unwrap_err()
            .contains("pass --run")
    );
    assert!(extend::pick_run(&[theirs], "alice", None).is_err());
}

fn lease_watching_spec() -> VisitaSpec {
    let natural = NATURAL.replacen(
        ":natural-state (",
        r#":natural-state ((:context "lab-ctx" :namespace "lab" :kinds ("leases.coordination.k8s.io"))
                  "#,
        1,
    );
    load_one::<VisitaSpec>(&format!(
        r#"(defvisita :name "carve" :claim "c" {natural} :fixtures ({CARVE_NS}) :steps ((:place "ns")))"#
    ))
    .unwrap()
}

#[test]
fn a_run_whose_natural_state_watches_leases_does_not_count_its_own_lease_as_extra() {
    let c = seeded();
    let s = lease_watching_spec();
    let dir = scratch("lease-own-run");
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None))
        .with_run("carve-own")
        .with_lease(lease_req(
            &s,
            "alice",
            "carve-own",
            Duration::from_secs(600),
        ));
    let r = run(&s, &env).unwrap();
    assert!(r.restore.extra.is_empty(), "{:#?}", r.restore);
    assert_eq!(
        r.receipt.verdict,
        CertVerdict::Certified,
        "{:#?}",
        r.restore
    );
    assert_eq!(c.count("Lease"), 0);
}

#[test]
fn a_reap_whose_natural_state_watches_leases_does_not_count_its_own_lease_as_extra() {
    let c = seeded();
    let s = lease_watching_spec();
    let run_dir = held_run(
        &c,
        &s,
        "reap-own",
        "carve-own",
        Duration::from_secs(1),
        Value::Null,
    );
    let plan = lease::read_plan(&run_dir).unwrap();
    let natural: snapshot::NaturalState =
        serde_json::from_slice(&std::fs::read(run_dir.join("natural-state.json")).unwrap())
            .unwrap();
    let ev = Evidence::open(&run_dir.join("reap")).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None))
        .with_plan(run_dir.clone(), plan.clone());
    let report = ensaio::visita::reap::reap(&env, &plan, &natural).unwrap();
    assert!(report.restore.extra.is_empty(), "{report:#?}");
    assert_eq!(report.verdict.tag(), "held", "{report:#?}");
    assert_eq!(c.count("Lease"), 0);
}

#[test]
fn negative_control_a_foreign_lease_left_behind_is_still_extra() {
    let c = seeded();
    let s = lease_watching_spec();
    let run_dir = held_run(
        &c,
        &s,
        "reap-foreign",
        "carve-own",
        Duration::from_secs(1),
        Value::Null,
    );
    c.put(
        "lab",
        lease_req(&s, "bob", "stray", Duration::from_secs(600)).object(chrono::Utc::now()),
    );
    let plan = lease::read_plan(&run_dir).unwrap();
    let natural: snapshot::NaturalState =
        serde_json::from_slice(&std::fs::read(run_dir.join("natural-state.json")).unwrap())
            .unwrap();
    let ev = Evidence::open(&run_dir.join("reap")).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None))
        .with_plan(run_dir.clone(), plan.clone());
    let report = ensaio::visita::reap::reap(&env, &plan, &natural).unwrap();
    assert_eq!(report.restore.extra.len(), 1, "{report:#?}");
    assert!(report.restore.extra[0].to_string().contains("visita-stray"));
    assert_ne!(report.verdict.tag(), "held");
}

fn expire_lease(c: &Cluster, name: &str) {
    let mut l = c.get("lab", "Lease", name).unwrap();
    l["metadata"]["annotations"][lease::EXPIRES] = json!("2020-01-01T00:00:00.000000Z");
    c.put("lab", l);
}

fn site<'a>(c: &'a Cluster, run_dir: &std::path::Path) -> ensaio::visita::reap::Site<'a> {
    ensaio::visita::reap::Site {
        runner: c,
        state: run_dir.ancestors().nth(3).unwrap().to_path_buf(),
        operator: "alice".into(),
        context: "lab-ctx".into(),
        namespace: "lab".into(),
        kubeconfig: None,
        client_validation: true,
        aws: BTreeMap::new(),
    }
}

#[test]
fn the_reaper_watch_reaps_a_lapsed_run_without_anyone_calling_reap() {
    use ensaio::visita::reap::{Watch, WatchEnd, watch};
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "watch",
        "carve-lapsed",
        Duration::from_secs(600),
        Value::Null,
    );
    let ticks = std::cell::Cell::new(0);
    let mut lines = Vec::new();
    let end = watch(
        &site(&c, &run_dir),
        &Watch::Run("carve-lapsed".into()),
        Duration::from_millis(5),
        Duration::from_secs(60),
        &|| {
            ticks.set(ticks.get() + 1);
            if ticks.get() == 3 {
                expire_lease(&c, "visita-carve-lapsed");
            }
            ticks.get() > 500
        },
        &mut |o| lines.push(o.line.clone()),
    )
    .unwrap();
    assert_eq!(
        end,
        WatchEnd::Reaped {
            run: "carve-lapsed".into(),
            restored: true
        },
        "{lines:?}"
    );
    assert!(c.get("", "Namespace", "carved").is_none());
    assert_eq!(c.count("Lease"), 0);
    assert!(lease::read_plan(&run_dir).unwrap().finished);
}

#[test]
fn the_reaper_watch_leaves_a_live_lease_alone_and_ends_when_it_is_released() {
    use ensaio::visita::reap::{Watch, WatchEnd, watch};
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "watch-live",
        "carve-live",
        Duration::from_secs(600),
        Value::Null,
    );
    let ticks = std::cell::Cell::new(0);
    let end = watch(
        &site(&c, &run_dir),
        &Watch::Run("carve-live".into()),
        Duration::from_millis(5),
        Duration::from_secs(60),
        &|| {
            ticks.set(ticks.get() + 1);
            ticks.get() > 6
        },
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(end, WatchEnd::Stopped);
    assert!(c.get("", "Namespace", "carved").is_some());
    c.objects.borrow_mut().retain(|(_, k, _), _| k != "Lease");
    let end = watch(
        &site(&c, &run_dir),
        &Watch::Run("carve-live".into()),
        Duration::from_millis(5),
        Duration::from_secs(60),
        &|| false,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(
        end,
        WatchEnd::Released {
            run: "carve-live".into()
        }
    );
}

#[test]
fn the_reaper_watch_sweeps_every_expired_lease_of_this_operator() {
    use ensaio::visita::reap::{Watch, WatchEnd, watch};
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "watch-every",
        "carve-swept",
        Duration::from_secs(600),
        Value::Null,
    );
    expire_lease(&c, "visita-carve-swept");
    let ticks = std::cell::Cell::new(0);
    let mut reaped = Vec::new();
    let end = watch(
        &site(&c, &run_dir),
        &Watch::Every,
        Duration::from_millis(5),
        Duration::from_secs(60),
        &|| {
            ticks.set(ticks.get() + 1);
            ticks.get() > 4
        },
        &mut |o| reaped.push((o.run.clone(), o.restored)),
    )
    .unwrap();
    assert_eq!(end, WatchEnd::Stopped);
    assert_eq!(reaped, [("carve-swept".to_string(), true)]);
    assert!(c.get("", "Namespace", "carved").is_none());
}

#[test]
fn a_targeted_run_starts_a_reaper_watching_its_own_lease_by_default() {
    let c = config(REGISTRY);
    assert!(c.reaper.enabled);
    assert_eq!(c.reaper.interval(), Duration::from_secs(60));
    assert_eq!(c.reaper.grace(), Duration::from_secs(900));
    let off = config(&format!("{REGISTRY}reaper:\n  enabled: false\n"));
    assert!(!off.reaper.enabled);
    let args = shikumi::cli::ConfigArgs {
        config: vec![PathBuf::from("/x/bench.yaml")],
        set: Vec::new(),
    };
    let argv = ensaio::visita::cli::reaper_argv(
        "bench-r1",
        "lab",
        "alice",
        &args,
        &ensaio::visita::config::VisitaFlags::default(),
        None,
    );
    assert_eq!(
        argv,
        [
            "visita",
            "reap",
            "--watch",
            "--run",
            "bench-r1",
            "--target",
            "lab",
            "--operator",
            "alice",
            "--config",
            "/x/bench.yaml"
        ]
    );
}

#[test]
fn the_default_lease_is_a_renewing_hour() {
    let c = config(REGISTRY);
    assert_eq!(c.lease.ttl, "1h");
    assert_eq!(c.lease.renewal, lease::Renewal::Renewing);
    let fixed = config(&format!("{REGISTRY}lease:\n  renewal: fixed\n"));
    assert_eq!(fixed.lease.renewal, lease::Renewal::Fixed);
}

#[test]
fn a_renewing_lease_never_floors_at_the_hold_so_a_dead_holder_lapses_within_the_ttl() {
    let s = spec(CARVE_NS, "");
    let req = lease_req(&s, "alice", "carve-r1", Duration::from_secs(60))
        .with_renewal(lease::Renewal::Renewing);
    let now = chrono::Utc::now();
    let later = now + chrono::Duration::hours(9);
    let p = req.renew_patch(now, Some(later));
    assert_eq!(
        p["metadata"]["annotations"][lease::EXPIRES],
        lease::micro(req.expires(now))
    );
    let o = req.object(now);
    assert_eq!(o["metadata"]["annotations"][lease::RENEWAL], "renewing");
    assert_eq!(lease::Renewal::of(&o), lease::Renewal::Renewing);
    assert!(lease::expired(&o, now + chrono::Duration::seconds(61)));
}

fn renewing_run(c: &Cluster, s: &VisitaSpec, tag: &str, run: &str) -> PathBuf {
    let run_dir = lease::run_dir(&scratch(tag), run);
    let ev = Evidence::open(&run_dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(c, &ev, None))
        .with_run(run)
        .with_lease(
            lease_req(s, "alice", run, Duration::from_secs(600))
                .with_renewal(lease::Renewal::Renewing),
        )
        .with_plan(run_dir.clone(), plan_for(s, run, Value::Null));
    env.acquire_lease().unwrap();
    env.track(&[], false);
    run_dir
}

#[test]
fn extend_of_a_renewing_lease_moves_the_deadline_not_the_expiry() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = renewing_run(&c, &s, "ext-renew", "carve-renew");
    let before = lease::expires_at(&c.get("lab", "Lease", "visita-carve-renew").unwrap()).unwrap();
    let r = extend_run(&c, &run_dir, Ask::By(3 * H), 12 * H, false).unwrap();
    let live = c.get("lab", "Lease", "visita-carve-renew").unwrap();
    assert_eq!(lease::expires_at(&live).unwrap(), before);
    assert_eq!(
        live["metadata"]["annotations"][extend::DEADLINE],
        json!(r.until)
    );
    assert_eq!(
        extend::read_hold(&run_dir).map(lease::micro),
        Some(r.until.clone())
    );
}

#[test]
fn extend_refuses_a_lapsed_renewing_lease() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = renewing_run(&c, &s, "ext-lapsed", "carve-gone");
    expire_lease(&c, "visita-carve-gone");
    let writes = c.writes();
    let e = extend_run(&c, &run_dir, Ask::By(H), 12 * H, false).unwrap_err();
    assert!(
        matches!(e, ExtendError::Refused(Refusal::Lapsed { .. })),
        "{e:?}"
    );
    assert!(e.to_string().contains("lapsed"), "{e}");
    assert_eq!(c.writes(), writes);
}

#[test]
fn an_interrupt_mid_wait_undoes_every_placed_fixture_and_records_why() {
    let c = seeded();
    let s = spec(
        &format!("{CARVE_NS} {NODE}"),
        r#"(:place "ns") (:place "node") (:wait "30s")"#,
    );
    let run_dir = lease::run_dir(&scratch("sigint"), "carve-sig");
    let ev = Evidence::open(&run_dir).unwrap();
    let interrupt = ensaio::visita::interrupt::Interrupt::new();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None))
        .with_run("carve-sig")
        .with_lease(lease_req(
            &s,
            "alice",
            "carve-sig",
            Duration::from_secs(600),
        ))
        .with_plan(run_dir.clone(), plan_for(&s, "carve-sig", Value::Null))
        .with_hold_poll(Duration::from_millis(20))
        .with_interrupt(interrupt.clone());
    let tripper = {
        let i = interrupt.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            i.trip(ensaio::visita::interrupt::SIGINT);
        })
    };
    let started = std::time::Instant::now();
    let r = run(&s, &env).unwrap();
    tripper.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(
        r.aborted
            .as_deref()
            .unwrap_or_default()
            .contains("interrupted by SIGINT"),
        "{:?}",
        r.aborted
    );
    assert!(
        r.steps.iter().any(|x| x.step == "wait 30s"),
        "{:?}",
        r.steps
    );
    assert_eq!(r.placed, ["ns", "node"]);
    assert_eq!(r.undone.len(), 2, "{:?}", r.undone);
    assert!(c.get("", "Namespace", "carved").is_none());
    assert!(
        c.get("", "Node", "node-a").unwrap()["spec"]
            .get("taints")
            .is_none()
    );
    assert_eq!(c.count("Lease"), 0);
    assert!(lease::read_plan(&run_dir).unwrap().finished);
}

#[test]
fn a_renewal_that_finds_the_lease_gone_stops_the_run() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns") (:wait "30s")"#);
    let run_dir = lease::run_dir(&scratch("lost"), "carve-lost");
    let ev = Evidence::open(&run_dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None))
        .with_run("carve-lost")
        .with_lease(
            lease_req(&s, "alice", "carve-lost", Duration::from_secs(1))
                .with_renewal(lease::Renewal::Renewing),
        )
        .with_plan(run_dir.clone(), plan_for(&s, "carve-lost", Value::Null))
        .with_hold_poll(Duration::from_millis(20));
    env.acquire_lease().unwrap();
    c.objects.borrow_mut().retain(|(_, k, _), _| k != "Lease");
    std::thread::sleep(Duration::from_millis(1100));
    env.renew_lease();
    assert!(
        env.stopped().unwrap().contains("is gone"),
        "{:?}",
        env.stopped()
    );
}

const STOPPED: &str = r#"
targets:
  stage:
    context: lab-ctx
    tier: staging
    namespace: lab
    carve:
      allow: [carve-namespace, fence, carve-node]
    stopWindows:
      - name: daily-stop
        cron: "cron(0 19 * * ? *)"
        duration: 15m
"#;

fn utc(s: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(s)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

#[test]
fn a_hold_that_crosses_a_stop_window_is_found_naming_the_window() {
    use ensaio::visita::stopwindow::{StopWindow, crossing};
    let w = [StopWindow {
        name: "daily-stop".into(),
        cron: "cron(0 19 * * ? *)".into(),
        duration: "15m".into(),
        enabled: true,
    }];
    let c = crossing(&w, utc("2026-12-19T16:59:41Z"), utc("2026-12-20T01:59:41Z"))
        .unwrap()
        .unwrap();
    assert_eq!(c.window, "daily-stop");
    assert_eq!(c.starts, "2026-12-19T19:00:00.000000Z");
    assert!(c.to_string().contains("stop window `daily-stop`"), "{c}");
    assert!(
        crossing(&w, utc("2026-12-19T17:00:00Z"), utc("2026-12-19T18:59:00Z"))
            .unwrap()
            .is_none()
    );
    assert!(
        crossing(&w, utc("2026-12-19T19:05:00Z"), utc("2026-12-19T19:30:00Z"))
            .unwrap()
            .is_some()
    );
    assert!(
        crossing(&w, utc("2026-12-19T19:15:00Z"), utc("2026-12-20T18:00:00Z"))
            .unwrap()
            .is_none()
    );
    let off = [StopWindow {
        enabled: false,
        ..w[0].clone()
    }];
    assert!(
        crossing(
            &off,
            utc("2026-12-19T16:00:00Z"),
            utc("2026-12-20T01:00:00Z")
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn prepare_refuses_a_run_whose_waits_cross_the_targets_stop_window() {
    let cfg = config(STOPPED);
    cfg.check().unwrap();
    let s = load_one::<VisitaSpec>(&format!(
        r#"(defvisita :name "held" :claim "c" :target "stage" {NATURAL} :fixtures ({CARVE_NS}) :steps ((:place "ns") (:wait "9h")))"#
    ))
    .unwrap();
    let at = utc("2026-12-19T16:59:41Z").timestamp();
    let err = prepare(s.clone(), &cfg, &[], &["stage".into()], &[], at)
        .err()
        .unwrap();
    assert!(
        err.contains("target `stage`") && err.contains("stop window `daily-stop`"),
        "{err}"
    );
    let morning = utc("2026-12-19T07:00:00Z").timestamp();
    assert!(prepare(s, &cfg, &[], &["stage".into()], &[], morning).is_ok());
    let bad = config(&STOPPED.replace("cron(0 19 * * ? *)", "whenever"));
    assert!(bad.check().unwrap_err().contains("daily-stop"));
}

#[test]
fn extend_refuses_an_end_past_a_stop_window() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "ext-stop",
        "carve-stop",
        Duration::from_secs(600),
        Value::Null,
    );
    let plan = lease::read_plan(&run_dir).unwrap();
    let ev = Evidence::open(&run_dir.join("extend")).unwrap();
    let now = chrono::Utc::now();
    let soon = now + chrono::Duration::minutes(90);
    let window = ensaio::visita::stopwindow::StopWindow {
        name: "soon-stop".into(),
        cron: format!("cron({} {} * * ? *)", soon.format("%M"), soon.format("%H")),
        duration: "15m".into(),
        enabled: true,
    };
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None))
        .with_run(&plan.run)
        .with_plan(run_dir.clone(), plan.clone())
        .with_stop_windows(vec![window]);
    let writes = c.writes();
    let e = env
        .extend(&plan, Ask::By(3 * H), 12 * H, false, "alice")
        .unwrap_err();
    assert!(
        matches!(e, ExtendError::Refused(Refusal::StopWindow(_))),
        "{e:?}"
    );
    assert!(e.to_string().contains("soon-stop"), "{e}");
    assert_eq!(c.writes(), writes);
}

const STALE: &str = r"
targets:
  good:
    context: lab-ctx
    tier: development
    namespace: lab
    carve:
      allow: [carve-namespace]
  stale:
    context: stale-ctx
    tier: development
    node: stale
    carve:
      allow: [carve-namespace]
";

#[test]
fn an_unknown_key_under_one_target_disables_only_that_target() {
    let cfg = config(STALE);
    cfg.check().unwrap();
    assert!(cfg.targets.get("good").is_some());
    assert!(cfg.targets.get("stale").is_none());
    let why = cfg.targets.entry("stale").unwrap_err();
    assert!(
        why.contains("target `stale` is disabled") && why.contains("unknown field `node`"),
        "{why}"
    );
    assert!(
        prepare(
            spec(CARVE_NS, ""),
            &cfg,
            &["lab-ctx".into()],
            &["good".into()],
            &[],
            0
        )
        .is_ok()
    );
    let err = prepare(
        spec(CARVE_NS, ""),
        &cfg,
        &["lab-ctx".into()],
        &["stale".into()],
        &[],
        0,
    )
    .err()
    .unwrap();
    assert!(err.contains("disabled") && err.contains("`node`"), "{err}");
    let nested = config(
        "targets:\n  good:\n    context: good-ctx\n    tier: development\n  stale:\n    context: stale-ctx\n    tier: development\n    carve:\n      typo: 1\n",
    );
    assert!(nested.targets.entry("stale").unwrap_err().contains("typo"));
    assert!(nested.targets.get("good").is_some());
}

#[test]
fn a_document_without_unknown_target_keys_loads_every_target() {
    let cfg = config(&STALE.replace("    node: stale\n", ""));
    assert!(cfg.targets.disabled().is_empty());
    assert_eq!(cfg.targets.len(), 2);
    let dir = scratch("cfg-top");
    let p = dir.join("v.yaml");
    std::fs::write(&p, format!("{STALE}leese: {{}}\n")).unwrap();
    assert!(
        VisitaConfig::from_layers(&[
            shikumi::ProgressiveLayer::try_from_config_override(&p).unwrap()
        ])
        .is_err()
    );
}

#[test]
fn the_reaper_watch_waits_for_the_lease_then_gives_up_when_none_was_taken() {
    use ensaio::visita::reap::{Watch, WatchEnd, watch};
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "watch-early",
        "carve-early",
        Duration::from_secs(600),
        Value::Null,
    );
    let st = site(&c, &run_dir);
    let end = watch(
        &st,
        &Watch::Run("carve-unleased".into()),
        Duration::from_millis(5),
        Duration::from_millis(60),
        &|| false,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(
        end,
        WatchEnd::NeverLeased {
            run: "carve-unleased".into()
        }
    );
    assert!(c.get("", "Namespace", "carved").is_some());
}

fn with_reaper(s: &mut VisitaSpec, run: &str) -> ensaio::visita::incluster::InCluster {
    let r = ensaio::visita::incluster::plan_of(
        s,
        &ensaio::visita::incluster::Params {
            run,
            context: "lab-ctx",
            lease_namespace: "lab",
            ttl_secs: 600,
            grace_secs: 300,
            image: "registry.lab.example/ensaio@sha256:00",
            schedule: "*/2 * * * *",
            rules: &[ensaio::visita::incluster::OwnerRule::default()],
        },
    );
    ensaio::visita::incluster::install(s, "lab-ctx", r.clone());
    r
}

#[test]
fn the_in_cluster_reaper_is_placed_owned_by_its_namespace_and_its_inverse_removes_it() {
    let c = seeded();
    let mut s = spec(CARVE_NS, r#"(:place "ns")"#);
    let r = with_reaper(&mut s, "carve-reaper");
    let dir = scratch("incluster");
    let ev = Evidence::open(&dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None)).with_run("carve-reaper");
    let f = s
        .fixtures
        .iter()
        .find(|f| f.name == ensaio::visita::incluster::FIXTURE)
        .unwrap();
    ensaio::EnsaioEnvironment::place_fixture(&env, f).unwrap();
    let home = c
        .get("", "Namespace", &r.plan.home)
        .expect("home namespace");
    let uid = home["metadata"]["uid"].as_str().unwrap().to_string();
    let role = c
        .get("", "ClusterRole", &r.plan.cluster_role)
        .expect("cluster role");
    assert_eq!(role["metadata"]["ownerReferences"][0]["uid"], uid.as_str());
    let binding = c
        .get("", "ClusterRoleBinding", &r.plan.cluster_role)
        .expect("binding");
    assert_eq!(binding["subjects"][0]["namespace"], r.plan.home.as_str());
    let cm = c
        .get(
            &r.plan.home,
            "ConfigMap",
            ensaio::visita::incluster::PLAN_CONFIGMAP,
        )
        .expect("plan configmap");
    let rendered: ensaio::visita::incluster::ReaperPlan =
        serde_json::from_str(cm["data"]["plan.json"].as_str().unwrap()).unwrap();
    assert_eq!(rendered, r.plan);
    assert_eq!(rendered.namespaces, vec!["carved".to_string()]);
    assert!(c.get(&r.plan.home, "CronJob", "ensaio-reaper").is_some());
    ensaio::EnsaioEnvironment::clean_fixture(&env, f).unwrap();
    assert!(c.get("", "Namespace", &r.plan.home).is_none());
    assert_eq!(c.count("ClusterRole"), 0);
    assert_eq!(c.count("ClusterRoleBinding"), 0);
    assert_eq!(c.count("CronJob"), 0);
}

#[test]
fn a_run_places_the_in_cluster_reaper_first_and_undoes_it_last() {
    let c = seeded();
    let mut s = spec(CARVE_NS, r#"(:place "ns")"#);
    with_reaper(&mut s, "carve-run");
    let r = run_on(&c, &s, "incluster-run");
    assert_eq!(
        r.receipt.verdict,
        CertVerdict::Certified,
        "{:#?}",
        r.restore
    );
    assert_eq!(
        r.placed.first().map(String::as_str),
        Some(ensaio::visita::incluster::FIXTURE)
    );
    assert_eq!(
        r.undone.last().map(String::as_str),
        Some(ensaio::visita::incluster::FIXTURE)
    );
    assert_eq!(c.count("ClusterRole"), 0);
}

#[test]
fn an_extend_whose_end_outlives_the_credential_is_refused_before_any_write() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(&c, &s, "credext", "carve-cred", 3 * H, Value::Null);
    let plan = lease::read_plan(&run_dir).unwrap();
    let ev = Evidence::open(&run_dir.join("extend")).unwrap();
    let writes = c.writes();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None))
        .with_run(&plan.run)
        .with_plan(run_dir.clone(), plan.clone())
        .with_credential_gate(Box::new(|end| {
            Some(format!("profile `lab` expires before {end}"))
        }));
    match env.extend(&plan, Ask::By(H), 12 * H, false, "alice") {
        Err(ExtendError::Refused(Refusal::Credential { reason })) => {
            assert!(reason.contains("profile `lab`"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(c.writes(), writes);
    let gate = OperatorEnvironment::new(Operator::new(&c, &ev, None))
        .with_run(&plan.run)
        .with_plan(run_dir.clone(), plan.clone())
        .with_credential_gate(Box::new(|_| None));
    assert!(
        gate.extend(&plan, Ask::By(H), 12 * H, false, "alice")
            .is_ok()
    );
}

fn requesting_env<'a>(
    c: &'a Cluster,
    ev: &'a Evidence,
    run_dir: &std::path::Path,
    honored: bool,
) -> OperatorEnvironment<'a> {
    let plan = lease::read_plan(run_dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(c, ev, None))
        .with_run(&plan.run)
        .with_plan(run_dir.to_path_buf(), plan.clone())
        .with_hold_poll(Duration::from_millis(10));
    env.adopt_lease(plan.lease.clone().unwrap());
    if honored {
        env.with_extend_requests(12 * H, "alice")
    } else {
        env
    }
}

fn request(c: &Cluster, lease_name: &str, raw: &str) {
    let mut objs = c.objects.borrow_mut();
    let l = objs
        .get_mut(&("lab".into(), "Lease".into(), lease_name.into()))
        .unwrap();
    merge(
        l,
        &json!({"metadata": {"annotations": {extend::REQUEST: raw}}}),
    );
}

#[test]
fn an_in_cluster_extend_request_is_granted_and_the_lease_records_the_deadline() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "req-grant",
        "carve-req",
        Duration::from_secs(600),
        Value::Null,
    );
    let ev = Evidence::open(&run_dir.join("req")).unwrap();
    let env = requesting_env(&c, &ev, &run_dir, true);
    let want = lease::micro(chrono::Utc::now() + chrono::Duration::hours(2));
    request(&c, "visita-carve-req", &want);
    let a = env.answer_extend_request().unwrap();
    assert_eq!(a, extend::Answer::Granted(want.clone()));
    let live = c.get("lab", "Lease", "visita-carve-req").unwrap();
    let ann = &live["metadata"]["annotations"];
    assert_eq!(ann[extend::GRANTED], json!(want));
    assert_eq!(ann[extend::ANSWERED], json!(want));
    assert_eq!(ann[extend::DEADLINE], json!(want));
    assert!(ann.get(extend::REFUSED).is_none());
    assert_eq!(extend::read_hold(&run_dir).map(lease::micro), Some(want));
    std::thread::sleep(Duration::from_millis(15));
    assert_eq!(
        env.answer_extend_request(),
        None,
        "an answered request is not answered again"
    );
}

#[test]
fn an_in_cluster_extend_request_past_max_total_is_refused_and_the_reason_recorded() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "req-cap",
        "carve-cap",
        Duration::from_secs(600),
        Value::Null,
    );
    let ev = Evidence::open(&run_dir.join("req")).unwrap();
    let env = requesting_env(&c, &ev, &run_dir, true);
    let hold_before = extend::read_hold(&run_dir);
    let want = lease::micro(chrono::Utc::now() + chrono::Duration::hours(20));
    request(&c, "visita-carve-cap", &want);
    let a = env.answer_extend_request().unwrap();
    let extend::Answer::Refused(why) = a else {
        panic!("granted past the cap: {a:?}")
    };
    assert!(why.contains("extend.maxTotal"), "{why}");
    let live = c.get("lab", "Lease", "visita-carve-cap").unwrap();
    let ann = &live["metadata"]["annotations"];
    assert_eq!(ann[extend::REFUSED], json!(why));
    assert_eq!(ann[extend::ANSWERED], json!(want));
    assert!(ann.get(extend::GRANTED).is_none());
    assert!(ann.get(extend::DEADLINE).is_none());
    assert_eq!(extend::read_hold(&run_dir), hold_before);
}

#[test]
fn an_in_cluster_extend_request_that_is_not_a_time_is_refused_by_name() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "req-bad",
        "carve-bad",
        Duration::from_secs(600),
        Value::Null,
    );
    let ev = Evidence::open(&run_dir.join("req")).unwrap();
    let env = requesting_env(&c, &ev, &run_dir, true);
    request(&c, "visita-carve-bad", "tomorrow");
    let a = env.answer_extend_request().unwrap();
    assert!(
        matches!(&a, extend::Answer::Refused(w) if w.contains(extend::REQUEST) && w.contains("RFC3339")),
        "{a:?}"
    );
}

#[test]
fn an_in_cluster_extend_request_across_a_stop_window_is_refused() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "req-stop",
        "carve-rstop",
        Duration::from_secs(600),
        Value::Null,
    );
    let ev = Evidence::open(&run_dir.join("req")).unwrap();
    let soon = chrono::Utc::now() + chrono::Duration::minutes(90);
    let env = requesting_env(&c, &ev, &run_dir, true).with_stop_windows(vec![
        ensaio::visita::stopwindow::StopWindow {
            name: "soon-stop".into(),
            cron: format!("cron({} {} * * ? *)", soon.format("%M"), soon.format("%H")),
            duration: "15m".into(),
            enabled: true,
        },
    ]);
    request(
        &c,
        "visita-carve-rstop",
        &lease::micro(chrono::Utc::now() + chrono::Duration::hours(3)),
    );
    let a = env.answer_extend_request().unwrap();
    assert!(
        matches!(&a, extend::Answer::Refused(w) if w.contains("soon-stop")),
        "{a:?}"
    );
}

#[test]
fn extend_requests_configured_off_leave_the_request_unanswered() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "req-off",
        "carve-off",
        Duration::from_secs(600),
        Value::Null,
    );
    let ev = Evidence::open(&run_dir.join("req")).unwrap();
    let env = requesting_env(&c, &ev, &run_dir, false);
    request(
        &c,
        "visita-carve-off",
        &lease::micro(chrono::Utc::now() + chrono::Duration::hours(2)),
    );
    let writes = c.writes();
    assert_eq!(env.answer_extend_request(), None);
    let live = c.get("lab", "Lease", "visita-carve-off").unwrap();
    assert!(
        live["metadata"]["annotations"]
            .get(extend::ANSWERED)
            .is_none()
    );
    assert_eq!(c.writes(), writes);
    let on = config(REGISTRY);
    assert!(on.extend.requests.enabled);
    let off = config(&format!(
        "{REGISTRY}extend:\n  requests:\n    enabled: false\n"
    ));
    assert!(!off.extend.requests.enabled);
}

struct Requesting<'a> {
    inner: &'a Cluster,
    until: String,
}

impl Runner for Requesting<'_> {
    fn run(&self, argv: &[String]) -> Exec {
        let e = self.inner.run(argv);
        if argv.get(5).map(String::as_str) == Some("create") && argv[4] == "lab" {
            let names: Vec<String> = self
                .inner
                .objects
                .borrow()
                .keys()
                .filter(|(_, k, _)| k == "Lease")
                .map(|(_, _, n)| n.clone())
                .collect();
            for n in names {
                request(self.inner, &n, &self.until);
            }
        }
        e
    }
}

#[test]
fn a_running_wait_holds_to_a_granted_in_cluster_request() {
    let c = seeded();
    let until = chrono::Utc::now() + chrono::Duration::milliseconds(1500);
    let r = Requesting {
        inner: &c,
        until: lease::micro(until),
    };
    let s = spec(CARVE_NS, r#"(:place "ns") (:wait "200ms")"#);
    let run_dir = lease::run_dir(&scratch("req-run"), "carve-reqrun");
    let ev = Evidence::open(&run_dir).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&r, &ev, None))
        .with_run("carve-reqrun")
        .with_lease(
            lease_req(&s, "alice", "carve-reqrun", Duration::from_secs(600))
                .in_force(extend::REQUESTS, "enabled"),
        )
        .with_plan(run_dir.clone(), plan_for(&s, "carve-reqrun", Value::Null))
        .with_hold_poll(Duration::from_millis(20))
        .with_extend_requests(12 * H, "alice");
    let report = run(&s, &env).unwrap();
    assert_eq!(
        report.receipt.verdict,
        CertVerdict::Certified,
        "{:#?}",
        report.restore
    );
    assert!(chrono::Utc::now() >= until);
    let wait = report
        .steps
        .iter()
        .find(|x| x.step == "wait 200ms")
        .unwrap();
    assert!(
        wait.outcome.starts_with("ok, extended to"),
        "{}",
        wait.outcome
    );
}

#[test]
fn the_lease_records_the_extend_policy_in_force() {
    let s = spec(CARVE_NS, "");
    let o = lease_req(&s, "alice", "carve-r1", Duration::from_secs(60))
        .in_force(extend::REQUESTS, "enabled")
        .in_force(extend::MAX_TOTAL, "12h")
        .object(chrono::Utc::now());
    assert_eq!(o["metadata"]["annotations"][extend::REQUESTS], "enabled");
    assert_eq!(o["metadata"]["annotations"][extend::MAX_TOTAL], "12h");
    assert!(o["metadata"]["annotations"].get(lease::PARAMS).is_none());
}

struct Elsewhere<'a> {
    c: &'a Cluster,
    run_dir: PathBuf,
    fire: RefCell<Option<Box<dyn FnOnce(&Cluster, &std::path::Path)>>>,
}

impl Runner for Elsewhere<'_> {
    fn run(&self, argv: &[String]) -> Exec {
        if extend::read_hold(&self.run_dir).is_some()
            && let Some(f) = self.fire.borrow_mut().take()
        {
            f(self.c, &self.run_dir);
        }
        self.c.run(argv)
    }
}

fn copied_plan(run_dir: &std::path::Path, tag: &str) -> PathBuf {
    let plan = lease::read_plan(run_dir).unwrap();
    let other = lease::run_dir(&scratch(tag), &plan.run);
    lease::write_plan(&other, &plan).unwrap();
    other
}

fn followed_run(
    tag: &str,
    run_id: &str,
    cap: Duration,
    fire: Box<dyn FnOnce(&Cluster, &std::path::Path)>,
) -> (
    Cluster,
    PathBuf,
    ensaio::visita::VisitaReport,
    chrono::DateTime<chrono::Utc>,
) {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns") (:wait "300ms")"#);
    let run_dir = lease::run_dir(&scratch(tag), run_id);
    let started = chrono::Utc::now();
    let report = {
        let r = Elsewhere {
            c: &c,
            run_dir: run_dir.clone(),
            fire: RefCell::new(Some(fire)),
        };
        let ev = Evidence::open(&run_dir).unwrap();
        let env = OperatorEnvironment::new(Operator::new(&r, &ev, None))
            .with_run(run_id)
            .with_lease(lease_req(&s, "alice", run_id, Duration::from_secs(1)))
            .with_plan(run_dir.clone(), plan_for(&s, run_id, Value::Null))
            .with_deadline_follow(cap, "alice")
            .with_hold_poll(Duration::from_millis(20));
        run(&s, &env).unwrap()
    };
    (c, run_dir, report, started)
}

fn held_patch_of(run_dir: &std::path::Path) -> Value {
    let line = mutation(run_dir, "extend:deadline:held");
    let argv = line["argv"].as_array().unwrap();
    let i = argv.iter().position(|a| a == "-p").unwrap();
    serde_json::from_str(argv[i + 1].as_str().unwrap()).unwrap()
}

#[test]
fn a_running_wait_holds_until_a_deadline_granted_on_the_lease_from_another_machine() {
    let until = std::rc::Rc::new(RefCell::new(String::new()));
    let seen = until.clone();
    let (c, run_dir, r, _) = followed_run(
        "follow",
        "carve-follow",
        12 * H,
        Box::new(move |c, run_dir| {
            let laptop = copied_plan(run_dir, "laptop");
            let t = chrono::Utc::now() + chrono::Duration::milliseconds(2500);
            let rep = extend_run(c, &laptop, Ask::Until(t), 12 * H, false).unwrap();
            *seen.borrow_mut() = rep.until;
        }),
    );
    let until = until.borrow().clone();
    assert!(!until.is_empty(), "the remote extend never fired");
    assert_eq!(
        r.receipt.verdict,
        CertVerdict::Certified,
        "{:#?}",
        r.restore
    );
    let t = chrono::DateTime::parse_from_rfc3339(&until).unwrap();
    assert!(
        chrono::Utc::now() >= t,
        "the wait undid before the granted {until}"
    );
    let wait = r.steps.iter().find(|x| x.step == "wait 300ms").unwrap();
    assert!(
        wait.outcome.starts_with("ok, extended to"),
        "{}",
        wait.outcome
    );
    let p = held_patch_of(&run_dir);
    assert_eq!(p["metadata"]["annotations"][extend::HELD], until);
    assert!(p["metadata"]["annotations"][extend::HELD_REFUSED].is_null());
    assert_eq!(c.count("Lease"), 0);
}

#[test]
fn a_deadline_the_running_wait_refuses_never_extends_it() {
    let (_, run_dir, r, started) = followed_run(
        "follow-refused",
        "carve-follow-no",
        H,
        Box::new(|c, _| {
            let mut l = c.get("lab", "Lease", "visita-carve-follow-no").unwrap();
            l["metadata"]["annotations"][extend::DEADLINE] = json!(lease::micro(
                chrono::Utc::now() + chrono::Duration::hours(2)
            ));
            c.put("lab", l);
        }),
    );
    assert!(
        chrono::Utc::now() - started < chrono::Duration::seconds(5),
        "a refused deadline held the wait"
    );
    let wait = r.steps.iter().find(|x| x.step == "wait 300ms").unwrap();
    assert_eq!(wait.outcome, "ok");
    let p = held_patch_of(&run_dir);
    let why = p["metadata"]["annotations"][extend::HELD_REFUSED]
        .as_str()
        .unwrap();
    assert!(why.contains("extend.maxTotal"), "{why}");
}

#[test]
fn extend_reports_whether_a_live_holder_honoured_the_deadline() {
    let c = seeded();
    let s = spec(CARVE_NS, r#"(:place "ns")"#);
    let run_dir = held_run(
        &c,
        &s,
        "ack",
        "carve-ack",
        Duration::from_secs(600),
        Value::Null,
    );
    let r = extend_run(&c, &run_dir, Ask::By(H), 12 * H, false).unwrap();
    let plan = lease::read_plan(&run_dir).unwrap();
    let ev = Evidence::open(&run_dir.join("ack")).unwrap();
    let env = OperatorEnvironment::new(Operator::new(&c, &ev, None))
        .with_plan(run_dir.clone(), plan.clone());
    let poll = Duration::from_millis(10);
    let wait = Duration::from_millis(60);
    assert!(matches!(
        env.await_holder(&plan, &r.until, wait, poll),
        extend::HolderAck::NoLiveHolder { .. }
    ));
    let mut l = c.get("lab", "Lease", "visita-carve-ack").unwrap();
    l["metadata"]["annotations"][extend::HELD] = json!("2000-01-01T00:00:00.000000Z");
    c.put("lab", l.clone());
    assert!(matches!(
        env.await_holder(&plan, &r.until, wait, poll),
        extend::HolderAck::NoLiveHolder { .. }
    ));
    l["metadata"]["annotations"][extend::HELD] = json!(r.until);
    c.put("lab", l.clone());
    assert_eq!(
        env.await_holder(&plan, &r.until, wait, poll),
        extend::HolderAck::HeldByRunningWait {
            until: r.until.clone()
        }
    );
    l["metadata"]["annotations"][extend::HELD_REFUSED] = json!("refused: stop window");
    c.put("lab", l);
    assert!(matches!(
        env.await_holder(&plan, &r.until, wait, poll),
        extend::HolderAck::RefusedByRunningWait { .. }
    ));
}

#[test]
fn an_extend_allowed_past_node_expiry_says_so_on_the_lease_for_the_running_wait() {
    let now = chrono::Utc::now();
    let until = now + chrono::Duration::hours(1);
    let live = json!({});
    let allowed = extend::lease_patch(until, now, lease::Renewal::Fixed, &live, true);
    assert_eq!(
        allowed["metadata"]["annotations"][extend::ALLOW_NODE_EXPIRY],
        "true"
    );
    let strict = extend::lease_patch(until, now, lease::Renewal::Fixed, &live, false);
    assert!(strict["metadata"]["annotations"][extend::ALLOW_NODE_EXPIRY].is_null());
    assert!(extend::allows_node_expiry(&allowed));
    assert!(!extend::allows_node_expiry(&strict));
}
