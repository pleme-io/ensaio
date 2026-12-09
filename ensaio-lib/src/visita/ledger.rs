use serde::Deserialize;
use serde_json::Value;
use vendaval::ledger::{
    AckLedger, Acks, ControlError, Deliveries, KeyRun, RecordKey, SeqRange, SinkReport, StreamId,
    positive_control_with,
};

use crate::types::{Observation, Observations, Verdict};

pub trait LedgerChecker {
    fn check(&self, acks: &AckLedger, sink: &str, deliveries: Deliveries) -> SinkReport;
}

pub struct VendavalChecker;

impl LedgerChecker for VendavalChecker {
    fn check(&self, acks: &AckLedger, sink: &str, deliveries: Deliveries) -> SinkReport {
        acks.check(sink, deliveries)
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Key {
    Text(String),
    Typed {
        producer: u64,
        incarnation: u64,
        sequence: u64,
        #[serde(default, rename = "streamSeq")]
        stream_seq: Option<u64>,
    },
}

fn numbers(s: &str, n: usize) -> Option<Vec<u64>> {
    let v: Vec<u64> = s
        .split('/')
        .map(|x| x.trim().parse().ok())
        .collect::<Option<_>>()?;
    (v.len() == n).then_some(v)
}

fn key(raw: &Value) -> Result<(RecordKey, Option<u64>), String> {
    match Key::deserialize(raw).map_err(|e| format!("`{raw}` is not a record key: {e}"))? {
        Key::Text(t) => numbers(&t, 3)
            .map(|v| (RecordKey::new(v[0], v[1], v[2]), None))
            .ok_or_else(|| format!("`{t}` is not producer/incarnation/sequence")),
        Key::Typed {
            producer,
            incarnation,
            sequence,
            stream_seq,
        } => Ok((RecordKey::new(producer, incarnation, sequence), stream_seq)),
    }
}

pub fn parse_gap(s: &str) -> Result<(StreamId, SeqRange), String> {
    let bad = || {
        format!(
            ":planted-gap `{s}` is not producer/incarnation/sequence or producer/incarnation/first-last"
        )
    };
    let (head, tail) = s.rsplit_once('/').ok_or_else(bad)?;
    let stream = numbers(head, 2).ok_or_else(bad)?;
    let (first, last) = match tail.split_once('-') {
        Some((a, b)) => (
            a.trim().parse().map_err(|_| bad())?,
            b.trim().parse().map_err(|_| bad())?,
        ),
        None => {
            let n = tail.trim().parse().map_err(|_| bad())?;
            (n, n)
        }
    };
    let range = SeqRange::new(first, last).ok_or_else(bad)?;
    Ok((StreamId::new(stream[0], stream[1]), range))
}

pub struct Ledger {
    pub acks: AckLedger,
    pub acked: Vec<RecordKey>,
    pub sinks: Vec<(String, Vec<RecordKey>)>,
}

impl Ledger {
    fn deliveries(keys: &[RecordKey]) -> Deliveries {
        keys.iter().copied().collect()
    }
}

pub fn read(out: &str) -> Result<Ledger, String> {
    let v: Value = serde_json::from_str(out.trim())
        .map_err(|e| format!("the verifier did not print JSON: {e}"))?;
    let acked_raw = v
        .get("acked")
        .and_then(Value::as_array)
        .ok_or("the verifier's JSON has no `acked` list")?;
    let sinks_raw = v
        .get("sinks")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
        .ok_or("the verifier's JSON has no `sinks` object (sink name -> delivered keys)")?;
    let mut acks = Acks::new();
    let mut acked = Vec::new();
    for raw in acked_raw {
        let (k, seq) = key(raw)?;
        acks.push(k, seq);
        acked.push(k);
    }
    let mut sinks = Vec::new();
    for (name, raw) in sinks_raw {
        let keys = raw
            .as_array()
            .ok_or_else(|| format!("sink `{name}` is not a list of keys"))?
            .iter()
            .map(|k| key(k).map(|(k, _)| k))
            .collect::<Result<Vec<_>, _>>()?;
        sinks.push((name.clone(), keys));
    }
    Ok(Ledger {
        acks: acks.seal(),
        acked,
        sinks,
    })
}

fn within(r: &KeyRun, stream: StreamId, gap: SeqRange) -> bool {
    r.stream() == stream && r.first >= gap.first && r.last <= gap.last
}

fn reports_gap(r: &SinkReport, stream: StreamId, gap: SeqRange) -> bool {
    let covered: u64 = r
        .missing_keys
        .iter()
        .filter(|k| k.stream() == stream)
        .map(|k| {
            let (lo, hi) = (k.first.max(gap.first), k.last.min(gap.last));
            if lo <= hi { hi - lo + 1 } else { 0 }
        })
        .sum();
    covered == gap.len()
}

fn runs(v: &[KeyRun]) -> String {
    let shown: Vec<String> = v
        .iter()
        .take(10)
        .map(|r| {
            if r.first == r.last {
                format!("{}/{}/{}", r.producer, r.incarnation, r.first)
            } else {
                format!("{}/{}/{}-{}", r.producer, r.incarnation, r.first, r.last)
            }
        })
        .collect();
    if v.len() > shown.len() {
        format!("{} … (+{} runs)", shown.join(", "), v.len() - shown.len())
    } else {
        shown.join(", ")
    }
}

pub struct Judged {
    pub reports: Vec<SinkReport>,
    pub verdict: Verdict,
}

#[must_use]
pub fn judge(
    l: &Ledger,
    checker: &dyn LedgerChecker,
    planted: (StreamId, SeqRange),
    max_duplicates: u64,
) -> Judged {
    let (stream, gap) = planted;
    let reports: Vec<SinkReport> = l
        .sinks
        .iter()
        .map(|(name, keys)| checker.check(&l.acks, name, Ledger::deliveries(keys)))
        .collect();
    let blind = |reason: String| Judged {
        reports: reports.clone(),
        verdict: Verdict::Skipped {
            reason: format!("unobserved (blind): {reason}"),
        },
    };
    let not_seen: Vec<&str> = reports
        .iter()
        .filter(|r| !reports_gap(r, stream, gap))
        .map(|r| r.sink.as_str())
        .collect();
    if !not_seen.is_empty() {
        return blind(format!(
            "the planted gap {}/{}/{}-{} was not reported missing by {}; a verifier that misses a planted gap proves nothing by reporting zero",
            stream.producer,
            stream.incarnation,
            gap.first,
            gap.last,
            not_seen.join(", ")
        ));
    }
    for (name, keys) in &l.sinks {
        let Some(probe) = keys.iter().find(|k| {
            l.acked.contains(k)
                && !(k.stream() == stream && gap.first <= k.sequence && k.sequence <= gap.last)
        }) else {
            continue;
        };
        if let Err(e @ ControlError::Mismatch { .. }) = positive_control_with(
            |a, s, d| checker.check(a, s, d),
            &l.acks,
            name,
            &Ledger::deliveries(keys),
            probe.stream(),
            SeqRange::single(probe.sequence),
        ) {
            return blind(format!(
                "the checker failed its positive control on sink `{name}`: {e}"
            ));
        }
    }
    let mut subjects = Vec::new();
    let mut findings = Vec::new();
    for r in &reports {
        let lost: Vec<KeyRun> = r
            .missing_keys
            .iter()
            .filter(|k| !within(k, stream, gap))
            .copied()
            .collect();
        let lost_n = r.missing.saturating_sub(gap.len());
        subjects.push(Observation::new(format!(
            "sink {}: delivered {} ({} distinct), missing {lost_n} besides the planted gap, duplicates {}, unexpected {}, gapped streams {}",
            r.sink,
            r.delivered,
            r.distinct,
            r.duplicates,
            r.unexpected,
            r.gaps.len()
        )));
        if lost_n > 0 {
            findings.push(Observation::new(format!(
                "sink {}: {lost_n} acked record(s) never delivered: {}",
                r.sink,
                runs(&lost)
            )));
        }
        if r.duplicates > max_duplicates {
            findings.push(Observation::new(format!(
                "sink {}: {} duplicate deliveries, more than :max-duplicates {max_duplicates}",
                r.sink, r.duplicates
            )));
        }
    }
    Judged {
        verdict: Verdict::judge(Observations::scope(subjects), findings),
        reports,
    }
}
