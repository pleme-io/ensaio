use std::path::PathBuf;

use ensaio::load_one;
use ensaio::visita::VisitaSpec;
use ensaio::visita::cli::prepare;
use ensaio::visita::config::VisitaConfig;
use ensaio::visita::simulation;

const NOW: i64 = 1_796_904_000;

const REGISTRY: &str = r"
targets:
  lab:
    context: lab-ctx
    tier: development
    namespace: lab
    carve:
      allow: [carve-namespace, apply-manifest]
hazards:
  - id: control-plane-rewrites-endpoint
    imagesAll: [[example/agent, example/agent-legacy], [example/log-api]]
    satisfiedBy: [endpoint-stub, registered-agent]
    why: a real agent on a non-production control plane replaces the configured log endpoint with the one the control plane reports, so it never reaches the carved log API.
    read: the agent's endpoint override path
";

const MANIFEST: &str = r#":simulates (:subject "tenant-x"
  :versions ((:component "store" :live "26.6.1" :simulated "26.6.1"
              :source "SELECT version() on the live store" :read-at "2026-12-10T11:00:00Z"))
  :capacity ((:component "store" :subject "3 x 16 vCPU" :simulation "3 x 16 vCPU" :placement dedicated))
  :fidelity ((:aspect "traffic" :status approximated :why "generated at the observed rate")))"#;

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "ensaio-sim-{tag}-{}-{}",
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

fn spec(name: &str, extra: &str, images: &[&str]) -> VisitaSpec {
    let containers: String = images
        .iter()
        .flat_map(|i| ["    - name: c\n      image: ", i, "\n"])
        .collect();
    let yaml = format!(
        "apiVersion: v1\nkind: Pod\nmetadata:\n  name: p\nspec:\n  containers:\n{containers}"
    );
    let fixtures = if images.is_empty() {
        String::new()
    } else {
        format!(
            r#":fixtures ((:name "stack" :effect create :cleanup own-inverse
              :action (:apply-manifest (:context "lab-ctx" :namespace "lab" :yaml "{yaml}")))) "#
        )
    };
    load_one::<VisitaSpec>(&format!(
        r#"(defvisita :name "{name}" :claim "c"
            :natural-state ((:context "lab-ctx" :namespace "lab" :kinds ("pods")))
            {fixtures} {extra} :steps ())"#
    ))
    .unwrap()
}

fn run(s: VisitaSpec, cfg: &VisitaConfig) -> Result<(), String> {
    prepare(s, cfg, &["lab-ctx".into()], &[], &[], NOW).map(|_| ())
}

#[test]
fn a_repro_without_a_manifest_is_refused_by_name() {
    let err = run(spec("audit-fwd-repro", "", &[]), &config(REGISTRY)).unwrap_err();
    assert!(
        err.contains("reads as a simulation") && err.contains(":simulates"),
        "{err}"
    );
}

#[test]
fn a_full_fresh_manifest_runs() {
    run(spec("audit-fwd-repro", MANIFEST, &[]), &config(REGISTRY)).unwrap();
}

#[test]
fn a_stale_or_unsourced_row_is_refused() {
    let stale = MANIFEST.replace("2026-12-10T11:00:00Z", "2026-12-08T11:00:00Z");
    let err = run(spec("audit-fwd-repro", &stale, &[]), &config(REGISTRY)).unwrap_err();
    assert!(err.contains("older than the 24h limit"), "{err}");
    let unsourced = MANIFEST.replace(":source \"SELECT version() on the live store\"", "");
    let err = run(spec("x", &unsourced, &[]), &config(REGISTRY)).unwrap_err();
    assert!(err.contains("no :source"), "{err}");
}

#[test]
fn an_undeclared_version_gap_is_refused() {
    let gap = MANIFEST.replace(":simulated \"26.6.1\"", ":simulated \"24.8.4.13\"");
    let err = run(spec("x", &gap, &[]), &config(REGISTRY)).unwrap_err();
    assert!(err.contains("live 26.6.1, simulated 24.8.4.13"), "{err}");
}

#[test]
fn the_gate_turns_off_by_config_or_by_a_reasoned_opt_out() {
    let off = format!("{REGISTRY}simulation:\n  enabled: false\n");
    run(spec("audit-fwd-repro", "", &[]), &config(&off)).unwrap();
    run(
        spec(
            "repro-of-a-unit-test",
            r#":not-a-simulation "a unit repro, no live system""#,
            &[],
        ),
        &config(REGISTRY),
    )
    .unwrap();
    let err = run(
        spec("repro", r#":not-a-simulation """#, &[]),
        &config(REGISTRY),
    )
    .unwrap_err();
    assert!(err.contains("needs a reason"), "{err}");
}

#[test]
fn a_real_agent_beside_a_carved_log_api_needs_a_rung() {
    let images = ["example/agent:4.47", "example/log-api:1.0"];
    let err = run(spec("x", "", &images), &config(REGISTRY)).unwrap_err();
    assert!(
        err.contains("hazard `control-plane-rewrites-endpoint`")
            && err.contains("endpoint-stub registered-agent"),
        "{err}"
    );
    run(
        spec("x", r#":rungs ("endpoint-stub")"#, &images),
        &config(REGISTRY),
    )
    .unwrap();
    run(spec("x", "", &["example/log-api:1.0"]), &config(REGISTRY)).unwrap();
    let off = REGISTRY.replace(
        "  - id: control-plane-rewrites-endpoint\n",
        "  - id: control-plane-rewrites-endpoint\n    enabled: false\n",
    );
    run(spec("x", "", &images), &config(&off)).unwrap();
}

#[test]
fn the_record_carries_the_fidelity_table_and_a_stable_hash() {
    let s = spec("x", MANIFEST, &[]);
    let r = simulation::record(&s).unwrap();
    assert_eq!(r.subject, "tenant-x");
    assert_eq!(r.fidelity.len(), 1);
    assert!(r.manifest_hash.starts_with("blake3:"));
    assert_eq!(
        r.manifest_hash,
        simulation::record(&s).unwrap().manifest_hash
    );
    let other = spec(
        "x",
        &MANIFEST.replace("26.6.1\" :simulated", "26.6.2\" :simulated"),
        &[],
    );
    assert_ne!(
        r.manifest_hash,
        simulation::record(&other).unwrap().manifest_hash
    );
    assert!(simulation::record(&spec("x", "", &[])).is_none());
}
