use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{OperatorEnvironment, list_items};
use crate::visita::command::{Verb, now};
use crate::visita::extend::{
    self, Answer, Ask, ExtendError, ExtendReport, NODECLAIM_RESOURCE, NODEPOOL_LABEL, NodeExpiry,
    PoolExtended, Refusal,
};
use crate::visita::lease::{self, RunPlan, micro};
use crate::visita::manifest::ObjectRef;

struct LivePool {
    context: String,
    name: String,
    current: Option<Duration>,
    raw: String,
}

impl OperatorEnvironment<'_> {
    #[must_use]
    pub fn with_hold_poll(mut self, poll: Duration) -> Self {
        self.hold_poll = poll.max(Duration::from_millis(10));
        self
    }

    pub(super) fn hold_dir(&self) -> Option<std::path::PathBuf> {
        self.plan.borrow().as_ref().map(|(d, _)| d.clone())
    }

    pub(super) fn hold_until(&self) -> Option<DateTime<Utc>> {
        self.hold_dir().and_then(|d| extend::read_hold(&d))
    }

    pub fn hold(&self, d: Duration) -> Result<DateTime<Utc>, String> {
        let own = Utc::now() + chrono::Duration::from_std(d).map_err(|e| e.to_string())?;
        if let Some(c) = super::super::stopwindow::crossing(&self.stop_windows, Utc::now(), own)? {
            return Err(c.to_string());
        }
        if let Some(dir) = self.hold_dir()
            && extend::read_hold(&dir).is_none_or(|h| h < own)
            && let Err(e) = extend::write_hold(&dir, own, "wait")
        {
            self.op
                .evidence()
                .note(&serde_json::json!({"at": now(), "hold": "unwritten", "error": e}));
        }
        loop {
            let _ = self.follow_deadline();
            self.tick();
            if let Some(why) = self.guard_tripped() {
                return Err(why);
            }
            let end = self.hold_until().map_or(own, |h| h.max(own));
            let left = (end - Utc::now()).to_std().unwrap_or_default();
            if left.is_zero() {
                return Ok(end);
            }
            self.sleep_slice(left, Instant::now() + left.min(self.hold_poll));
        }
    }

    fn lease_object(r: &lease::LeaseRef) -> ObjectRef {
        ObjectRef {
            api_version: "coordination.k8s.io/v1".into(),
            kind: "Lease".into(),
            name: r.name.clone(),
            uid: r.uid.clone(),
        }
    }

    pub fn follow_deadline(&self) -> Option<Answer> {
        let (cap, operator) = self.follow.clone()?;
        if self
            .follow_seen
            .borrow()
            .is_some_and(|t| t.elapsed() < self.hold_poll)
        {
            return None;
        }
        *self.follow_seen.borrow_mut() = Some(Instant::now());
        let (r, _) = self.lease.borrow().clone()?;
        let mut plan = self.plan.borrow().as_ref().map(|(_, p)| p.clone())?;
        plan.lease = Some(r.clone());
        let live = self
            .read_object(
                "extend:deadline:read",
                &r.context,
                &r.namespace,
                &Self::lease_object(&r),
            )
            .ok()
            .flatten()?;
        let (raw, want) = extend::granted(&live)?;
        let raw = raw.to_string();
        if extend::answered_deadline(&live) == Some(raw.as_str()) {
            return None;
        }
        let answer = if self.hold_until().is_some_and(|h| h >= want) {
            Answer::Granted(raw.clone())
        } else {
            match self.extend(
                &plan,
                Ask::Until(want),
                cap,
                extend::allows_node_expiry(&live),
                &operator,
            ) {
                Ok(report) => Answer::Granted(report.until),
                Err(ExtendError::Refused(why)) => Answer::Refused(why.to_string()),
                Err(ExtendError::Failed(e)) => {
                    self.op.evidence().note(&serde_json::json!({
                        "at": now(), "deadline": raw, "follow": "deferred", "error": e,
                    }));
                    return None;
                }
            }
        };
        let refusal = match &answer {
            Answer::Granted(_) => None,
            Answer::Refused(why) => Some(why.as_str()),
        };
        let wrote = self.act(
            "extend:deadline:held",
            &Verb::MergePatch {
                context: r.context.clone(),
                namespace: r.namespace.clone(),
                resource: "leases.coordination.k8s.io".into(),
                name: r.name.clone(),
                patch: extend::held_patch(&raw, refusal).to_string(),
                subresource: None,
            },
        );
        self.op.evidence().note(&serde_json::json!({
            "at": now(), "deadline": raw,
            "follow": if refusal.is_some() { "refused" } else { "held" },
            "detail": refusal,
            "recorded": wrote.as_ref().map_or_else(|e| e.clone(), |_| "ok".into()),
        }));
        Some(answer)
    }

    #[must_use]
    pub fn await_holder(
        &self,
        plan: &RunPlan,
        until: &str,
        timeout: Duration,
        poll: Duration,
    ) -> extend::HolderAck {
        let start = Instant::now();
        let none = || extend::HolderAck::NoLiveHolder {
            until: until.into(),
            waited: humantime::format_duration(Duration::from_secs(start.elapsed().as_secs()))
                .to_string(),
        };
        let Some(r) = &plan.lease else {
            return none();
        };
        loop {
            match self.read_object(
                "extend:holder:read",
                &r.context,
                &r.namespace,
                &Self::lease_object(r),
            ) {
                Ok(None) => return none(),
                Ok(Some(live)) => {
                    if let Some(a) = extend::holder_ack(&live, until) {
                        return a;
                    }
                }
                Err(_) => {}
            }
            let left = timeout.saturating_sub(start.elapsed());
            if left.is_zero() {
                return none();
            }
            std::thread::sleep(poll.max(Duration::from_millis(10)).min(left));
        }
    }

    pub fn answer_extend_request(&self) -> Option<Answer> {
        let (cap, operator) = self.extend_requests.clone()?;
        if self
            .request_seen
            .borrow()
            .is_some_and(|t| t.elapsed() < self.hold_poll)
        {
            return None;
        }
        *self.request_seen.borrow_mut() = Some(Instant::now());
        let (r, _) = self.lease.borrow().clone()?;
        let mut plan = self.plan.borrow().as_ref().map(|(_, p)| p.clone())?;
        plan.lease = Some(r.clone());
        let o = ObjectRef {
            api_version: "coordination.k8s.io/v1".into(),
            kind: "Lease".into(),
            name: r.name.clone(),
            uid: r.uid.clone(),
        };
        let live = self
            .read_object("extend:request:read", &r.context, &r.namespace, &o)
            .ok()
            .flatten()?;
        let request = extend::pending_request(&live)?.to_string();
        let answer = match extend::parse_request(&request) {
            Err(why) => Answer::Refused(why),
            Ok(t) => match self.extend(&plan, Ask::Until(t), cap, false, &operator) {
                Ok(report) => Answer::Granted(report.until),
                Err(ExtendError::Refused(why)) => Answer::Refused(why.to_string()),
                Err(ExtendError::Failed(e)) => {
                    self.op.evidence().note(&serde_json::json!({
                        "at": now(), "extendRequest": request, "answer": "deferred", "error": e,
                    }));
                    return None;
                }
            },
        };
        let wrote = self.act(
            "extend:request:answer",
            &Verb::MergePatch {
                context: r.context.clone(),
                namespace: r.namespace.clone(),
                resource: "leases.coordination.k8s.io".into(),
                name: r.name.clone(),
                patch: extend::answer_patch(&request, &answer).to_string(),
                subresource: None,
            },
        );
        let (word, detail) = match &answer {
            Answer::Granted(u) => ("granted", u.as_str()),
            Answer::Refused(w) => ("refused", w.as_str()),
        };
        self.op.evidence().note(&serde_json::json!({
            "at": now(), "extendRequest": request, "answer": word, "detail": detail,
            "recorded": wrote.as_ref().map_or_else(|e| e.clone(), |_| "ok".into()),
        }));
        Some(answer)
    }

    fn live_pools(&self, plan: &RunPlan) -> Result<Vec<(LivePool, Value)>, String> {
        let carved = plan
            .ledger
            .get("nodepools")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for entry in carved.values() {
            let (Some(context), Some(name)) = (
                entry.get("context").and_then(Value::as_str),
                entry.get("name").and_then(Value::as_str),
            ) else {
                continue;
            };
            let o = ObjectRef {
                api_version: "karpenter.sh/v1".into(),
                kind: "NodePool".into(),
                name: name.into(),
                uid: None,
            };
            let Some(live) = self.read_object("extend:nodepool:read", context, "default", &o)?
            else {
                continue;
            };
            let raw = live
                .pointer("/spec/template/spec/expireAfter")
                .and_then(Value::as_str)
                .unwrap_or("Never")
                .to_string();
            out.push((
                LivePool {
                    context: context.into(),
                    name: name.into(),
                    current: extend::expire_after(&raw)?,
                    raw,
                },
                live,
            ));
        }
        Ok(out)
    }

    fn pool_nodes(&self, pool: &LivePool) -> Result<Vec<NodeExpiry>, String> {
        let v = self.op.json(
            "extend:nodeclaims",
            &Verb::Get {
                context: pool.context.clone(),
                namespace: "default".into(),
                resources: NODECLAIM_RESOURCE.into(),
                selector: Some(format!("{NODEPOOL_LABEL}={}", pool.name)),
            },
        )?;
        list_items(&v)
            .iter()
            .map(|c| {
                extend::claim_expiry(c)?;
                Ok(extend::node_of(c, &pool.name))
            })
            .collect()
    }

    pub fn extend(
        &self,
        plan: &RunPlan,
        ask: Ask,
        cap: Duration,
        allow_node_expiry: bool,
        operator: &str,
    ) -> Result<ExtendReport, ExtendError> {
        let refused = |r: Refusal| Err(ExtendError::Refused(r));
        let Some(r) = &plan.lease else {
            return refused(Refusal::NoLease {
                run: plan.run.clone(),
            });
        };
        if plan.finished {
            return refused(Refusal::Finished {
                run: plan.run.clone(),
            });
        }
        let dir = self
            .hold_dir()
            .ok_or_else(|| ExtendError::Failed("extend needs the run's plan directory".into()))?;
        let o = ObjectRef {
            api_version: "coordination.k8s.io/v1".into(),
            kind: "Lease".into(),
            name: r.name.clone(),
            uid: r.uid.clone(),
        };
        let live = self
            .read_object("extend:lease:read", &r.context, &r.namespace, &o)?
            .ok_or_else(|| {
                ExtendError::Failed(format!(
                    "lease `{}` is gone; the run was reaped or released",
                    r.name
                ))
            })?;
        let holder = lease::holder(&live).unwrap_or_default().to_string();
        if !o.is(&live) || holder != r.holder || !lease::held_by(&live, operator) {
            return refused(Refusal::NotHolder {
                lease: r.name.clone(),
                holder,
                operator: operator.into(),
            });
        }
        let at = Utc::now();
        let renewal = lease::Renewal::of(&live);
        if renewal == lease::Renewal::Renewing && lease::expired(&live, at) {
            return refused(Refusal::Lapsed {
                lease: r.name.clone(),
                expired: lease::expires_at(&live).map_or_else(|| "?".into(), micro),
            });
        }
        let started = extend::started(&live).ok_or_else(|| {
            ExtendError::Failed(format!("lease `{}` has no spec.acquireTime", r.name))
        })?;
        let from = extend::current_end(extend::read_hold(&dir), &live, at);
        let until = extend::deadline(ask, from, started, cap).map_err(ExtendError::Refused)?;
        if let Some(c) = super::super::stopwindow::crossing(&self.stop_windows, from, until)? {
            return refused(Refusal::StopWindow(c));
        }
        if let Some(reason) = self.credential_refusal(until) {
            return refused(Refusal::Credential { reason });
        }

        let pools = self.live_pools(plan)?;
        for (p, live_pool) in &pools {
            if extend::needed_expire_after(p.current, until, at).is_some()
                && !extend::budget_closed(live_pool)
            {
                return refused(Refusal::PoolDisruptable {
                    pool: p.name.clone(),
                    budgets: live_pool
                        .pointer("/spec/disruption/budgets")
                        .cloned()
                        .unwrap_or(Value::Null),
                });
            }
        }
        let mut nodes = Vec::new();
        for (p, _) in &pools {
            nodes.extend(self.pool_nodes(p)?);
        }
        let short: Vec<NodeExpiry> = nodes
            .iter()
            .filter(|n| {
                n.expires
                    .as_deref()
                    .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                    .is_some_and(|t| t.with_timezone(&Utc) < until)
            })
            .cloned()
            .collect();
        if !short.is_empty() && !allow_node_expiry {
            return refused(Refusal::NodesExpireFirst {
                deadline: micro(until),
                nodes: short,
            });
        }

        self.act(
            "extend:lease",
            &Verb::MergePatch {
                context: r.context.clone(),
                namespace: r.namespace.clone(),
                resource: "leases.coordination.k8s.io".into(),
                name: r.name.clone(),
                patch: extend::lease_patch(until, Utc::now(), renewal, &live, allow_node_expiry)
                    .to_string(),
                subresource: None,
            },
        )?;
        let mut extended = Vec::new();
        for (p, _) in &pools {
            let to = extend::needed_expire_after(p.current, until, at);
            if let Some(v) = &to {
                self.act(
                    &format!("extend:nodepool:{}", p.name),
                    &Verb::MergePatch {
                        context: p.context.clone(),
                        namespace: "default".into(),
                        resource: extend::NODEPOOL_RESOURCE.into(),
                        name: p.name.clone(),
                        patch: extend::expire_after_patch(v).to_string(),
                        subresource: None,
                    },
                )?;
            }
            extended.push(PoolExtended {
                context: p.context.clone(),
                name: p.name.clone(),
                from: p.raw.clone(),
                to,
            });
        }
        extend::write_hold(&dir, until, "extend")?;
        let report = ExtendReport {
            run: plan.run.clone(),
            at: now(),
            from: micro(from),
            until: micro(until),
            lease: r.name.clone(),
            pools: extended,
            nodes,
            holder: None,
        };
        self.op
            .evidence()
            .note(&serde_json::json!({"at": now(), "extend": &report}));
        let _ = self.op.evidence().write(
            "extend.json",
            &serde_json::to_vec_pretty(&report).unwrap_or_default(),
        );
        Ok(report)
    }
}
