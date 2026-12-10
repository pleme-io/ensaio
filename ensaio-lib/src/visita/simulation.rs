use serde::{Deserialize, Serialize};
use vendaval::fidelity::{self, FidelityRow, Policy, Simulation};

use super::config::{Hazard, SimulationPolicy, VisitaConfig};
use super::spec::{Action, VisitaSpec};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SimulationRecord {
    pub subject: String,
    pub manifest_hash: String,
    pub fidelity: Vec<FidelityRow>,
    pub manifest: Simulation,
}

#[must_use]
pub fn record(spec: &VisitaSpec) -> Option<SimulationRecord> {
    spec.simulates.as_ref().map(|s| SimulationRecord {
        subject: s.subject.clone(),
        manifest_hash: manifest_hash(s),
        fidelity: s.fidelity.clone(),
        manifest: s.clone(),
    })
}

#[must_use]
pub fn manifest_hash(s: &Simulation) -> String {
    format!(
        "blake3:{}",
        blake3::hash(fidelity::canonical(s).as_bytes()).to_hex()
    )
}

fn looks_like(spec: &VisitaSpec, policy: &SimulationPolicy) -> Option<String> {
    let name = spec.name.to_ascii_lowercase();
    let claim = spec.claim.to_ascii_lowercase();
    policy
        .name_patterns
        .iter()
        .find(|p| {
            let p = p.to_ascii_lowercase();
            name.contains(&p) || claim.contains(&p)
        })
        .cloned()
}

#[must_use]
pub fn check(spec: &VisitaSpec, policy: &SimulationPolicy, now_unix: i64) -> Vec<String> {
    if !policy.enabled {
        return Vec::new();
    }
    let max_age_secs = humantime::parse_duration(&policy.max_age)
        .map_or(Policy::default().max_age_secs, |d| d.as_secs());
    match (&spec.simulates, &spec.not_a_simulation) {
        (Some(sim), _) => fidelity::check(sim, now_unix, Policy { max_age_secs })
            .iter()
            .map(ToString::to_string)
            .collect(),
        (None, Some(why)) if why.trim().is_empty() => {
            vec![":not-a-simulation needs a reason".into()]
        }
        (None, Some(_)) => Vec::new(),
        (None, None) => looks_like(spec, policy)
            .map(|p| {
                vec![format!(
                    "`{}` reads as a simulation (matches `{p}`): declare :simulates with the version manifest, capacity manifest and fidelity table, or say :not-a-simulation \"<why>\"; simulation.enabled false in visita.yaml turns this gate off",
                    spec.name
                )]
            })
            .unwrap_or_default(),
    }
}

fn images(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let t = l.trim_start().trim_start_matches("- ").trim_start();
            t.strip_prefix("image:")
                .map(|v| v.trim().trim_matches(|c| c == '"' || c == '\'').to_string())
        })
        .collect()
}

#[must_use]
pub fn manifest_texts(spec: &VisitaSpec) -> Vec<String> {
    spec.fixtures
        .iter()
        .filter_map(|f| match &f.action {
            Some(Action::ApplyManifest { file, yaml, .. }) => yaml
                .clone()
                .or_else(|| file.as_ref().and_then(|p| std::fs::read_to_string(p).ok())),
            _ => None,
        })
        .collect()
}

#[must_use]
pub fn hazards(spec: &VisitaSpec, hazards: &[Hazard], manifests: &[String]) -> Vec<String> {
    let imgs: Vec<String> = manifests.iter().flat_map(|m| images(m)).collect();
    hazards
        .iter()
        .filter(|h| h.enabled)
        .filter(|h| {
            h.images_all
                .iter()
                .all(|any| imgs.iter().any(|i| any.iter().any(|p| i.contains(p.as_str()))))
        })
        .filter(|h| !h.satisfied_by.iter().any(|r| spec.rungs.contains(r)))
        .map(|h| {
            format!(
                "hazard `{}`: {} Declare one of :rungs ({}) once that rung is in the spec. Read: {}. Turn off: hazards[id={}].enabled false in visita.yaml",
                h.id,
                h.why,
                h.satisfied_by.join(" "),
                h.read,
                h.id
            )
        })
        .collect()
}

#[must_use]
pub fn gate(spec: &VisitaSpec, cfg: &VisitaConfig, now_unix: i64) -> Vec<String> {
    let mut out = check(spec, &cfg.simulation, now_unix);
    out.extend(hazards(spec, &cfg.hazards, &manifest_texts(spec)));
    out
}
