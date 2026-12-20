use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::lease::{self, micro};

pub const HOLD: &str = "hold.json";
pub const DEADLINE: &str = "ensaio.pleme.io/deadline";
pub const NODEPOOL_LABEL: &str = "karpenter.sh/nodepool";
pub const NODEPOOL_RESOURCE: &str = "nodepool.v1.karpenter.sh";
pub const NODECLAIM_RESOURCE: &str = "nodeclaims.karpenter.sh";
pub const REQUEST: &str = "ensaio.pleme.io/extend-request";
pub const ANSWERED: &str = "ensaio.pleme.io/extend-answered";
pub const GRANTED: &str = "ensaio.pleme.io/extend-granted";
pub const REFUSED: &str = "ensaio.pleme.io/extend-refused";
pub const REQUESTS: &str = "ensaio.pleme.io/extend-requests";
pub const MAX_TOTAL: &str = "ensaio.pleme.io/extend-max-total";
pub const ALLOW_NODE_EXPIRY: &str = "ensaio.pleme.io/extend-allow-node-expiry";
pub const HELD: &str = "ensaio.pleme.io/deadline-held";
pub const HELD_REFUSED: &str = "ensaio.pleme.io/deadline-held-refused";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Hold {
    pub until: String,
    pub source: String,
    pub at: String,
}

#[must_use]
pub fn read_hold(dir: &Path) -> Option<DateTime<Utc>> {
    let h: Hold = serde_json::from_slice(&std::fs::read(dir.join(HOLD)).ok()?).ok()?;
    DateTime::parse_from_rfc3339(&h.until)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

pub fn write_hold(dir: &Path, until: DateTime<Utc>, source: &str) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let body = Hold {
        until: micro(until),
        source: source.into(),
        at: micro(Utc::now()),
    };
    let tmp = dir.join(format!("{HOLD}.tmp"));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&body).unwrap_or_default())
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, dir.join(HOLD)).map_err(|e| format!("{}: {e}", dir.display()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    By(Duration),
    Until(DateTime<Utc>),
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NodeExpiry {
    pub claim: String,
    pub node: String,
    pub pool: String,
    pub expires: Option<String>,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(
    tag = "refused",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum Refusal {
    NoLease {
        run: String,
    },
    Finished {
        run: String,
    },
    NotHolder {
        lease: String,
        holder: String,
        operator: String,
    },
    NotLater {
        requested: String,
        current: String,
    },
    PastCap {
        requested: String,
        started: String,
        cap: String,
        latest: String,
    },
    NodesExpireFirst {
        deadline: String,
        nodes: Vec<NodeExpiry>,
    },
    PoolDisruptable {
        pool: String,
        budgets: Value,
    },
    Lapsed {
        lease: String,
        expired: String,
    },
    StopWindow(super::stopwindow::Crossing),
    Credential {
        reason: String,
    },
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoLease { run } => write!(
                f,
                "refused: run `{run}` recorded no lease; only a leased run can be extended"
            ),
            Self::Finished { run } => {
                write!(
                    f,
                    "refused: run `{run}` finished; there is no hold to extend"
                )
            }
            Self::NotHolder {
                lease,
                holder,
                operator,
            } => write!(
                f,
                "refused: lease `{lease}` is held by `{holder}`, not by `{operator}`"
            ),
            Self::NotLater { requested, current } => write!(
                f,
                "refused: {requested} is not later than the current hold end {current}"
            ),
            Self::PastCap {
                requested,
                started,
                cap,
                latest,
            } => write!(
                f,
                "refused: {requested} is past the cap of {cap} from the run start {started}; the latest allowed end is {latest} (extend.maxTotal)"
            ),
            Self::NodesExpireFirst { deadline, nodes } => write!(
                f,
                "refused: {} node(s) expire before {deadline} and a NodeClaim's expireAfter cannot change: {}; pass --allow-node-expiry to extend anyway",
                nodes.len(),
                nodes
                    .iter()
                    .map(|n| format!(
                        "{} (pool {}, expires {})",
                        n.node,
                        n.pool,
                        n.expires.as_deref().unwrap_or("never")
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::PoolDisruptable { pool, budgets } => write!(
                f,
                "refused: NodePool `{pool}` has disruption budgets {budgets} with no nodes \"0\" budget over Drifted; patching its expireAfter would drift and replace its nodes"
            ),
            Self::Lapsed { lease, expired } => write!(
                f,
                "refused: renewing lease `{lease}` lapsed at {expired}; its holder stopped renewing, so the run is the reaper's"
            ),
            Self::StopWindow(c) => c.fmt(f),
            Self::Credential { reason } => f.write_str(reason),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtendError {
    Refused(Refusal),
    Failed(String),
}

impl std::fmt::Display for ExtendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(r) => r.fmt(f),
            Self::Failed(e) => f.write_str(e),
        }
    }
}

impl From<String> for ExtendError {
    fn from(e: String) -> Self {
        Self::Failed(e)
    }
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PoolExtended {
    pub context: String,
    pub name: String,
    pub from: String,
    pub to: Option<String>,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExtendReport {
    pub run: String,
    pub at: String,
    pub from: String,
    pub until: String,
    pub lease: String,
    pub pools: Vec<PoolExtended>,
    pub nodes: Vec<NodeExpiry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder: Option<HolderAck>,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(
    tag = "holder",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum HolderAck {
    HeldByRunningWait { until: String },
    RefusedByRunningWait { until: String, reason: String },
    NoLiveHolder { until: String, waited: String },
}

impl std::fmt::Display for HolderAck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HeldByRunningWait { until } => {
                write!(
                    f,
                    "held-by-running-wait: the running wait holds until {until}"
                )
            }
            Self::RefusedByRunningWait { until, reason } => write!(
                f,
                "refused-by-running-wait: the running wait keeps its own end, not {until}: {reason}"
            ),
            Self::NoLiveHolder { until, waited } => write!(
                f,
                "no-live-holder: no running wait acknowledged {until} within {waited}; the run may undo at its own end"
            ),
        }
    }
}

#[must_use]
pub fn granted(lease: &Value) -> Option<(&str, DateTime<Utc>)> {
    let raw = annotation(lease, DEADLINE)?;
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|t| (raw, t.with_timezone(&Utc)))
}

#[must_use]
pub fn allows_node_expiry(lease: &Value) -> bool {
    annotation(lease, ALLOW_NODE_EXPIRY) == Some("true")
}

#[must_use]
pub fn answered_deadline(lease: &Value) -> Option<&str> {
    annotation(lease, HELD)
}

#[must_use]
pub fn held_patch(deadline: &str, refusal: Option<&str>) -> Value {
    json!({"metadata": {"annotations": {HELD: deadline, HELD_REFUSED: refusal}}})
}

#[must_use]
pub fn holder_ack(lease: &Value, until: &str) -> Option<HolderAck> {
    if annotation(lease, HELD) != Some(until) {
        return None;
    }
    Some(match annotation(lease, HELD_REFUSED) {
        Some(reason) => HolderAck::RefusedByRunningWait {
            until: until.into(),
            reason: reason.into(),
        },
        None => HolderAck::HeldByRunningWait {
            until: until.into(),
        },
    })
}

pub fn deadline(
    ask: Ask,
    current: DateTime<Utc>,
    started: DateTime<Utc>,
    cap: Duration,
) -> Result<DateTime<Utc>, Refusal> {
    let want = match ask {
        Ask::By(d) => current + chrono::Duration::from_std(d).unwrap_or(chrono::Duration::MAX),
        Ask::Until(t) => t,
    };
    if want <= current {
        return Err(Refusal::NotLater {
            requested: micro(want),
            current: micro(current),
        });
    }
    let latest = started + chrono::Duration::from_std(cap).unwrap_or(chrono::Duration::MAX);
    if want > latest {
        return Err(Refusal::PastCap {
            requested: micro(want),
            started: micro(started),
            cap: humantime::format_duration(cap).to_string(),
            latest: micro(latest),
        });
    }
    Ok(want)
}

#[must_use]
pub fn started(lease: &Value) -> Option<DateTime<Utc>> {
    lease
        .pointer("/spec/acquireTime")
        .and_then(Value::as_str)
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Utc))
}

#[must_use]
pub fn current_end(
    hold: Option<DateTime<Utc>>,
    lease: &Value,
    now: DateTime<Utc>,
) -> DateTime<Utc> {
    hold.or_else(|| lease::expires_at(lease))
        .map_or(now, |t| t.max(now))
}

pub fn expire_after(v: &str) -> Result<Option<Duration>, String> {
    if v == "Never" {
        return Ok(None);
    }
    humantime::parse_duration(v)
        .map(Some)
        .map_err(|e| format!("expireAfter `{v}`: {e}"))
}

pub fn claim_expiry(claim: &Value) -> Result<Option<DateTime<Utc>>, String> {
    let name = claim
        .pointer("/metadata/name")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let Some(after) = claim.pointer("/spec/expireAfter").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(d) = expire_after(after)? else {
        return Ok(None);
    };
    let born = claim
        .pointer("/metadata/creationTimestamp")
        .and_then(Value::as_str)
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .ok_or_else(|| format!("NodeClaim `{name}`: no creationTimestamp"))?
        .with_timezone(&Utc);
    Ok(Some(
        born + chrono::Duration::from_std(d).map_err(|e| e.to_string())?,
    ))
}

#[must_use]
pub fn node_of(claim: &Value, pool: &str) -> NodeExpiry {
    let claim_name = claim
        .pointer("/metadata/name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    NodeExpiry {
        node: claim
            .pointer("/status/nodeName")
            .and_then(Value::as_str)
            .map_or_else(|| claim_name.clone(), str::to_string),
        claim: claim_name,
        pool: pool.into(),
        expires: claim_expiry(claim).ok().flatten().map(micro),
    }
}

#[must_use]
pub fn budget_closed(pool: &Value) -> bool {
    pool.pointer("/spec/disruption/budgets")
        .and_then(Value::as_array)
        .is_some_and(|b| {
            b.iter().any(|x| {
                x.get("nodes").and_then(Value::as_str) == Some("0")
                    && x.get("reasons")
                        .and_then(Value::as_array)
                        .is_none_or(|r| r.iter().any(|w| w.as_str() == Some("Drifted")))
            })
        })
}

#[must_use]
pub fn needed_expire_after(
    current: Option<Duration>,
    until: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<String> {
    let need = (until - now).to_std().unwrap_or_default();
    let mins = need.as_secs().div_ceil(60).max(1);
    match current {
        None => None,
        Some(c) if c.as_secs() >= mins * 60 => None,
        Some(_) => Some(format!("{mins}m")),
    }
}

#[must_use]
pub fn expire_after_patch(v: &str) -> Value {
    json!({"spec": {"template": {"spec": {"expireAfter": v}}}})
}

#[must_use]
pub fn lease_patch(
    until: DateTime<Utc>,
    now: DateTime<Utc>,
    renewal: lease::Renewal,
    live: &Value,
    allow_node_expiry: bool,
) -> Value {
    let expires = match renewal {
        lease::Renewal::Fixed => until,
        lease::Renewal::Renewing => lease::expires_at(live).map_or(until, |e| e.min(until)),
    };
    json!({
        "metadata": {"annotations": {
            lease::EXPIRES: micro(expires),
            DEADLINE: micro(until),
            ALLOW_NODE_EXPIRY: allow_node_expiry.then_some("true"),
        }},
        "spec": {"renewTime": micro(now)},
    })
}

pub fn pick_run(leases: &[Value], operator: &str, run: Option<&str>) -> Result<String, String> {
    if let Some(r) = run {
        return Ok(r.to_string());
    }
    let mine: Vec<&str> = leases
        .iter()
        .filter(|l| lease::held_by(l, operator))
        .filter_map(|l| lease::run_of(l))
        .collect();
    match mine.as_slice() {
        [one] => Ok((*one).to_string()),
        [] => Err(format!("no visita lease held by `{operator}`; pass --run")),
        many => Err(format!(
            "{} visita leases held by `{operator}` ({}); pass --run",
            many.len(),
            many.join(", ")
        )),
    }
}

fn annotation<'a>(lease: &'a Value, key: &str) -> Option<&'a str> {
    lease
        .pointer("/metadata/annotations")
        .and_then(|a| a.get(key))
        .and_then(Value::as_str)
}

#[must_use]
pub fn pending_request(lease: &Value) -> Option<&str> {
    annotation(lease, REQUEST)
        .map(str::trim)
        .filter(|r| !r.is_empty() && annotation(lease, ANSWERED) != Some(*r))
}

pub fn parse_request(raw: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(raw)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| format!("refused: {REQUEST} `{raw}` is not an RFC3339 time: {e}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Granted(String),
    Refused(String),
}

#[must_use]
pub fn answer_patch(request: &str, answer: &Answer) -> Value {
    let (granted, refused) = match answer {
        Answer::Granted(until) => (json!(until), Value::Null),
        Answer::Refused(why) => (Value::Null, json!(why)),
    };
    json!({"metadata": {"annotations": {ANSWERED: request, GRANTED: granted, REFUSED: refused}}})
}
