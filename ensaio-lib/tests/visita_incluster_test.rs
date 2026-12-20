use std::collections::BTreeSet;
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use ensaio::load_one;
use ensaio::visita::VisitaSpec;
use ensaio::visita::incluster::{
    self, Cluster, Delete, Due, InCluster, OwnerRule, Params, ReaperPlan,
};
use ensaio::visita::spec::Step;
use serde_json::{Value, json};

const FIXTURES: &str = r#"
(:name "ns" :effect create :cleanup own-inverse
  :action (:carve-namespace (:context "lab-ctx" :name "carved")))
(:name "pool" :effect create :cleanup own-inverse
  :action (:carve-nodepool (:context "lab-ctx" :name "lab-isolated"
           :node-class (:group "karpenter.k8s.aws" :kind "EC2NodeClass" :name "lab-class")
           :taint-key "lab.example/isolated" :label-key "lab.example/pool" :label-value "lab-isolated"
           :cpu-limit "16" :memory-limit "64Gi")))
(:name "env" :effect create :cleanup own-inverse
  :action (:apply-manifest (:context "lab-ctx" :namespace "carved"
           :yaml "{apiVersion: environments.lab.example/v1, kind: Environment, metadata: {name: acme, namespace: carved}, spec: {}}")))
(:name "other-ctx" :effect create :cleanup own-inverse
  :action (:carve-namespace (:context "elsewhere" :name "not-this-cluster")))
"#;

fn spec() -> VisitaSpec {
    load_one::<VisitaSpec>(&format!(
        r#"(defvisita :name "reap" :claim "c"
             :natural-state ((:context "lab-ctx" :namespace "carved" :kinds ("configmaps")))
             :fixtures ({FIXTURES})
             :steps ((:place "ns") (:place "pool") (:place "env") (:wait "2h")))"#
    ))
    .unwrap()
}

const RUN: &str = "reap-20261220t013500z";
const DIGEST: &str =
    "registry.lab.example/ensaio@sha256:0000000000000000000000000000000000000000000000000000000000000000";

fn reaper() -> InCluster {
    incluster::plan_of(
        &spec(),
        &Params {
            run: RUN,
            context: "lab-ctx",
            lease_namespace: "visita",
            ttl_secs: 3600,
            grace_secs: 300,
            image: DIGEST,
            schedule: "*/2 * * * *",
            rules: &[OwnerRule::default()],
        },
    )
}

fn plan() -> ReaperPlan {
    reaper().plan
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-20T04:11:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn stamp(t: DateTime<Utc>) -> String {
    ensaio::visita::lease::micro(t)
}

fn lease(run: &str, expires: DateTime<Utc>, renewed: DateTime<Utc>, deadline: Option<DateTime<Utc>>) -> Value {
    let mut ann = json!({"ensaio.pleme.io/expires": stamp(expires)});
    if let Some(d) = deadline {
        ann["ensaio.pleme.io/deadline"] = json!(stamp(d));
    }
    json!({
        "apiVersion": "coordination.k8s.io/v1", "kind": "Lease",
        "metadata": {"name": format!("visita-{run}"), "namespace": "visita",
                     "labels": {"ensaio.pleme.io/lease": "visita", "ensaio.pleme.io/run": run},
                     "annotations": ann},
        "spec": {"holderIdentity": format!("alice/{run}"), "leaseDurationSeconds": 3600,
                 "acquireTime": stamp(renewed - Duration::hours(1)), "renewTime": stamp(renewed)},
    })
}

fn ns(name: &str, label: Option<(&str, &str)>) -> Value {
    let mut labels = json!({});
    if let Some((k, v)) = label {
        labels[k] = json!(v);
    }
    json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": name, "labels": labels}})
}

const OWNER: &str = "environments.lab.example/environment";

fn listed() -> Vec<Value> {
    vec![
        ns("env-acme", Some((OWNER, "acme"))),
        ns("env-acme-load", Some((OWNER, "env-acme"))),
        ns("env-other", Some((OWNER, "other"))),
        ns("unlabelled", None),
        ns(&incluster::bounded(incluster::NAME, RUN), Some((OWNER, "acme"))),
        ns("kube-system", Some(("kubernetes.io/metadata.name", "kube-system"))),
    ]
}

#[test]
fn the_plan_names_exactly_what_the_run_places_on_its_own_cluster() {
    let p = plan();
    assert_eq!(p.nodepools, vec!["lab-isolated".to_string()]);
    assert_eq!(p.namespaces, vec!["carved".to_string()]);
    assert_eq!(p.owners.len(), 1);
    assert_eq!(p.owners[0].label, OWNER);
    assert_eq!(p.owners[0].values, vec!["acme".to_string(), "env-acme".to_string()]);
    assert_eq!(p.lease.name, format!("visita-{RUN}"));
    assert_eq!(p.lease.namespace, "visita");
    assert!(p.home.len() <= 63 && p.home.starts_with("ensaio-reaper-"));
}

#[test]
fn the_rendered_reaper_matches_its_golden() {
    let r = reaper();
    let mut objects = vec![incluster::home_object(&r)];
    objects.extend(incluster::owned_objects(&r, "uid-home"));
    let got = serde_json::to_string_pretty(&objects).unwrap() + "\n";
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/in-cluster-reaper.json");
    if std::env::var_os("ENSAIO_BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &got).unwrap();
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; ENSAIO_BLESS=1 writes it", path.display()));
    assert_eq!(got, want);
}

#[test]
fn every_owned_object_is_garbage_collected_with_the_home_namespace() {
    let r = reaper();
    for o in incluster::owned_objects(&r, "uid-home") {
        let refs = o["metadata"]["ownerReferences"].as_array().unwrap();
        assert_eq!(refs.len(), 1, "{o}");
        assert_eq!(refs[0]["kind"], "Namespace");
        assert_eq!(refs[0]["name"], r.plan.home.as_str());
        assert_eq!(refs[0]["uid"], "uid-home");
    }
}

#[test]
fn rbac_names_every_resource_it_can_and_opens_only_owner_namespace_deletes() {
    let p = plan();
    let rules = incluster::rules(&p);
    let unnamed: Vec<&Value> = rules.iter().filter(|r| r.get("resourceNames").is_none()).collect();
    assert_eq!(unnamed.len(), 1, "{rules:#?}");
    assert_eq!(unnamed[0]["resources"], json!(["namespaces"]));
    assert_eq!(unnamed[0]["verbs"], json!(["list", "delete"]));
    for r in rules.iter().filter(|r| r.get("resourceNames").is_some()) {
        assert!(!r["resourceNames"].as_array().unwrap().is_empty(), "{r}");
    }
    let lease_rule = rules.iter().find(|r| r["resources"] == json!(["leases"])).unwrap();
    assert_eq!(lease_rule["resourceNames"], json!([p.lease.name]));
    let mut bare = p.clone();
    bare.owners.clear();
    bare.nodepools.clear();
    let rules = incluster::rules(&bare);
    assert!(rules.iter().all(|r| r.get("resourceNames").is_some()), "{rules:#?}");
    assert!(!rules.iter().any(|r| r["resources"] == json!(["nodepools"])));
}

#[test]
fn a_simulated_expired_lease_produces_exactly_the_delete_list() {
    let p = plan();
    let l = lease(RUN, now() - Duration::minutes(90), now() - Duration::hours(2), None);
    let due = incluster::due(&p, Some(&l), now());
    assert!(matches!(due, Due::Reap { .. }), "{due:?}");
    assert_eq!(
        incluster::deletes(&p, &due, &listed()),
        vec![
            Delete::NodePool { name: "lab-isolated".into() },
            Delete::Namespace { name: "carved".into() },
            Delete::Namespace { name: "env-acme".into() },
            Delete::Namespace { name: "env-acme-load".into() },
            Delete::Lease { namespace: "visita".into(), name: format!("visita-{RUN}") },
            Delete::Home { name: p.home.clone() },
        ]
    );
}

#[test]
fn a_lease_past_its_deadline_is_reaped_though_its_renewals_stand() {
    let p = plan();
    let l = lease(
        RUN,
        now() + Duration::minutes(50),
        now() - Duration::minutes(1),
        Some(now() - Duration::minutes(6)),
    );
    assert!(matches!(incluster::due(&p, Some(&l), now()), Due::Reap { .. }));
}

#[test]
fn a_live_lease_produces_no_delete() {
    let p = plan();
    let renewing = lease(RUN, now() + Duration::minutes(40), now() - Duration::minutes(20), None);
    let held = lease(
        RUN,
        now() + Duration::minutes(40),
        now() - Duration::minutes(20),
        Some(now() + Duration::hours(3)),
    );
    let within_grace = lease(RUN, now() - Duration::minutes(4), now() - Duration::minutes(64), None);
    let expired_but_renewed = lease(RUN, now() - Duration::minutes(30), now() - Duration::minutes(10), None);
    for l in [renewing, held, within_grace, expired_but_renewed] {
        let due = incluster::due(&p, Some(&l), now());
        assert!(matches!(due, Due::Hold { .. }), "{due:?} for {l}");
        assert!(incluster::deletes(&p, &due, &listed()).is_empty());
    }
}

#[test]
fn another_runs_lease_under_the_name_is_never_reaped() {
    let p = plan();
    let mut l = lease(RUN, now() - Duration::hours(3), now() - Duration::hours(4), None);
    l["metadata"]["labels"]["ensaio.pleme.io/run"] = json!("someone-else");
    let due = incluster::due(&p, Some(&l), now());
    assert!(matches!(due, Due::NotOurs { .. }), "{due:?}");
    assert!(incluster::deletes(&p, &due, &listed()).is_empty());
}

#[test]
fn a_vanished_lease_reaps_the_plan() {
    let p = plan();
    let due = incluster::due(&p, None, now());
    assert!(matches!(due, Due::Reap { .. }));
    assert_eq!(incluster::deletes(&p, &due, &[]).len(), 4);
}

fn allowed(p: &ReaperPlan, listed: &[Value]) -> BTreeSet<String> {
    let mut a: BTreeSet<String> = p.nodepools.iter().chain(&p.namespaces).cloned().collect();
    for n in listed {
        let name = n["metadata"]["name"].as_str().unwrap();
        let ours = p.owners.iter().any(|o| {
            n["metadata"]["labels"][&o.label]
                .as_str()
                .is_some_and(|v| o.values.iter().any(|w| w == v))
        });
        if ours {
            a.insert(name.to_string());
        }
    }
    a.insert(p.lease.name.clone());
    a.insert(p.home.clone());
    a
}

#[test]
fn the_reaper_never_deletes_a_name_not_in_the_plan() {
    let p = plan();
    let due = Due::Reap { why: "test".into() };
    let values = ["acme", "env-acme", "acme2", "env-acme-x", "", "ACME", "other"];
    let keys = [OWNER, "environments.lab.example/env", "app"];
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    for round in 0..500 {
        let mut listed = Vec::new();
        for i in 0..12 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let k = keys[usize::try_from(seed % 3).unwrap()];
            let v = values[usize::try_from((seed >> 8) % 7).unwrap()];
            let label = ((seed >> 16) % 4 != 0).then_some((k, v));
            listed.push(ns(&format!("ns-{round}-{i}"), label));
        }
        let ok = allowed(&p, &listed);
        for d in incluster::deletes(&p, &due, &listed) {
            assert!(ok.contains(d.name()), "round {round}: {d:?} is not in the plan");
        }
    }
}

#[derive(Default)]
struct Fake {
    lease: Option<Value>,
    listed: Vec<Value>,
    fail: Vec<String>,
    deleted: Mutex<Vec<Delete>>,
}

#[async_trait::async_trait]
impl Cluster for Fake {
    async fn lease(&self, _: &str, _: &str) -> Result<Option<Value>, String> {
        Ok(self.lease.clone())
    }
    async fn namespaces(&self, selector: &str) -> Result<Vec<Value>, String> {
        assert!(selector.starts_with(OWNER), "{selector}");
        Ok(self.listed.clone())
    }
    async fn delete(&self, d: &Delete) -> Result<bool, String> {
        if self.fail.iter().any(|f| f == d.name()) {
            return Err("forbidden".into());
        }
        self.deleted.lock().unwrap().push(d.clone());
        Ok(true)
    }
}

#[tokio::test]
async fn a_sweep_deletes_in_order_and_takes_itself_down_last() {
    let p = plan();
    let f = Fake {
        lease: Some(lease(RUN, now() - Duration::hours(2), now() - Duration::hours(3), None)),
        listed: listed(),
        ..Fake::default()
    };
    let s = incluster::sweep(&p, &f, now()).await;
    assert!(!s.failed(), "{s:#?}");
    let deleted = f.deleted.lock().unwrap().clone();
    assert_eq!(deleted.last(), Some(&Delete::Home { name: p.home.clone() }));
    assert_eq!(deleted.len(), 6);
}

#[tokio::test]
async fn a_failed_delete_keeps_the_lease_and_the_reaper_for_the_next_tick() {
    let p = plan();
    let f = Fake {
        lease: Some(lease(RUN, now() - Duration::hours(2), now() - Duration::hours(3), None)),
        listed: listed(),
        fail: vec!["lab-isolated".into()],
        ..Fake::default()
    };
    let s = incluster::sweep(&p, &f, now()).await;
    assert!(s.failed());
    let deleted = f.deleted.lock().unwrap().clone();
    assert!(deleted.iter().all(|d| !d.is_settle()), "{deleted:?}");
    assert_eq!(s.skipped.len(), 2);
}

#[tokio::test]
async fn a_live_lease_sweeps_nothing() {
    let p = plan();
    let f = Fake {
        lease: Some(lease(RUN, now() + Duration::minutes(30), now(), None)),
        listed: listed(),
        ..Fake::default()
    };
    let s = incluster::sweep(&p, &f, now()).await;
    assert!(matches!(s.due, Due::Hold { .. }));
    assert!(f.deleted.lock().unwrap().is_empty());
}

#[test]
fn install_places_the_reaper_first_and_once() {
    let mut s = spec();
    incluster::install(&mut s, "lab-ctx", reaper());
    incluster::install(&mut s, "lab-ctx", reaper());
    assert_eq!(s.steps.first(), Some(&Step::Place(incluster::FIXTURE.into())));
    assert_eq!(
        s.fixtures.iter().filter(|f| f.name == incluster::FIXTURE).count(),
        1
    );
    let places = s
        .steps
        .iter()
        .filter(|x| matches!(x, Step::Place(n) if n == incluster::FIXTURE))
        .count();
    assert_eq!(places, 1);
}

#[test]
fn an_unpinned_or_missing_image_is_refused() {
    assert!(incluster::image_refusal("").unwrap().contains("reaper.inCluster.enabled false"));
    assert!(incluster::image_refusal("ghcr.io/x/ensaio:latest").is_some());
    assert!(incluster::image_refusal(DIGEST).is_none());
}

#[test]
fn the_reaper_is_on_for_staging_and_off_by_its_switch() {
    use ensaio::visita::config::{InClusterReaper, Tier};
    let on = InClusterReaper::default();
    assert!(incluster::eligible(&on, Tier::Staging, true));
    assert!(!incluster::eligible(&on, Tier::Production, true));
    assert!(!incluster::eligible(&on, Tier::Development, true));
    assert!(!incluster::eligible(&on, Tier::Staging, false));
    let off = InClusterReaper {
        enabled: false,
        ..InClusterReaper::default()
    };
    assert!(!incluster::eligible(&off, Tier::Staging, true));
}
