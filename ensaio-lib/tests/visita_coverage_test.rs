use std::path::PathBuf;

use ensaio::load_one;
use ensaio::visita::VisitaSpec;
use ensaio::visita::cli::prepare;
use ensaio::visita::config::VisitaConfig;
use ensaio::visita::coverage;

const REGISTRY: &str = r"
targets:
  lab:
    context: lab-ctx
    tier: development
    namespace: lab
    carve:
      allow: [carve-namespace, carve-nodepool, fence, apply-manifest]
";

const STACK: &str = r"apiVersion: v1
kind: ConfigMap
metadata:
  name: settings
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: data
spec:
  accessModes: [ReadWriteOnce]
  resources:
    requests:
      storage: 1Gi
";

const ANCHOR: &str =
    r#"(:context "lab-ctx" :namespace "default" :kinds ("namespaces") :names ("default"))"#;

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "ensaio-cov-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn config(yaml: &str) -> VisitaConfig {
    let p = scratch("cfg").join("visita.yaml");
    std::fs::write(&p, yaml).unwrap();
    VisitaConfig::from_layers(&[shikumi::ProgressiveLayer::try_from_config_override(&p).unwrap()])
        .unwrap()
}

fn spec(natural: &str, extra: &str) -> VisitaSpec {
    let dir = scratch("spec");
    std::fs::write(dir.join("stack.yaml"), STACK).unwrap();
    load_one::<VisitaSpec>(&format!(
        r#"(defvisita :name "carve" :claim "c"
            :natural-state ({ANCHOR} {natural})
            :fixtures ((:name "space" :effect create :cleanup own-inverse
                        :action (:carve-namespace (:context "lab-ctx" :name "trial"
                                 :quota ((:name "pods" :value "4")))))
                       (:name "stack" :effect create :cleanup own-inverse :after ("space")
                        :action (:apply-manifest (:context "lab-ctx" :namespace "trial" :file "stack.yaml"))))
            {extra} :steps ((:place "space") (:place "stack")))"#
    ))
    .unwrap()
    .relative_to(&dir)
}

const COVERED: &str = r#"(:context "lab-ctx" :namespace "default" :kinds ("namespaces") :selector "ensaio.pleme.io/run")
    (:context "lab-ctx" :namespace "default" :kinds ("persistentvolumes"))
    (:context "lab-ctx" :namespace "trial" :kinds ("resourcequotas" "configmaps" "pvc"))"#;

fn run(s: VisitaSpec, cfg: &VisitaConfig) -> Result<(), String> {
    prepare(s, cfg, &["lab-ctx".into()], &[], &[], 0).map(|_| ())
}

#[test]
fn an_uncovered_claim_from_apply_manifest_is_refused_and_named() {
    let natural = COVERED.replace(" \"pvc\"", "");
    let err = run(spec(&natural, ""), &config(REGISTRY)).unwrap_err();
    assert!(
        err.contains(
            "fixture `stack` creates persistentvolumeclaims in lab-ctx/trial, which no :natural-state selection captures"
        ),
        "{err}"
    );
    assert!(
        err.contains(":coverage-waiver") && err.contains("coverage.enabled false"),
        "{err}"
    );
    assert_eq!(err.matches("fixture `").count(), 1, "{err}");
}

#[test]
fn a_provisioned_volume_is_caused_and_must_be_selected_without_a_label_filter() {
    let natural = COVERED.replace(
        r#":kinds ("persistentvolumes"))"#,
        r#":kinds ("persistentvolumes") :selector "ensaio.pleme.io/run")"#,
    );
    let err = run(spec(&natural, ""), &config(REGISTRY)).unwrap_err();
    assert!(
        err.contains("fixture `stack` causes (provisioned for PersistentVolumeClaim/data) persistentvolumes in lab-ctx (cluster-scoped)")
            && err.contains("cannot be known to carry"),
        "{err}"
    );
}

#[test]
fn every_uncovered_kind_is_named_with_its_fixture() {
    let err = run(spec("", ""), &config(REGISTRY)).unwrap_err();
    for line in [
        "fixture `space` creates namespaces in lab-ctx (cluster-scoped)",
        "fixture `space` creates resourcequotas in lab-ctx/trial",
        "fixture `stack` creates configmaps in lab-ctx/trial",
        "fixture `stack` creates persistentvolumeclaims in lab-ctx/trial",
        "fixture `stack` causes (provisioned for PersistentVolumeClaim/data) persistentvolumes",
    ] {
        assert!(err.contains(line), "{line}\n{err}");
    }
    assert!(!err.contains("limitranges"), "{err}");
}

#[test]
fn a_fully_covered_spec_loads() {
    run(spec(COVERED, ""), &config(REGISTRY)).unwrap();
    assert!(coverage::uncovered(&spec(COVERED, "")).is_empty());
}

#[test]
fn a_static_claim_causes_no_volume() {
    let dir = scratch("static");
    std::fs::write(
        dir.join("claim.yaml"),
        "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: d\nspec:\n  storageClassName: \"\"\n",
    )
    .unwrap();
    let s = load_one::<VisitaSpec>(
        r#"(defvisita :name "x" :claim "c"
            :natural-state ((:context "lab-ctx" :namespace "trial" :kinds ("persistentvolumeclaims")))
            :fixtures ((:name "claim" :effect create :cleanup own-inverse
                        :action (:apply-manifest (:context "lab-ctx" :namespace "trial" :file "claim.yaml"))))
            :steps ())"#,
    )
    .unwrap()
    .relative_to(&dir);
    assert!(
        coverage::uncovered(&s).is_empty(),
        "{:?}",
        coverage::uncovered(&s)
    );
}

#[test]
fn a_nodepool_causes_nodeclaims_and_nodes_carrying_its_label() {
    let pool = r#"(:name "pool" :effect create :cleanup own-inverse
        :action (:carve-nodepool (:context "lab-ctx" :name "trial-pool"
                 :node-class (:group "karpenter.k8s.aws" :kind "EC2NodeClass" :name "general")
                 :taint-key "lab.example/pool" :label-key "lab.example/pool" :label-value "trial"
                 :cpu-limit "16" :memory-limit "64Gi")))"#;
    let with = |natural: &str| {
        load_one::<VisitaSpec>(&format!(
            r#"(defvisita :name "x" :claim "c" :natural-state ({natural}) :fixtures ({pool}) :steps ())"#
        ))
        .unwrap()
    };
    let missing = coverage::uncovered(&with(
        r#"(:context "lab-ctx" :namespace "default" :kinds ("nodepools.karpenter.sh") :selector "ensaio.pleme.io/run")
           (:context "lab-ctx" :namespace "default" :kinds ("nodes") :selector "lab.example/pool")"#,
    ));
    assert_eq!(missing.len(), 1, "{missing:?}");
    assert!(
        missing[0].contains(
            "fixture `pool` causes (launched by NodePool/trial-pool) nodeclaims.karpenter.sh"
        ),
        "{missing:?}"
    );
    assert!(
        coverage::uncovered(&with(
            r#"(:context "lab-ctx" :namespace "default" :kinds ("nodepools.karpenter.sh") :selector "ensaio.pleme.io/run")
               (:context "lab-ctx" :namespace "default" :kinds ("nodes" "nodeclaims.karpenter.sh") :selector "lab.example/pool=trial")"#,
        ))
        .is_empty()
    );
    assert_eq!(
        coverage::uncovered(&with(
            r#"(:context "lab-ctx" :namespace "default" :kinds ("nodepools.karpenter.sh" "nodes" "nodeclaims.karpenter.sh") :selector "lab.example/pool=other")"#,
        ))
        .len(),
        3
    );
}

#[test]
fn the_gate_turns_off_by_config_or_by_a_reasoned_waiver() {
    let off = format!("{REGISTRY}coverage:\n  enabled: false\n");
    run(spec("", ""), &config(&off)).unwrap();
    let why = "the carved namespace is deleted whole and read separately";
    let l = prepare(
        spec("", &format!(r#":coverage-waiver "{why}""#)),
        &config(REGISTRY),
        &["lab-ctx".into()],
        &[],
        &[],
        0,
    )
    .unwrap();
    assert_eq!(l.spec.coverage_waiver.as_deref(), Some(why));
    let err = run(spec("", r#":coverage-waiver " ""#), &config(REGISTRY)).unwrap_err();
    assert!(err.contains(":coverage-waiver needs a reason"), "{err}");
}
