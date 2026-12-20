use std::collections::BTreeMap;
use std::time::Duration;

use ensaio::load_one;
use ensaio::visita::VisitaSpec;
use ensaio::visita::config::VisitaConfig;
use ensaio::visita::lease::{self, LeaseRequest};
use ensaio::visita::params::{self, Layer, ParamError};
use serde_json::{Value, json};

const NATURAL: &str = r#":natural-state ((:context "lab-ctx" :namespace "default" :kinds ("namespaces") :selector "ensaio.pleme.io/run")
                  (:context "lab-ctx" :namespace "default" :kinds ("nodepools.karpenter.sh"))
                  (:context "lab-ctx" :namespace "default" :kinds ("nodes") :selector "lab/carve"))"#;

fn pool(cpu: &str, mem: &str, ttl: &str, ty: &str, after: &str) -> String {
    format!(
        r#"(:name "pool" :effect create :cleanup own-inverse
  :action (:carve-nodepool (:context "lab-ctx" :name "lab-pool"
           :node-class (:group "karpenter.k8s.aws" :kind "EC2NodeClass" :name "general")
           :taint-key "lab/carve" :taint-value "pool" :label-key "lab/carve" :label-value "pool"
           :arch ("amd64") :capacity-types ("on-demand")
           :requirements ((:key "node.kubernetes.io/instance-type" :operator "In" :values ({ty})))
           :cpu-limit {cpu} :memory-limit {mem} :ttl {ttl}
           :consolidation when-empty-or-underutilized :consolidate-after {after}
           :timeout "5m")))"#
    )
}

const PARAMS: &str = r#":params ((:name cpu-limit :default "128") (:name memory-limit :default "256Gi")
                  (:name ttl :default "3h") (:name instance-type :default "c-large")
                  (:name consolidate-after :default "1m") (:name wait :default "55m"))"#;

fn param_src() -> String {
    format!(
        r#"(defvisita :name "params" :claim "c" {NATURAL} {PARAMS}
  :fixtures ({})
  :steps ((:place "pool") (:wait (:param wait))))"#,
        pool(
            "(:param cpu-limit)",
            "(:param memory-limit)",
            "(:param ttl)",
            "(:param instance-type)",
            "(:param consolidate-after)"
        )
    )
}

fn literal_src() -> String {
    format!(
        r#"(defvisita :name "params" :claim "c" {NATURAL}
  :fixtures ({})
  :steps ((:place "pool") (:wait "55m")))"#,
        pool(
            r#""128""#,
            r#""256Gi""#,
            r#""3h""#,
            r#""c-large""#,
            r#""1m""#
        )
    )
}

fn none() -> BTreeMap<String, String> {
    BTreeMap::new()
}

fn map(kv: &[(&str, &str)]) -> BTreeMap<String, String> {
    kv.iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

fn rendered(s: &VisitaSpec) -> Value {
    let mut v = serde_json::to_value(s).unwrap();
    let o = v.as_object_mut().unwrap();
    o.remove("params");
    o.remove("bound");
    v
}

fn pool_field<'a>(s: &'a Value, key: &str) -> &'a Value {
    &s["fixtures"][0]["action"]["carveNodepool"][key]
}

#[test]
fn a_spec_at_its_param_defaults_renders_identical_to_its_literal_twin() {
    let p = params::load(&param_src(), &none(), &none()).unwrap();
    let l = load_one::<VisitaSpec>(&literal_src()).unwrap();
    assert_eq!(rendered(&p), rendered(&l));
    assert_eq!(p.params.len(), 6);
    assert!(p.bound.values().all(|b| b.from == Layer::Default));
    p.validate(&["lab-ctx".into()]).unwrap();
}

#[test]
fn params_bind_spec_default_under_config_under_flag() {
    let cfg = map(&[("cpu-limit", "64"), ("wait", "10m")]);
    let flags = map(&[("cpu-limit", "32"), ("instance-type", "c-xlarge")]);
    let s = params::load(&param_src(), &cfg, &flags).unwrap();
    let v = serde_json::to_value(&s).unwrap();
    assert_eq!(pool_field(&v, "cpuLimit"), &json!("32"));
    assert_eq!(pool_field(&v, "memoryLimit"), &json!("256Gi"));
    assert_eq!(
        pool_field(&v, "requirements")[0]["values"],
        json!(["c-xlarge"])
    );
    assert_eq!(v["steps"][1], json!({"wait": "10m"}));
    assert_eq!(s.bound["cpu-limit"].from, Layer::Flag);
    assert_eq!(s.bound["wait"].from, Layer::Config);
    assert_eq!(s.bound["ttl"].from, Layer::Default);
}

#[test]
fn an_override_naming_an_undeclared_param_is_refused_by_name() {
    let e = params::load(&param_src(), &map(&[("cpu-limt", "1")]), &none()).unwrap_err();
    assert!(
        matches!(&e, ParamError::Unknown { name, from: Layer::Config, .. } if name == "cpu-limt"),
        "{e:?}"
    );
    assert!(e.to_string().contains("`cpu-limt`") && e.to_string().contains("cpu-limit"));
    let e = params::load(&param_src(), &none(), &map(&[("ram", "1")])).unwrap_err();
    assert!(
        matches!(&e, ParamError::Unknown { name, from: Layer::Flag, .. } if name == "ram"),
        "{e:?}"
    );
}

#[test]
fn a_reference_to_an_undeclared_param_is_refused_by_name() {
    let src = param_src().replace("(:param ttl)", "(:param lifetime)");
    let e = params::load(&src, &none(), &none()).unwrap_err();
    assert!(
        matches!(&e, ParamError::Undeclared { name, .. } if name == "lifetime"),
        "{e:?}"
    );
}

#[test]
fn a_spec_never_authors_the_bound_values() {
    let src = param_src().replace(":claim \"c\"", ":claim \"c\" :bound ((:name \"x\"))");
    assert_eq!(
        params::load(&src, &none(), &none()).unwrap_err(),
        ParamError::Authored("bound".into())
    );
}

#[test]
fn a_param_declared_twice_or_without_a_default_is_refused() {
    let twice = param_src().replace(
        "(:name wait :default \"55m\")",
        "(:name wait :default \"55m\") (:name wait :default \"1m\")",
    );
    assert_eq!(
        params::load(&twice, &none(), &none()).unwrap_err(),
        ParamError::Duplicate("wait".into())
    );
    let bare = param_src().replace("(:name wait :default \"55m\")", "(:name wait)");
    assert!(matches!(
        params::load(&bare, &none(), &none()).unwrap_err(),
        ParamError::Malformed(_)
    ));
}

#[test]
fn an_empty_params_list_declares_nothing() {
    let src = literal_src().replace(":claim \"c\"", ":claim \"c\" :params ()");
    let s = params::load(&src, &none(), &none()).unwrap();
    assert!(s.params.is_empty() && s.bound.is_empty());
}

#[test]
fn the_param_flag_is_name_equals_value() {
    assert_eq!(
        params::flag_map(&["a=1".into(), "b=x=y".into()]).unwrap(),
        map(&[("a", "1"), ("b", "x=y")])
    );
    assert_eq!(
        params::flag_map(&["novalue".into()]).unwrap_err(),
        ParamError::BadFlag("novalue".into())
    );
}

#[test]
fn a_bound_value_still_meets_the_fixture_validation() {
    let s = params::load(&param_src(), &none(), &map(&[("ttl", "soon")])).unwrap();
    assert!(s.validate(&["lab-ctx".into()]).is_err());
}

#[test]
fn the_lease_records_the_params_in_force() {
    let s = params::load(&param_src(), &map(&[("cpu-limit", "64")]), &none()).unwrap();
    let o = LeaseRequest::new(
        &s,
        "lab-ctx",
        "lab",
        "alice",
        "params-r1",
        Duration::from_secs(60),
    )
    .object(chrono::Utc::now());
    let recorded: BTreeMap<String, String> = serde_json::from_str(
        o["metadata"]["annotations"][lease::PARAMS]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(recorded["cpu-limit"], "64");
    assert_eq!(recorded["wait"], "55m");
    assert_eq!(recorded.len(), 6);
}

#[test]
fn visita_config_carries_params() {
    let dir = std::env::temp_dir().join(format!("ensaio-params-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("visita.yaml");
    std::fs::write(&p, "params:\n  cpu-limit: \"64\"\n").unwrap();
    let c = VisitaConfig::from_layers(&[
        shikumi::ProgressiveLayer::try_from_config_override(&p).unwrap()
    ])
    .unwrap();
    assert_eq!(c.params, map(&[("cpu-limit", "64")]));
}
