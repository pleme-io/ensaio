use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::{Observation, Observations, Verdict};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct SinkReport {
    pub sink: String,
    pub acked: usize,
    pub delivered: usize,
    pub missing: Vec<String>,
    pub duplicates: BTreeMap<String, u64>,
    pub unexpected: Vec<String>,
    pub gaps: Vec<(u64, u64)>,
}

impl SinkReport {
    #[must_use]
    pub fn duplicate_count(&self) -> u64 {
        self.duplicates.values().sum()
    }
}

pub trait LedgerChecker {
    fn check(&self, sink: &str, acked: &[String], delivered: &[String]) -> SinkReport;
}

pub struct SetChecker;

impl LedgerChecker for SetChecker {
    fn check(&self, sink: &str, acked: &[String], delivered: &[String]) -> SinkReport {
        let want: BTreeSet<&String> = acked.iter().collect();
        let mut seen: BTreeMap<&String, u64> = BTreeMap::new();
        for d in delivered {
            *seen.entry(d).or_default() += 1;
        }
        let missing: Vec<String> = want
            .iter()
            .filter(|a| !seen.contains_key(*a))
            .map(|a| (*a).clone())
            .collect();
        let duplicates = seen
            .iter()
            .filter(|(_, n)| **n > 1)
            .map(|(k, n)| ((*k).clone(), n - 1))
            .collect();
        let unexpected = seen
            .keys()
            .filter(|k| !want.contains(*k))
            .map(|k| (*k).clone())
            .collect();
        SinkReport {
            sink: sink.to_string(),
            acked: want.len(),
            delivered: delivered.len(),
            gaps: gaps(&missing),
            missing,
            duplicates,
            unexpected,
        }
    }
}

#[must_use]
pub fn gaps(missing: &[String]) -> Vec<(u64, u64)> {
    let mut n: Vec<u64> = missing.iter().filter_map(|m| m.parse().ok()).collect();
    n.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for x in n {
        match out.last_mut() {
            Some((_, hi)) if *hi + 1 == x => *hi = x,
            _ => out.push((x, x)),
        }
    }
    out
}

fn ids(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| match x {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn read(out: &str, checker: &dyn LedgerChecker) -> Result<Vec<SinkReport>, String> {
    let v: Value = serde_json::from_str(out.trim())
        .map_err(|e| format!("the verifier did not print JSON: {e}"))?;
    let acked = v
        .get("acked")
        .filter(|a| a.is_array())
        .map(ids)
        .ok_or("the verifier's JSON has no `acked` list")?;
    let sinks = v
        .get("sinks")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
        .ok_or("the verifier's JSON has no `sinks` object (sink name -> delivered ids)")?;
    Ok(sinks
        .iter()
        .map(|(name, delivered)| checker.check(name, &acked, &ids(delivered)))
        .collect())
}

fn head(v: &[String]) -> String {
    let shown: Vec<&str> = v.iter().take(10).map(String::as_str).collect();
    if v.len() > shown.len() {
        format!("{} … (+{})", shown.join(", "), v.len() - shown.len())
    } else {
        shown.join(", ")
    }
}

#[must_use]
pub fn judge(reports: &[SinkReport], planted: &str, max_duplicates: u64) -> Verdict {
    let blind: Vec<&str> = reports
        .iter()
        .filter(|r| !r.missing.iter().any(|m| m == planted))
        .map(|r| r.sink.as_str())
        .collect();
    if reports.is_empty() || !blind.is_empty() {
        return Verdict::Skipped {
            reason: format!(
                "unobserved (blind): the planted gap `{planted}` was not reported missing by {}; a verifier that misses a planted gap proves nothing by reporting zero",
                if reports.is_empty() {
                    "any sink".to_string()
                } else {
                    blind.join(", ")
                }
            ),
        };
    }
    let mut subjects = Vec::new();
    let mut findings = Vec::new();
    for r in reports {
        let lost: Vec<String> = r
            .missing
            .iter()
            .filter(|m| *m != planted)
            .cloned()
            .collect();
        subjects.push(Observation::new(format!(
            "sink {}: acked {}, delivered {}, missing {} (planted gap `{planted}` seen), duplicates {}, unexpected {}, gaps {}",
            r.sink,
            r.acked.saturating_sub(1),
            r.delivered,
            lost.len(),
            r.duplicate_count(),
            r.unexpected.len(),
            r.gaps.len()
        )));
        if !lost.is_empty() {
            findings.push(Observation::new(format!(
                "sink {}: {} acked record(s) never delivered: {}",
                r.sink,
                lost.len(),
                head(&lost)
            )));
        }
        if r.duplicate_count() > max_duplicates {
            findings.push(Observation::new(format!(
                "sink {}: {} duplicate deliveries, more than :max-duplicates {max_duplicates}",
                r.sink,
                r.duplicate_count()
            )));
        }
    }
    Verdict::judge(Observations::scope(subjects), findings)
}
