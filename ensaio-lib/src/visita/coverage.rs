use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use super::carve::RUN_LABEL;
use super::chaos::{NODEPOOL_LABEL, selector_matches};
use super::config::CoveragePolicy;
use super::snapshot::glob;
use super::spec::{Action, Selection, VisitaSpec};

pub const RUN_VALUE: &str = "<run>";

const KINDS: &[(&str, &str, &str, bool, &[&str])] = &[
    ("Pod", "pods", "", true, &["po"]),
    ("Service", "services", "", true, &["svc"]),
    ("ConfigMap", "configmaps", "", true, &["cm"]),
    ("Secret", "secrets", "", true, &[]),
    ("ServiceAccount", "serviceaccounts", "", true, &["sa"]),
    ("Endpoints", "endpoints", "", true, &["ep"]),
    (
        "PersistentVolumeClaim",
        "persistentvolumeclaims",
        "",
        true,
        &["pvc"],
    ),
    ("PersistentVolume", "persistentvolumes", "", false, &["pv"]),
    ("Namespace", "namespaces", "", false, &["ns"]),
    ("Node", "nodes", "", false, &["no"]),
    ("ResourceQuota", "resourcequotas", "", true, &["quota"]),
    ("LimitRange", "limitranges", "", true, &["limits"]),
    ("Deployment", "deployments", "apps", true, &["deploy"]),
    ("StatefulSet", "statefulsets", "apps", true, &["sts"]),
    ("DaemonSet", "daemonsets", "apps", true, &["ds"]),
    ("ReplicaSet", "replicasets", "apps", true, &["rs"]),
    ("Job", "jobs", "batch", true, &[]),
    ("CronJob", "cronjobs", "batch", true, &["cj"]),
    (
        "HorizontalPodAutoscaler",
        "horizontalpodautoscalers",
        "autoscaling",
        true,
        &["hpa"],
    ),
    (
        "PodDisruptionBudget",
        "poddisruptionbudgets",
        "policy",
        true,
        &["pdb"],
    ),
    (
        "NetworkPolicy",
        "networkpolicies",
        "networking.k8s.io",
        true,
        &["netpol"],
    ),
    ("Ingress", "ingresses", "networking.k8s.io", true, &["ing"]),
    ("Role", "roles", "rbac.authorization.k8s.io", true, &[]),
    (
        "RoleBinding",
        "rolebindings",
        "rbac.authorization.k8s.io",
        true,
        &[],
    ),
    (
        "ClusterRole",
        "clusterroles",
        "rbac.authorization.k8s.io",
        false,
        &[],
    ),
    (
        "ClusterRoleBinding",
        "clusterrolebindings",
        "rbac.authorization.k8s.io",
        false,
        &[],
    ),
    (
        "StorageClass",
        "storageclasses",
        "storage.k8s.io",
        false,
        &["sc"],
    ),
    (
        "PriorityClass",
        "priorityclasses",
        "scheduling.k8s.io",
        false,
        &["pc"],
    ),
    ("Lease", "leases", "coordination.k8s.io", true, &[]),
    (
        "CustomResourceDefinition",
        "customresourcedefinitions",
        "apiextensions.k8s.io",
        false,
        &["crd", "crds"],
    ),
    (
        "MutatingWebhookConfiguration",
        "mutatingwebhookconfigurations",
        "admissionregistration.k8s.io",
        false,
        &[],
    ),
    (
        "ValidatingWebhookConfiguration",
        "validatingwebhookconfigurations",
        "admissionregistration.k8s.io",
        false,
        &[],
    ),
    ("NodePool", "nodepools", "karpenter.sh", false, &[]),
    ("NodeClaim", "nodeclaims", "karpenter.sh", false, &[]),
    ("Application", "applications", "argoproj.io", true, &[]),
    (
        "ApplicationSet",
        "applicationsets",
        "argoproj.io",
        true,
        &[],
    ),
];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Kind {
    pub kind: String,
    pub plural: String,
    pub group: String,
    pub namespaced: bool,
}

fn plural_of(word: &str) -> String {
    let w = word.to_ascii_lowercase();
    if w.ends_with("chaos") || (w.ends_with('s') && !w.ends_with("ss")) {
        w
    } else if let Some(stem) = w.strip_suffix('y') {
        format!("{stem}ies")
    } else if ["ss", "x", "ch", "sh"].iter().any(|s| w.ends_with(s)) {
        format!("{w}es")
    } else {
        format!("{w}s")
    }
}

fn row(
    name: &str,
) -> Option<&'static (
    &'static str,
    &'static str,
    &'static str,
    bool,
    &'static [&'static str],
)> {
    let n = name.to_ascii_lowercase();
    KINDS.iter().find(|(k, p, _, _, short)| {
        k.eq_ignore_ascii_case(&n) || *p == n || short.contains(&n.as_str())
    })
}

impl Kind {
    #[must_use]
    pub fn of(kind: &str, api_version: &str) -> Self {
        let group = api_version.split_once('/').map_or("", |(g, _)| g);
        match row(kind).filter(|r| r.2 == group) {
            Some((k, p, g, ns, _)) => Self {
                kind: (*k).into(),
                plural: (*p).into(),
                group: (*g).into(),
                namespaced: *ns,
            },
            None => Self {
                kind: kind.into(),
                plural: plural_of(kind),
                group: group.into(),
                namespaced: true,
            },
        }
    }

    #[must_use]
    pub fn of_resource(resource: &str) -> Self {
        let (name, group) = split_resource(resource);
        match row(&name).filter(|r| group.as_deref().is_none_or(|g| g == r.2)) {
            Some((k, p, g, ns, _)) => Self {
                kind: (*k).into(),
                plural: (*p).into(),
                group: (*g).into(),
                namespaced: *ns,
            },
            None => Self {
                kind: name.clone(),
                plural: plural_of(&name),
                group: group.unwrap_or_default(),
                namespaced: true,
            },
        }
    }

    #[must_use]
    pub fn resource(&self) -> String {
        if self.group.is_empty() {
            self.plural.clone()
        } else {
            format!("{}.{}", self.plural, self.group)
        }
    }

    #[must_use]
    pub fn selected_by(&self, word: &str) -> bool {
        let (name, group) = split_resource(word);
        let named = name == self.plural
            || name.eq_ignore_ascii_case(&self.kind)
            || row(&name).is_some_and(|r| r.1 == self.plural && r.2 == self.group);
        named && group.is_none_or(|g| g == self.group)
    }
}

fn split_resource(word: &str) -> (String, Option<String>) {
    let w = word.trim().to_ascii_lowercase();
    match w.split_once('.') {
        None => (w, None),
        Some((name, rest)) => {
            let group = match rest.split_once('.') {
                Some((v, g))
                    if v.starts_with('v') && v[1..].starts_with(|c: char| c.is_ascii_digit()) =>
                {
                    g
                }
                _ => rest,
            };
            (name.to_string(), Some(group.to_string()))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    Creates,
    Causes(String),
    Changes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Footprint {
    pub fixture: String,
    pub reach: Reach,
    pub context: String,
    pub namespace: Option<String>,
    pub kind: Kind,
    pub name: Option<String>,
    pub labels: Option<BTreeMap<String, String>>,
}

fn run_labels(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut m: BTreeMap<String, String> = extra
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    m.insert(RUN_LABEL.into(), RUN_VALUE.into());
    m
}

fn labels_of(v: Option<&Value>) -> BTreeMap<String, String> {
    v.and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn provisions(claim_spec: Option<&Value>) -> bool {
    let class = claim_spec.and_then(|s| s.get("storageClassName"));
    let bound = claim_spec
        .and_then(|s| s.get("volumeName"))
        .and_then(Value::as_str)
        .is_some_and(|v| !v.is_empty());
    !bound && class.and_then(Value::as_str) != Some("")
}

struct Ctx<'a> {
    fixture: &'a str,
    context: &'a str,
    out: Vec<Footprint>,
}

impl Ctx<'_> {
    fn push(
        &mut self,
        reach: Reach,
        kind: Kind,
        namespace: &str,
        name: Option<&str>,
        labels: Option<BTreeMap<String, String>>,
    ) {
        let namespace = kind.namespaced.then(|| namespace.to_string());
        self.out.push(Footprint {
            fixture: self.fixture.to_string(),
            reach,
            context: self.context.to_string(),
            namespace,
            kind,
            name: name.map(str::to_string),
            labels,
        });
    }

    fn manifest(&mut self, objects: &[Value], namespace: &str, add_run: bool) {
        for o in objects {
            let text = |p: &str| o.pointer(p).and_then(Value::as_str).unwrap_or_default();
            let kind = Kind::of(text("/kind"), text("/apiVersion"));
            let mut labels = labels_of(o.pointer("/metadata/labels"));
            if add_run {
                labels.insert(RUN_LABEL.into(), RUN_VALUE.into());
            }
            let name = text("/metadata/name");
            let source = format!("{}/{name}", kind.kind);
            match kind.kind.as_str() {
                "PersistentVolumeClaim" if provisions(o.get("spec")) => {
                    self.push(
                        Reach::Causes(format!("provisioned for {source}")),
                        Kind::of("PersistentVolume", "v1"),
                        namespace,
                        None,
                        Some(BTreeMap::new()),
                    );
                }
                "StatefulSet" => {
                    let selector = labels_of(o.pointer("/spec/selector/matchLabels"));
                    for t in o
                        .pointer("/spec/volumeClaimTemplates")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        let mut l = labels_of(t.pointer("/metadata/labels"));
                        l.extend(selector.clone());
                        self.push(
                            Reach::Causes(format!("a volumeClaimTemplate of {source}")),
                            Kind::of("PersistentVolumeClaim", "v1"),
                            namespace,
                            None,
                            Some(l),
                        );
                        if provisions(t.get("spec")) {
                            self.push(
                                Reach::Causes(format!("provisioned for a claim of {source}")),
                                Kind::of("PersistentVolume", "v1"),
                                namespace,
                                None,
                                Some(BTreeMap::new()),
                            );
                        }
                    }
                }
                _ => {}
            }
            self.push(Reach::Creates, kind, namespace, Some(name), Some(labels));
        }
    }
}

fn read_objects(file: Option<&str>, yaml: Option<&str>, namespace: &str) -> Vec<Value> {
    super::manifest::source(file, yaml)
        .and_then(|t| super::manifest::objects(&t, namespace))
        .unwrap_or_default()
}

#[must_use]
pub fn footprints(spec: &VisitaSpec) -> Vec<Footprint> {
    let mut all = Vec::new();
    for f in &spec.fixtures {
        let Some(a) = &f.action else { continue };
        let context = a.contexts().first().copied().unwrap_or_default();
        let mut c = Ctx {
            fixture: &f.name,
            context,
            out: Vec::new(),
        };
        footprint(a, &mut c);
        all.extend(c.out);
    }
    all
}

fn footprint(a: &Action, c: &mut Ctx<'_>) {
    let run = Some(run_labels(&[]));
    match a {
        Action::CarveNamespace {
            name,
            quota,
            limit_default,
            limit_default_request,
            ..
        } => {
            c.push(
                Reach::Creates,
                Kind::of("Namespace", "v1"),
                name,
                Some(name),
                run.clone(),
            );
            if !quota.is_empty() {
                c.push(
                    Reach::Creates,
                    Kind::of("ResourceQuota", "v1"),
                    name,
                    Some("ensaio-carve"),
                    run.clone(),
                );
            }
            if !limit_default.is_empty() || !limit_default_request.is_empty() {
                c.push(
                    Reach::Creates,
                    Kind::of("LimitRange", "v1"),
                    name,
                    Some("ensaio-carve"),
                    run,
                );
            }
        }
        Action::Fence {
            namespace,
            egress,
            ingress,
            ..
        } => {
            let np = Kind::of("NetworkPolicy", "networking.k8s.io/v1");
            c.push(
                Reach::Creates,
                np.clone(),
                namespace,
                Some("ensaio-fence-deny"),
                run.clone(),
            );
            if !egress.is_empty() {
                c.push(
                    Reach::Creates,
                    np.clone(),
                    namespace,
                    Some("ensaio-fence-egress"),
                    run.clone(),
                );
            }
            if !ingress.is_empty() {
                c.push(
                    Reach::Creates,
                    np,
                    namespace,
                    Some("ensaio-fence-ingress"),
                    run,
                );
            }
        }
        Action::CarveNode { .. } => {
            c.push(Reach::Changes, Kind::of("Node", "v1"), "", None, None);
        }
        Action::CarveNodepool {
            name,
            label_key,
            label_value,
            warm_up,
            ..
        } => {
            c.push(
                Reach::Creates,
                Kind::of("NodePool", "karpenter.sh/v1"),
                "",
                Some(name),
                run.clone(),
            );
            let launched = run_labels(&[(label_key, label_value), (NODEPOOL_LABEL, name)]);
            let why = format!("launched by NodePool/{name}");
            c.push(
                Reach::Causes(why.clone()),
                Kind::of("NodeClaim", "karpenter.sh/v1"),
                "",
                None,
                Some(launched.clone()),
            );
            c.push(
                Reach::Causes(why),
                Kind::of("Node", "v1"),
                "",
                None,
                Some(launched),
            );
            if let Some(w) = warm_up {
                let dep = format!("ensaio-warm-{name}");
                c.push(
                    Reach::Creates,
                    Kind::of("Deployment", "apps/v1"),
                    &w.namespace,
                    Some(&dep),
                    run,
                );
            }
        }
        Action::ChaosEngine {
            namespace,
            manifest,
            ..
        } => {
            c.push(
                Reach::Creates,
                Kind::of("Namespace", "v1"),
                namespace,
                Some(namespace),
                run.clone(),
            );
            c.push(
                Reach::Creates,
                Kind::of("CustomResourceDefinition", "apiextensions.k8s.io/v1"),
                namespace,
                None,
                run,
            );
            let objects = read_objects(manifest.as_deref(), None, namespace);
            c.manifest(&objects, namespace, true);
        }
        Action::PodChaos { scope, .. }
        | Action::NetworkChaos { scope, .. }
        | Action::IoChaos { scope, .. }
        | Action::TimeChaos { scope, .. }
        | Action::StressChaos { scope, .. } => {
            let kind = match a {
                Action::PodChaos { .. } => "PodChaos",
                Action::NetworkChaos { .. } => "NetworkChaos",
                Action::IoChaos { .. } => "IOChaos",
                Action::TimeChaos { .. } => "TimeChaos",
                _ => "StressChaos",
            };
            c.push(
                Reach::Creates,
                Kind::of(kind, &format!("{}/v1alpha1", super::chaos::CHAOS_GROUP)),
                &scope.namespace,
                None,
                run,
            );
        }
        Action::Partition {
            namespace,
            peer_namespace,
            ..
        } => {
            let np = Kind::of("NetworkPolicy", "networking.k8s.io/v1");
            c.push(Reach::Creates, np.clone(), namespace, None, run.clone());
            if let Some(p) = peer_namespace.as_ref().filter(|p| *p != namespace) {
                c.push(Reach::Creates, np, p, None, run);
            }
        }
        Action::ApplyManifest {
            namespace,
            file,
            yaml,
            ..
        } => {
            let objects = read_objects(file.as_deref(), yaml.as_deref(), namespace);
            c.manifest(&objects, namespace, false);
        }
        Action::Annotate {
            namespace,
            resource,
            name,
            ..
        }
        | Action::Patch {
            namespace,
            resource,
            name,
            ..
        } => c.push(
            Reach::Changes,
            Kind::of_resource(resource),
            namespace,
            Some(name),
            None,
        ),
        Action::ResizePod { namespace, pod, .. } => {
            c.push(
                Reach::Changes,
                Kind::of("Pod", "v1"),
                namespace,
                Some(pod),
                None,
            );
        }
        Action::ArgocdPause {
            namespace,
            application,
            ..
        } => c.push(
            Reach::Changes,
            Kind::of("Application", "argoproj.io/v1alpha1"),
            namespace,
            Some(application),
            None,
        ),
        Action::DispatchWorkflow { .. }
        | Action::ArgoSync { .. }
        | Action::RolloutRestart { .. }
        | Action::RabbitmqCloseConnections { .. }
        | Action::Exec { .. }
        | Action::DeleteRunnerPod { .. }
        | Action::DeletePod { .. }
        | Action::FillDisk { .. }
        | Action::Signal { .. }
        | Action::AwsFis { .. }
        | Action::Ec2ForceStop { .. }
        | Action::InClusterReaper { .. } => {}
    }
}

fn selector_value(selector: &str) -> Option<Value> {
    let mut terms = Vec::new();
    let mut depth = 0usize;
    let mut cur = String::new();
    for ch in selector.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                terms.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(ch);
    }
    terms.push(cur);
    let mut exprs = Vec::new();
    for t in terms.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
        let set = |rest: &str| -> Option<Vec<String>> {
            let inner = rest.trim().strip_prefix('(')?.strip_suffix(')')?;
            Some(inner.split(',').map(|v| v.trim().to_string()).collect())
        };
        let e = if let Some(k) = t.strip_prefix('!') {
            json!({"key": k.trim(), "operator": "DoesNotExist"})
        } else if let Some((k, v)) = t.split_once("!=") {
            json!({"key": k.trim(), "operator": "NotIn", "values": [v.trim()]})
        } else if let Some((k, v)) = t.split_once("==").or_else(|| t.split_once('=')) {
            json!({"key": k.trim(), "operator": "In", "values": [v.trim()]})
        } else if let Some((k, rest)) = t.split_once(" notin ") {
            json!({"key": k.trim(), "operator": "NotIn", "values": set(rest)?})
        } else if let Some((k, rest)) = t.split_once(" in ") {
            json!({"key": k.trim(), "operator": "In", "values": set(rest)?})
        } else if t
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
        {
            json!({"key": t, "operator": "Exists"})
        } else {
            return None;
        };
        exprs.push(e);
    }
    Some(json!({"matchExpressions": exprs}))
}

fn admits(sel: &Selection, fp: &Footprint) -> bool {
    let names = sel.names.is_empty()
        || fp
            .name
            .as_deref()
            .is_some_and(|n| sel.names.iter().any(|p| glob(p, n)));
    let labels = match (&sel.selector, &fp.labels) {
        (None, _) | (Some(_), None) => true,
        (Some(s), Some(l)) => selector_value(s).is_none_or(|v| selector_matches(&v, &json!(l))),
    };
    names && labels
}

fn reaches(sel: &Selection, fp: &Footprint) -> bool {
    sel.context == fp.context
        && sel.kinds.iter().any(|k| fp.kind.selected_by(k))
        && fp.namespace.as_ref().is_none_or(|ns| *ns == sel.namespace)
}

#[must_use]
pub fn uncovered(spec: &VisitaSpec) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for fp in footprints(spec) {
        let reaching: Vec<&Selection> = spec
            .natural_state
            .iter()
            .filter(|s| reaches(s, &fp))
            .collect();
        if reaching.iter().any(|s| admits(s, &fp)) {
            continue;
        }
        let resource = fp.kind.resource();
        let place = fp.namespace.as_ref().map_or_else(
            || format!("{} (cluster-scoped)", fp.context),
            |ns| format!("{}/{ns}", fp.context),
        );
        if !seen.insert((fp.fixture.clone(), resource.clone(), place.clone())) {
            continue;
        }
        let verb = match &fp.reach {
            Reach::Creates => "creates".to_string(),
            Reach::Causes(why) => format!("causes ({why})"),
            Reach::Changes => "changes".to_string(),
        };
        let excluded = if reaching.is_empty() {
            String::new()
        } else if matches!(fp.reach, Reach::Causes(_)) {
            "; the selection over it filters by :names or :selector, which an object the trial causes cannot be known to carry".to_string()
        } else {
            "; the selection over it excludes it by :names or :selector".to_string()
        };
        let ns = fp.namespace.as_deref().unwrap_or("default");
        out.push(format!(
            "fixture `{}` {verb} {resource} in {place}, which no :natural-state selection captures{excluded}: add (:context \"{}\" :namespace \"{ns}\" :kinds (\"{resource}\"))",
            fp.fixture, fp.context
        ));
    }
    out
}

#[must_use]
pub fn gate(spec: &VisitaSpec, policy: &CoveragePolicy) -> Vec<String> {
    if !policy.enabled {
        return Vec::new();
    }
    match spec.coverage_waiver.as_deref() {
        Some(why) if why.trim().is_empty() => {
            return vec![":coverage-waiver needs a reason".into()];
        }
        Some(_) => return Vec::new(),
        None => {}
    }
    let mut out = uncovered(spec);
    if !out.is_empty() {
        out.push(
            "the restore diff sees only what :natural-state selects, so a kind left behind outside it reads as restored; select every kind above, or say :coverage-waiver \"<why>\"; coverage.enabled false in visita.yaml turns this gate off".into(),
        );
    }
    out
}
