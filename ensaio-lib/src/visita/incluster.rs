use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::extend::DEADLINE;
use super::lease;
use super::spec::{Action, VisitaSpec};

pub const FIXTURE: &str = "in-cluster-reaper";
pub const NAME: &str = "ensaio-reaper";
pub const PLAN_CONFIGMAP: &str = "ensaio-reaper-plan";
pub const PLAN_KEY: &str = "plan.json";
pub const MOUNT: &str = "/etc/ensaio-reaper";
pub const OWNED_STEP: &str = "owned";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct OwnerRule {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub value_prefixes: Vec<String>,
}

impl Default for OwnerRule {
    fn default() -> Self {
        Self {
            kind: "Environment".into(),
            label: None,
            value_prefixes: vec![String::new(), "env-".into()],
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub struct Owner {
    pub label: String,
    pub values: Vec<String>,
}

impl Owner {
    #[must_use]
    pub fn selector(&self) -> String {
        format!("{} in ({})", self.label, self.values.join(","))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LeaseName {
    pub namespace: String,
    pub name: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReaperPlan {
    pub run: String,
    pub lease: LeaseName,
    pub ttl_secs: u64,
    pub grace_secs: u64,
    pub home: String,
    pub cluster_role: String,
    #[serde(default)]
    pub nodepools: Vec<String>,
    #[serde(default)]
    pub namespaces: Vec<String>,
    #[serde(default)]
    pub owners: Vec<Owner>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InCluster {
    pub plan: ReaperPlan,
    pub image: String,
    pub schedule: String,
}

#[must_use]
pub fn bounded(prefix: &str, run: &str) -> String {
    let mut n = format!("{prefix}-{run}");
    n.truncate(63);
    n.trim_end_matches('-').to_string()
}

fn owner_label(rule: &OwnerRule, api_version: &str) -> Option<String> {
    if let Some(l) = &rule.label {
        return Some(l.clone());
    }
    let (group, _) = api_version.split_once('/')?;
    Some(format!("{group}/{}", rule.kind.to_ascii_lowercase()))
}

fn manifest_objects(a: &Action) -> Vec<Value> {
    let Action::ApplyManifest {
        file,
        yaml,
        namespace,
        ..
    } = a
    else {
        return Vec::new();
    };
    super::manifest::source(file.as_deref(), yaml.as_deref())
        .and_then(|t| super::manifest::objects(&t, namespace))
        .unwrap_or_default()
}

#[must_use]
pub fn owners(spec: &VisitaSpec, context: &str, rules: &[OwnerRule]) -> Vec<Owner> {
    let mut by_label: std::collections::BTreeMap<String, BTreeSet<String>> =
        std::collections::BTreeMap::new();
    for a in spec.fixtures.iter().filter_map(|f| f.action.as_ref()) {
        if !a.contexts().contains(&context) {
            continue;
        }
        for o in manifest_objects(a) {
            let kind = o.get("kind").and_then(Value::as_str).unwrap_or_default();
            let api = o.get("apiVersion").and_then(Value::as_str).unwrap_or_default();
            let Some(name) = o.pointer("/metadata/name").and_then(Value::as_str) else {
                continue;
            };
            for rule in rules.iter().filter(|r| r.kind == kind) {
                let Some(label) = owner_label(rule, api) else {
                    continue;
                };
                let values = by_label.entry(label).or_default();
                for p in &rule.value_prefixes {
                    values.insert(format!("{p}{name}"));
                }
            }
        }
    }
    by_label
        .into_iter()
        .map(|(label, values)| Owner {
            label,
            values: values.into_iter().collect(),
        })
        .collect()
}

pub struct Params<'a> {
    pub run: &'a str,
    pub context: &'a str,
    pub lease_namespace: &'a str,
    pub ttl_secs: u64,
    pub grace_secs: u64,
    pub image: &'a str,
    pub schedule: &'a str,
    pub rules: &'a [OwnerRule],
}

#[must_use]
pub fn plan_of(spec: &VisitaSpec, p: &Params<'_>) -> InCluster {
    let mut nodepools = BTreeSet::new();
    let mut namespaces = BTreeSet::new();
    for a in spec.fixtures.iter().filter_map(|f| f.action.as_ref()) {
        match a {
            Action::CarveNodepool { context, name, .. } if context == p.context => {
                nodepools.insert(name.clone());
            }
            Action::CarveNamespace { context, name, .. } if context == p.context => {
                namespaces.insert(name.clone());
            }
            _ => {}
        }
    }
    let home = bounded(NAME, p.run);
    InCluster {
        plan: ReaperPlan {
            run: p.run.into(),
            lease: LeaseName {
                namespace: p.lease_namespace.into(),
                name: lease::lease_name(p.run),
            },
            ttl_secs: p.ttl_secs,
            grace_secs: p.grace_secs,
            cluster_role: home.clone(),
            home,
            nodepools: nodepools.into_iter().collect(),
            namespaces: namespaces.into_iter().collect(),
            owners: owners(spec, p.context, p.rules),
        },
        image: p.image.into(),
        schedule: p.schedule.into(),
    }
}

#[must_use]
pub fn fixture(context: &str, reaper: InCluster) -> crate::fixture::Fixture {
    crate::fixture::Fixture {
        name: FIXTURE.into(),
        effect: crate::fixture::Effect::Create,
        cleanup: crate::fixture::Cleanup::OwnInverse,
        after: Vec::new(),
        action: Some(Action::InClusterReaper {
            context: context.into(),
            reaper,
        }),
        undo_phase: crate::fixture::UndoPhase::default(),
    }
}

pub fn install(spec: &mut VisitaSpec, context: &str, reaper: InCluster) {
    spec.fixtures.retain(|f| f.name != FIXTURE);
    spec.steps
        .retain(|s| !matches!(s, super::spec::Step::Place(n) if n == FIXTURE));
    spec.fixtures.push(fixture(context, reaper));
    spec.steps
        .insert(0, super::spec::Step::Place(FIXTURE.into()));
}

fn labels(run: &str) -> Value {
    json!({lease::RUN: run, "app.kubernetes.io/name": NAME})
}

#[must_use]
pub fn home_object(r: &InCluster) -> Value {
    json!({
        "apiVersion": "v1", "kind": "Namespace",
        "metadata": {"name": r.plan.home, "labels": labels(&r.plan.run)},
    })
}

fn rule(groups: &[&str], resources: &[&str], verbs: &[&str], names: &[String]) -> Value {
    let mut r = json!({"apiGroups": groups, "resources": resources, "verbs": verbs});
    if !names.is_empty() {
        r["resourceNames"] = json!(names);
    }
    r
}

#[must_use]
pub fn rules(p: &ReaperPlan) -> Vec<Value> {
    let mut out = vec![rule(
        &["coordination.k8s.io"],
        &["leases"],
        &["get", "delete"],
        std::slice::from_ref(&p.lease.name),
    )];
    if !p.nodepools.is_empty() {
        out.push(rule(
            &["karpenter.sh"],
            &["nodepools"],
            &["get", "delete"],
            &p.nodepools,
        ));
    }
    let mut named: Vec<String> = p.namespaces.clone();
    named.push(p.home.clone());
    out.push(rule(&[""], &["namespaces"], &["get", "delete"], &named));
    if !p.owners.is_empty() {
        out.push(rule(&[""], &["namespaces"], &["list", "delete"], &[]));
    }
    out
}

#[must_use]
pub fn owned_objects(r: &InCluster, home_uid: &str) -> Vec<Value> {
    let p = &r.plan;
    let run = &p.run;
    let owner = json!([{
        "apiVersion": "v1", "kind": "Namespace", "name": p.home, "uid": home_uid,
        "blockOwnerDeletion": false,
    }]);
    let meta = |name: &str, namespaced: bool| {
        let mut m = json!({"name": name, "labels": labels(run), "ownerReferences": owner});
        if namespaced {
            m["namespace"] = json!(p.home);
        }
        m
    };
    let plan_text = serde_json::to_string_pretty(p).unwrap_or_default();
    vec![
        json!({
            "apiVersion": "v1", "kind": "ServiceAccount",
            "metadata": meta(NAME, true),
            "automountServiceAccountToken": true,
        }),
        json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": meta(PLAN_CONFIGMAP, true),
            "data": {PLAN_KEY: plan_text},
        }),
        json!({
            "apiVersion": "rbac.authorization.k8s.io/v1", "kind": "ClusterRole",
            "metadata": meta(&p.cluster_role, false),
            "rules": rules(p),
        }),
        json!({
            "apiVersion": "rbac.authorization.k8s.io/v1", "kind": "ClusterRoleBinding",
            "metadata": meta(&p.cluster_role, false),
            "roleRef": {"apiGroup": "rbac.authorization.k8s.io", "kind": "ClusterRole", "name": p.cluster_role},
            "subjects": [{"kind": "ServiceAccount", "name": NAME, "namespace": p.home}],
        }),
        json!({
            "apiVersion": "batch/v1", "kind": "CronJob",
            "metadata": meta(NAME, true),
            "spec": {
                "schedule": r.schedule,
                "timeZone": "Etc/UTC",
                "concurrencyPolicy": "Forbid",
                "startingDeadlineSeconds": 120,
                "successfulJobsHistoryLimit": 1,
                "failedJobsHistoryLimit": 1,
                "jobTemplate": {"spec": {
                    "backoffLimit": 0,
                    "activeDeadlineSeconds": 300,
                    "ttlSecondsAfterFinished": 600,
                    "template": {
                        "metadata": {"labels": labels(run)},
                        "spec": {
                            "serviceAccountName": NAME,
                            "restartPolicy": "Never",
                            "securityContext": {
                                "runAsNonRoot": true, "runAsUser": 1000, "runAsGroup": 1000,
                                "seccompProfile": {"type": "RuntimeDefault"},
                            },
                            "containers": [{
                                "name": "reaper",
                                "image": r.image,
                                "imagePullPolicy": "IfNotPresent",
                                "args": ["visita", "reap-cluster", "--plan", format!("{MOUNT}/{PLAN_KEY}")],
                                "resources": {
                                    "requests": {"cpu": "10m", "memory": "32Mi"},
                                    "limits": {"memory": "128Mi"},
                                },
                                "securityContext": {
                                    "allowPrivilegeEscalation": false,
                                    "readOnlyRootFilesystem": true,
                                    "capabilities": {"drop": ["ALL"]},
                                },
                                "volumeMounts": [{"name": "plan", "mountPath": MOUNT, "readOnly": true}],
                            }],
                            "volumes": [{"name": "plan", "configMap": {"name": PLAN_CONFIGMAP}}],
                        },
                    },
                }},
            },
        }),
    ]
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", tag = "due")]
pub enum Due {
    Hold { why: String },
    Reap { why: String },
    NotOurs { why: String },
}

fn time_at(lease: &Value, pointer: &str) -> Option<DateTime<Utc>> {
    lease
        .pointer(pointer)
        .and_then(Value::as_str)
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Utc))
}

fn annotation(lease: &Value, key: &str) -> Option<DateTime<Utc>> {
    lease
        .pointer("/metadata/annotations")
        .and_then(|a| a.get(key))
        .and_then(Value::as_str)
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Utc))
}

fn secs(n: u64) -> chrono::Duration {
    chrono::Duration::seconds(i64::try_from(n).unwrap_or(i64::MAX / 4))
}

#[must_use]
pub fn due(plan: &ReaperPlan, lease_obj: Option<&Value>, now: DateTime<Utc>) -> Due {
    let Some(l) = lease_obj else {
        return Due::Reap {
            why: format!(
                "lease {}/{} is gone while this reaper still stands",
                plan.lease.namespace, plan.lease.name
            ),
        };
    };
    if lease::run_of(l) != Some(plan.run.as_str()) {
        return Due::NotOurs {
            why: format!(
                "lease {}/{} names run {:?}, not {}",
                plan.lease.namespace,
                plan.lease.name,
                lease::run_of(l),
                plan.run
            ),
        };
    }
    let grace = secs(plan.grace_secs);
    if let Some(d) = annotation(l, DEADLINE)
        && now > d + grace
    {
        return Due::Reap {
            why: format!("past {DEADLINE} {}", lease::micro(d)),
        };
    }
    let ttl = l
        .pointer("/spec/leaseDurationSeconds")
        .and_then(Value::as_u64)
        .unwrap_or(plan.ttl_secs);
    let expires = annotation(l, lease::EXPIRES);
    let renewed = time_at(l, "/spec/renewTime").or_else(|| time_at(l, "/spec/acquireTime"));
    let lapsed = expires.is_some_and(|e| now > e + grace)
        && renewed.is_none_or(|r| now - r > secs(ttl));
    if lapsed {
        return Due::Reap {
            why: format!(
                "past {} {} with no renewal since {} (ttl {ttl}s)",
                lease::EXPIRES,
                expires.map(lease::micro).unwrap_or_default(),
                renewed.map_or_else(|| "never".into(), lease::micro)
            ),
        };
    }
    Due::Hold {
        why: format!(
            "held: expires {}, deadline {}",
            expires.map_or_else(|| "?".into(), lease::micro),
            annotation(l, DEADLINE).map_or_else(|| "none".into(), lease::micro)
        ),
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum Delete {
    NodePool { name: String },
    Namespace { name: String },
    Lease { namespace: String, name: String },
    Home { name: String },
}

impl Delete {
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::NodePool { name }
            | Self::Namespace { name }
            | Self::Lease { name, .. }
            | Self::Home { name } => name,
        }
    }

    #[must_use]
    pub fn is_settle(&self) -> bool {
        matches!(self, Self::Lease { .. } | Self::Home { .. })
    }
}

fn label_of<'a>(ns: &'a Value, key: &str) -> Option<&'a str> {
    ns.pointer("/metadata/labels")
        .and_then(|l| l.get(key))
        .and_then(Value::as_str)
}

#[must_use]
pub fn owned_namespaces(plan: &ReaperPlan, listed: &[Value]) -> Vec<String> {
    let mut out = BTreeSet::new();
    for ns in listed {
        let Some(name) = ns.pointer("/metadata/name").and_then(Value::as_str) else {
            continue;
        };
        if name == plan.home {
            continue;
        }
        if plan
            .owners
            .iter()
            .any(|o| label_of(ns, &o.label).is_some_and(|v| o.values.iter().any(|w| w == v)))
        {
            out.insert(name.to_string());
        }
    }
    out.into_iter().collect()
}

#[must_use]
pub fn deletes(plan: &ReaperPlan, due: &Due, listed: &[Value]) -> Vec<Delete> {
    match due {
        Due::Hold { .. } | Due::NotOurs { .. } => Vec::new(),
        Due::Reap { .. } => {
            let mut out: Vec<Delete> = plan
                .nodepools
                .iter()
                .map(|n| Delete::NodePool { name: n.clone() })
                .collect();
            let mut seen: BTreeSet<String> = BTreeSet::new();
            for n in plan
                .namespaces
                .iter()
                .cloned()
                .chain(owned_namespaces(plan, listed))
            {
                if n != plan.home && seen.insert(n.clone()) {
                    out.push(Delete::Namespace { name: n });
                }
            }
            out.push(Delete::Lease {
                namespace: plan.lease.namespace.clone(),
                name: plan.lease.name.clone(),
            });
            out.push(Delete::Home {
                name: plan.home.clone(),
            });
            out
        }
    }
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Done {
    pub delete: Delete,
    pub outcome: String,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Sweep {
    pub run: String,
    pub at: String,
    pub due: Due,
    pub done: Vec<Done>,
    pub skipped: Vec<Delete>,
}

impl Sweep {
    #[must_use]
    pub fn failed(&self) -> bool {
        !self.skipped.is_empty() || self.done.iter().any(|d| d.outcome.starts_with("failed"))
    }
}

#[async_trait::async_trait]
pub trait Cluster: Send + Sync {
    async fn lease(&self, namespace: &str, name: &str) -> Result<Option<Value>, String>;
    async fn namespaces(&self, selector: &str) -> Result<Vec<Value>, String>;
    async fn delete(&self, d: &Delete) -> Result<bool, String>;
}

pub async fn sweep(plan: &ReaperPlan, cluster: &dyn Cluster, now: DateTime<Utc>) -> Sweep {
    let lease_obj = cluster.lease(&plan.lease.namespace, &plan.lease.name).await;
    let due = match lease_obj {
        Ok(l) => due(plan, l.as_ref(), now),
        Err(e) => Due::Hold {
            why: format!("the lease cannot be read ({e}); nothing is deleted blind"),
        },
    };
    let mut listed = Vec::new();
    let mut blind = None;
    if matches!(due, Due::Reap { .. }) {
        for o in &plan.owners {
            match cluster.namespaces(&o.selector()).await {
                Ok(v) => listed.extend(v),
                Err(e) => blind = Some(format!("owner namespaces ({}) unlisted: {e}", o.selector())),
            }
        }
    }
    let mut done = Vec::new();
    let mut skipped = Vec::new();
    let mut held_back = blind;
    for d in deletes(plan, &due, &listed) {
        if d.is_settle()
            && let Some(why) = &held_back
        {
            done.push(Done {
                delete: d.clone(),
                outcome: format!("skipped: {why}"),
            });
            skipped.push(d);
            continue;
        }
        let outcome = match cluster.delete(&d).await {
            Ok(true) => "deleted".to_string(),
            Ok(false) => "absent".to_string(),
            Err(e) => {
                held_back = Some(format!("{} {} not deleted", kind_word(&d), d.name()));
                format!("failed: {e}")
            }
        };
        done.push(Done {
            delete: d,
            outcome,
        });
    }
    Sweep {
        run: plan.run.clone(),
        at: lease::micro(now),
        due,
        done,
        skipped,
    }
}

fn kind_word(d: &Delete) -> &'static str {
    match d {
        Delete::NodePool { .. } => "NodePool",
        Delete::Namespace { .. } => "Namespace",
        Delete::Lease { .. } => "Lease",
        Delete::Home { .. } => "home Namespace",
    }
}

pub struct KubeCluster {
    pub client: kube::Client,
}

fn nodepool_resource() -> kube::discovery::ApiResource {
    kube::discovery::ApiResource {
        group: "karpenter.sh".into(),
        version: "v1".into(),
        api_version: "karpenter.sh/v1".into(),
        kind: "NodePool".into(),
        plural: "nodepools".into(),
    }
}

fn lease_resource() -> kube::discovery::ApiResource {
    kube::discovery::ApiResource {
        group: "coordination.k8s.io".into(),
        version: "v1".into(),
        api_version: "coordination.k8s.io/v1".into(),
        kind: "Lease".into(),
        plural: "leases".into(),
    }
}

fn namespace_resource() -> kube::discovery::ApiResource {
    kube::discovery::ApiResource {
        group: String::new(),
        version: "v1".into(),
        api_version: "v1".into(),
        kind: "Namespace".into(),
        plural: "namespaces".into(),
    }
}

fn absent(e: &kube::Error) -> bool {
    matches!(e, kube::Error::Api(r) if r.code == 404)
}

#[async_trait::async_trait]
impl Cluster for KubeCluster {
    async fn lease(&self, namespace: &str, name: &str) -> Result<Option<Value>, String> {
        let api: kube::Api<kube::core::DynamicObject> =
            kube::Api::namespaced_with(self.client.clone(), namespace, &lease_resource());
        match api.get(name).await {
            Ok(o) => serde_json::to_value(o).map(Some).map_err(|e| e.to_string()),
            Err(e) if absent(&e) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    async fn namespaces(&self, selector: &str) -> Result<Vec<Value>, String> {
        let api: kube::Api<kube::core::DynamicObject> =
            kube::Api::all_with(self.client.clone(), &namespace_resource());
        let list = api
            .list(&kube::api::ListParams::default().labels(selector))
            .await
            .map_err(|e| e.to_string())?;
        list.items
            .into_iter()
            .map(|o| serde_json::to_value(o).map_err(|e| e.to_string()))
            .collect()
    }

    async fn delete(&self, d: &Delete) -> Result<bool, String> {
        let (api, name): (kube::Api<kube::core::DynamicObject>, &str) = match d {
            Delete::NodePool { name } => (
                kube::Api::all_with(self.client.clone(), &nodepool_resource()),
                name,
            ),
            Delete::Namespace { name } | Delete::Home { name } => (
                kube::Api::all_with(self.client.clone(), &namespace_resource()),
                name,
            ),
            Delete::Lease { namespace, name } => (
                kube::Api::namespaced_with(self.client.clone(), namespace, &lease_resource()),
                name,
            ),
        };
        let dp = kube::api::DeleteParams {
            propagation_policy: Some(kube::api::PropagationPolicy::Background),
            ..kube::api::DeleteParams::default()
        };
        match api.delete(name, &dp).await {
            Ok(_) => Ok(true),
            Err(e) if absent(&e) => Ok(false),
            Err(e) => Err(e.to_string()),
        }
    }
}

pub fn read_plan(path: &std::path::Path) -> Result<ReaperPlan, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

#[must_use]
pub fn eligible(cfg: &super::config::InClusterReaper, tier: super::config::Tier, lease_enabled: bool) -> bool {
    cfg.enabled && lease_enabled && cfg.tiers.contains(&tier)
}

pub fn image_refusal(image: &str) -> Option<String> {
    if image.is_empty() {
        return Some(
            "reaper.inCluster.image is unset: the in-cluster reaper needs a digest-pinned image (<repo>@sha256:<digest>) that runs `ensaio visita reap-cluster`; set it, or turn the reaper off with reaper.inCluster.enabled false".into(),
        );
    }
    if !image.contains("@sha256:") {
        return Some(format!(
            "reaper.inCluster.image `{image}` is not digest-pinned; give <repo>@sha256:<digest>"
        ));
    }
    None
}
