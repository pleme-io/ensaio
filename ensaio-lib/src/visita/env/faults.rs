use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{OperatorEnvironment, duration, list_items};
use crate::types::{AssertionSpec, Verdict};
use crate::visita::carve::RUN_LABEL;
use crate::visita::chaos::{self, EngineShape, Injection, NodepoolShape, PartitionShape};
use crate::visita::command::{AwsCall, Verb, now, vanished};
use crate::visita::config::AwsAccess;
use crate::visita::faults::{Direction, Pick, Sig, parse_bytes};
use crate::visita::ledger;
use crate::visita::manifest::{self, ObjectRef};
use crate::visita::spec::{Action, VisitaSpec};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct PoolCarved {
    pub context: String,
    pub name: String,
    pub timeout: Duration,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct EngineInstalled {
    pub context: String,
    pub namespace: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct FillRan {
    pub context: String,
    pub namespace: String,
    pub pod: String,
    pub container: String,
    pub path: String,
    pub file: String,
    #[serde(default)]
    pub selector: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct SignalSent {
    pub context: String,
    pub namespace: String,
    pub pod: String,
    pub container: String,
    pub pids: Vec<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct FisRan {
    pub context: String,
    #[serde(default)]
    pub experiment: Option<String>,
    pub template: String,
    pub created_template: bool,
    pub timeout: Duration,
}

const FIS_LIVE: [&str; 3] = ["pending", "initiating", "running"];
const FIS_ENDED: [&str; 4] = ["completed", "stopped", "failed", "cancelled"];
const EC2_STOPPING: [&str; 4] = ["stopping", "stopped", "shutting-down", "terminated"];

fn refused(step: &str, why: impl std::fmt::Display) -> String {
    format!("{step}: refused, nothing written — {why}")
}

fn fixture_of(step: &str) -> &str {
    step.split_once(':').map_or(step, |(_, n)| n)
}

impl OperatorEnvironment<'_> {
    #[must_use]
    pub fn with_aws(mut self, access: std::collections::BTreeMap<String, AwsAccess>) -> Self {
        self.aws = access;
        self
    }

    fn until<T>(
        &self,
        step: &str,
        timeout: Duration,
        every: Duration,
        guarded: bool,
        mut probe: impl FnMut() -> Result<Result<T, String>, String>,
    ) -> Result<T, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let why = match probe()? {
                Ok(t) => return Ok(t),
                Err(why) => why,
            };
            let now_i = Instant::now();
            if now_i >= deadline {
                return Err(format!("{step}: not within {}s — {why}", timeout.as_secs()));
            }
            let slice = every.min(deadline - now_i);
            if guarded {
                self.pause(slice).map_err(|w| format!("{step}: {w}"))?;
            } else {
                self.pause_unguarded(slice);
            }
        }
    }

    fn aws_access(&self, ctx: &str) -> Result<AwsAccess, String> {
        self.aws.get(ctx).cloned().ok_or_else(|| {
            format!(
                "no aws access is configured for the target of context `{ctx}`; credentials come from the target config (targets.<name>.aws), never from the spec"
            )
        })
    }

    fn aws_call(&self, step: &str, ctx: &str, call: AwsCall) -> Result<Value, String> {
        let a = self.aws_access(ctx)?;
        self.op.json(
            step,
            &Verb::Aws {
                profile: a.profile,
                region: a.region,
                call,
            },
        )
    }

    fn list(
        &self,
        step: &str,
        ctx: &str,
        ns: &str,
        resources: &str,
        selector: Option<&str>,
    ) -> Result<Vec<Value>, String> {
        let v = self.op.json(
            step,
            &Verb::Get {
                context: ctx.into(),
                namespace: ns.into(),
                resources: resources.into(),
                selector: selector.map(str::to_string),
            },
        )?;
        Ok(list_items(&v))
    }

    fn exec_read(
        &self,
        step: &str,
        ctx: &str,
        ns: &str,
        pod: &str,
        container: &str,
        argv: Vec<String>,
    ) -> super::super::command::Exec {
        self.op.run(
            step,
            &Verb::ExecRead {
                context: ctx.into(),
                namespace: ns.into(),
                pod: pod.into(),
                container: container.into(),
                argv,
            },
        )
    }

    fn one_pod(
        &self,
        step: &str,
        ctx: &str,
        ns: &str,
        pod: Option<&String>,
        selector: Option<&String>,
    ) -> Result<String, String> {
        match (pod, selector) {
            (Some(p), _) => Ok(p.clone()),
            (None, Some(s)) => self
                .ready_pods(step, ctx, ns, s, false)?
                .into_iter()
                .next()
                .ok_or_else(|| format!("{step}: `{s}` selects no Ready pod in {ns}")),
            (None, None) => Err(format!("{step}: names no :pod or :selector")),
        }
    }

    pub(crate) fn delete_created_all(&self, step: &str, place: &str) -> Result<(), String> {
        let prefix = format!("{place}#");
        let mut keys: Vec<String> = self
            .created
            .borrow()
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        keys.sort();
        keys.reverse();
        let errs: Vec<String> = keys
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(place))
            .filter_map(|k| self.delete_created(step, k).err())
            .collect();
        if errs.is_empty() {
            Ok(())
        } else {
            Err(errs.join("; "))
        }
    }

    pub fn preflight(&self, spec: &VisitaSpec) -> Result<(), String> {
        for f in &spec.fixtures {
            let step = format!("preflight:{}", f.name);
            match &f.action {
                Some(Action::ChaosEngine {
                    context, namespace, ..
                }) => {
                    let crds = self.list(
                        &format!("{step}:crds"),
                        context,
                        "default",
                        "customresourcedefinitions",
                        None,
                    )?;
                    let found = chaos::chaos_crds(&crds);
                    if !found.is_empty() {
                        return Err(format!(
                            "{step}: refused before anything was read or written — Chaos Mesh CRDs already exist ({}); a visita never adopts an engine it did not install",
                            found.join(", ")
                        ));
                    }
                    let mut hooks = self.list(
                        &format!("{step}:mutating"),
                        context,
                        "default",
                        "mutatingwebhookconfigurations",
                        None,
                    )?;
                    hooks.extend(self.list(
                        &format!("{step}:validating"),
                        context,
                        "default",
                        "validatingwebhookconfigurations",
                        None,
                    )?);
                    let found = chaos::chaos_webhooks(&hooks, Some(namespace));
                    if !found.is_empty() {
                        return Err(format!(
                            "{step}: refused before anything was read or written — chaos webhook configurations already exist ({}); another install owns this cluster",
                            found.join(", ")
                        ));
                    }
                }
                Some(Action::CarveNodepool {
                    context,
                    node_class,
                    ..
                }) => {
                    let o = ObjectRef {
                        api_version: format!("{}/v1", node_class.group),
                        kind: node_class.kind.clone(),
                        name: node_class.name.clone(),
                        uid: None,
                    };
                    let e = self.op.run(
                        &format!("{step}:node-class"),
                        &Verb::GetNamed {
                            context: context.clone(),
                            namespace: "default".into(),
                            resource: format!(
                                "{}.{}",
                                node_class.kind.to_ascii_lowercase(),
                                node_class.group
                            ),
                            names: vec![node_class.name.clone()],
                        },
                    );
                    if !e.ok() {
                        return Err(format!(
                            "{step}: refused before anything was written — node class {o} could not be read: {}",
                            e.stderr.trim()
                        ));
                    }
                }
                Some(Action::AwsFis {
                    context,
                    template_id,
                    ..
                }) => {
                    self.aws_access(context)
                        .map_err(|e| format!("{step}: {e}"))?;
                    if let Some(id) = template_id {
                        self.aws_call(&format!("{step}:template"), context, AwsCall::FisGetTemplate { id: id.clone() })
                            .map_err(|e| format!("{step}: refused — experiment template `{id}` could not be read: {e}"))?;
                    }
                }
                Some(Action::Ec2ForceStop { context, .. }) => {
                    self.aws_access(context)
                        .map_err(|e| format!("{step}: {e}"))?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(super) fn place_fault(&self, step: &str, a: &Action) -> Result<(), String> {
        match a {
            Action::CarveNodepool { .. } => self.carve_nodepool(step, a),
            Action::ChaosEngine { .. } => self.install_engine(step, a),
            Action::PodChaos {
                context,
                scope,
                timeout,
                ..
            }
            | Action::NetworkChaos {
                context,
                scope,
                timeout,
                ..
            }
            | Action::IoChaos {
                context,
                scope,
                timeout,
                ..
            }
            | Action::TimeChaos {
                context,
                scope,
                timeout,
                ..
            }
            | Action::StressChaos {
                context,
                scope,
                timeout,
                ..
            } => self.inject_chaos(step, a, context, &scope.namespace, timeout.as_deref()),
            Action::DeletePod { .. } => self.delete_pods(step, a),
            Action::Partition { .. } => self.partition(step, a),
            Action::FillDisk { .. } => self.fill_disk(step, a),
            Action::Signal { .. } => self.signal(step, a),
            Action::AwsFis { .. } => self.start_fis(step, a),
            Action::Ec2ForceStop { .. } => self.ec2_force_stop(step, a),
            _ => Err(format!("{step}: not a fault action (rig defect)")),
        }
    }

    pub(super) fn undo_fault(
        &self,
        step: &str,
        place: &str,
        a: &Action,
    ) -> Option<Result<(), String>> {
        Some(match a {
            Action::CarveNodepool { .. } => self.uncarve_nodepool(step, place),
            Action::ChaosEngine { .. } => self.uninstall_engine(step, place),
            Action::FillDisk { .. } => self.unfill_disk(step, place),
            Action::Signal {
                signal: Sig::Stop, ..
            } => self.continue_processes(step, place),
            Action::AwsFis { .. } => self.stop_fis(step, place),
            Action::PodChaos { .. }
            | Action::NetworkChaos { .. }
            | Action::IoChaos { .. }
            | Action::TimeChaos { .. }
            | Action::StressChaos { .. }
            | Action::Partition { .. } => self.delete_created_all(step, place),
            _ => return None,
        })
    }

    fn carve_nodepool(&self, step: &str, a: &Action) -> Result<(), String> {
        let (
            Action::CarveNodepool {
                context,
                name,
                warm_up,
                timeout,
                ..
            },
            Some(shape),
        ) = (a, NodepoolShape::of(a))
        else {
            return Err(format!("{step}: not a carve-nodepool (rig defect)"));
        };
        let timeout = duration(timeout.as_deref(), Duration::from_secs(900))?;
        let pool = chaos::nodepool_object(&shape, &self.run_id);
        self.pools.borrow_mut().insert(
            step.to_string(),
            PoolCarved {
                context: context.clone(),
                name: name.clone(),
                timeout,
            },
        );
        self.create_objects(step, context, "default", &[pool], timeout)?;
        let selector = format!("{}={name}", chaos::NODEPOOL_LABEL);
        if let Some(w) = warm_up {
            let dep = chaos::warm_up_object(&shape, w, &self.run_id);
            let dep_name = dep
                .pointer("/metadata/name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            self.create_objects(
                &format!("{step}#warm"),
                context,
                &w.namespace,
                &[dep],
                timeout,
            )?;
            self.await_available(
                step,
                context,
                &w.namespace,
                std::slice::from_ref(&dep_name),
                timeout,
            )?;
            let ready = self.until(step, timeout, Duration::from_secs(10), true, || {
                let nodes = self.list(
                    &format!("{step}:nodes"),
                    context,
                    "default",
                    "nodes",
                    Some(&selector),
                )?;
                let ready: Vec<String> = nodes
                    .iter()
                    .filter(|n| chaos::node_ready(n))
                    .filter_map(|n| {
                        n.pointer("/metadata/name")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .collect();
                Ok(if ready.is_empty() {
                    Err(format!(
                        "{} node(s) launched by `{name}`, none Ready",
                        nodes.len()
                    ))
                } else {
                    Ok(ready)
                })
            })?;
            self.op
                .evidence()
                .note(&json!({"at": now(), "step": step, "nodepool": name, "ready-nodes": ready}));
        } else {
            let o = ObjectRef {
                api_version: "karpenter.sh/v1".into(),
                kind: "NodePool".into(),
                name: name.clone(),
                uid: None,
            };
            self.until(step, timeout, Duration::from_secs(5), true, || {
                Ok(
                    match self.read_object(&format!("{step}:ready"), context, "default", &o)? {
                        Some(p) if chaos::condition_true(&p, "Ready") => Ok(()),
                        Some(_) => Err(format!(
                            "NodePool `{name}` is not Ready (is its node class Ready?)"
                        )),
                        None => Err(format!("NodePool `{name}` is not there")),
                    },
                )
            })?;
            self.op
                .evidence()
                .note(&json!({"at": now(), "step": step, "nodepool": name, "ready": true}));
        }
        Ok(())
    }

    fn uncarve_nodepool(&self, step: &str, place: &str) -> Result<(), String> {
        let mut errs: Vec<String> = self
            .delete_created_all(step, place)
            .err()
            .into_iter()
            .collect();
        let pool = self.pools.borrow().get(place).cloned();
        if let Some(p) = pool {
            let selector = format!("{}={}", chaos::NODEPOOL_LABEL, p.name);
            let gone = self.until(step, p.timeout, Duration::from_secs(10), false, || {
                let nodes = self.list(
                    &format!("{step}:nodes"),
                    &p.context,
                    "default",
                    "nodes",
                    Some(&selector),
                )?;
                let names: Vec<String> = nodes
                    .iter()
                    .filter_map(|n| {
                        n.pointer("/metadata/name")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .collect();
                Ok(if names.is_empty() {
                    Ok(())
                } else {
                    Err(format!("still present: {}", names.join(", ")))
                })
            });
            self.op.evidence().note(&json!({"at": now(), "step": step, "nodepool": p.name, "nodes-gone": gone.is_ok(), "error": gone.as_ref().err()}));
            match gone {
                Ok(()) => {
                    self.pools.borrow_mut().remove(place);
                }
                Err(e) => errs.push(format!(
                    "nodes launched by NodePool `{}` outlived it: {e}",
                    p.name
                )),
            }
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(errs.join("; "))
        }
    }

    fn render_engine(&self, step: &str, a: &Action) -> Result<String, String> {
        let Action::ChaosEngine {
            namespace,
            chart,
            repo,
            version,
            manifest: file,
            release,
            node_selector,
            tolerations,
            runtime,
            socket_path,
            dns_server,
            ..
        } = a
        else {
            return Err(format!("{step}: not a chaos-engine (rig defect)"));
        };
        if let Some(f) = file {
            return manifest::source(Some(f), None).map_err(|e| format!("{step}: {e}"));
        }
        let chart = chart
            .as_ref()
            .ok_or_else(|| format!("{step}: names no :chart or :manifest"))?;
        let values = chaos::engine_values(&EngineShape {
            runtime: runtime.as_deref().unwrap_or("containerd"),
            socket_path,
            node_selector,
            tolerations,
            dns_server: *dns_server,
        });
        let path = std::env::temp_dir().join(format!(
            "ensaio-visita-values-{}-{}.json",
            std::process::id(),
            super::super::lease::slug(step)
        ));
        std::fs::write(&path, values.to_string())
            .map_err(|e| format!("{step}: could not stage the values: {e}"))?;
        let _ = self.op.evidence().write(
            &format!("engine-values-{}.json", super::super::lease::slug(step)),
            values.to_string().as_bytes(),
        );
        let e = self.op.run(
            &format!("{step}:render"),
            &Verb::HelmTemplate {
                release: release.clone().unwrap_or_else(|| "chaos-mesh".into()),
                chart: chart.clone(),
                version: version.clone(),
                repo: repo.clone(),
                namespace: namespace.clone(),
                values_file: path.display().to_string(),
            },
        );
        let _ = std::fs::remove_file(&path);
        if e.ok() {
            Ok(e.stdout)
        } else {
            Err(refused(
                step,
                format!("helm template exited {}: {}", e.status, e.stderr.trim()),
            ))
        }
    }

    fn install_engine(&self, step: &str, a: &Action) -> Result<(), String> {
        let Action::ChaosEngine {
            context,
            namespace,
            node_selector,
            tolerations,
            timeout,
            ..
        } = a
        else {
            return Err(format!("{step}: not a chaos-engine (rig defect)"));
        };
        let timeout = duration(timeout.as_deref(), Duration::from_secs(600))?;
        let crds = self.list(
            &format!("{step}:crds"),
            context,
            "default",
            "customresourcedefinitions",
            None,
        )?;
        let found = chaos::chaos_crds(&crds);
        if !found.is_empty() {
            return Err(refused(
                step,
                format!(
                    "Chaos Mesh CRDs already exist ({}); a visita never adopts an engine it did not install",
                    found.join(", ")
                ),
            ));
        }
        let text = self.render_engine(step, a)?;
        let mut objects = manifest::objects(&text, namespace).map_err(|e| refused(step, e))?;
        chaos::pin_workloads(&mut objects, node_selector, tolerations);
        objects.insert(0, chaos::engine_namespace(namespace, &self.run_id));
        chaos::label_run(&mut objects, &self.run_id);
        self.engines.borrow_mut().insert(
            step.to_string(),
            EngineInstalled {
                context: context.clone(),
                namespace: namespace.clone(),
            },
        );
        self.create_objects(step, context, namespace, &objects, timeout)?;
        let named = |kind: &str| -> Vec<String> {
            objects
                .iter()
                .filter(|o| o.get("kind").and_then(Value::as_str) == Some(kind))
                .filter_map(|o| {
                    o.pointer("/metadata/name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        };
        let deployments = named("Deployment");
        if deployments.is_empty() {
            return Err(format!(
                "{step}: the rendered engine has no Deployment; nothing could be proven running"
            ));
        }
        self.await_available(step, context, namespace, &deployments, timeout)?;
        let daemonsets = named("DaemonSet");
        for ds in &daemonsets {
            let o = ObjectRef {
                api_version: "apps/v1".into(),
                kind: "DaemonSet".into(),
                name: ds.clone(),
                uid: None,
            };
            self.until(step, timeout, Duration::from_secs(5), true, || {
                let Some(live) = self.read_object(&format!("{step}:daemon"), context, namespace, &o)? else {
                    return Ok(Err(format!("DaemonSet `{ds}` is not there")));
                };
                let n = |p: &str| live.pointer(p).and_then(Value::as_i64).unwrap_or(0);
                let (want, ready) = (n("/status/desiredNumberScheduled"), n("/status/numberReady"));
                Ok(if want > 0 && ready >= want {
                    Ok(())
                } else {
                    Err(format!("DaemonSet `{ds}` {ready}/{want} ready (does the carved hardware exist and tolerate it?)"))
                })
            })?;
        }
        self.op.evidence().note(&json!({"at": now(), "step": step, "engine": namespace, "deployments": deployments, "daemonsets": daemonsets}));
        Ok(())
    }

    fn uninstall_engine(&self, step: &str, place: &str) -> Result<(), String> {
        let mut errs: Vec<String> = self
            .delete_created_all(step, place)
            .err()
            .into_iter()
            .collect();
        let Some(e) = self.engines.borrow().get(place).cloned() else {
            return if errs.is_empty() {
                Ok(())
            } else {
                Err(errs.join("; "))
            };
        };
        let read = self
            .list(
                &format!("{step}:mutating"),
                &e.context,
                "default",
                "mutatingwebhookconfigurations",
                None,
            )
            .and_then(|mut m| {
                m.extend(self.list(
                    &format!("{step}:validating"),
                    &e.context,
                    "default",
                    "validatingwebhookconfigurations",
                    None,
                )?);
                Ok(m)
            });
        match read {
            Ok(hooks) => {
                let left = chaos::chaos_webhooks(&hooks, Some(&e.namespace));
                self.op
                    .evidence()
                    .note(&json!({"at": now(), "step": step, "dangling-webhooks": left}));
                if left.is_empty() {
                    self.engines.borrow_mut().remove(place);
                } else {
                    errs.push(format!(
                        "HARD FAILURE: chaos webhook configuration(s) remain after the engine was removed: {}. A webhook whose service is gone can block every matching write on the cluster — delete each now (kubectl delete <kind> <name>)",
                        left.join(", ")
                    ));
                }
            }
            Err(r) => errs.push(format!(
                "HARD FAILURE: could not verify that no chaos webhook remains: {r}"
            )),
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(format!("{step}: {}", errs.join("; ")))
        }
    }

    fn inject_chaos(
        &self,
        step: &str,
        a: &Action,
        ctx: &str,
        ns: &str,
        timeout: Option<&str>,
    ) -> Result<(), String> {
        let timeout = duration(timeout, Duration::from_secs(120))?;
        let obj = chaos::chaos_object(fixture_of(step), a, &self.run_id)
            .ok_or_else(|| format!("{step}: not a chaos fixture (rig defect)"))?;
        let o = ObjectRef::of(&obj)
            .ok_or_else(|| format!("{step}: the rendered chaos has no identity"))?;
        self.create_objects(step, ctx, ns, std::slice::from_ref(&obj), timeout)?;
        let mut last = Value::Null;
        let res = self.until(step, timeout, Duration::from_secs(3), true, || {
            let Some(live) = self.read_object(&format!("{step}:status"), ctx, ns, &o)? else {
                return Ok(Err(format!("{o} is not there")));
            };
            last = live.get("status").cloned().unwrap_or(Value::Null);
            Ok(match chaos::injection(&live) {
                Injection::Injected { records } => Ok(records),
                Injection::Pending { why } => Err(why),
            })
        });
        let _ = self.op.evidence().write(
            &format!("chaos-{}.json", super::super::lease::slug(step)),
            serde_json::to_vec_pretty(&json!({"object": o, "status": last, "result": res.as_ref().map_err(String::as_str)})).unwrap_or_default().as_slice(),
        );
        res.map(|records| {
            self.op
                .evidence()
                .note(&json!({"at": now(), "step": step, "chaos": o, "injected-records": records}));
        })
    }

    fn delete_pods(&self, step: &str, a: &Action) -> Result<(), String> {
        let Action::DeletePod {
            context,
            namespace,
            selector,
            pick,
            seed,
            grace_period,
            force,
            timeout,
        } = a
        else {
            return Err(format!("{step}: not a delete-pod (rig defect)"));
        };
        let timeout = duration(timeout.as_deref(), Duration::from_secs(120))?;
        let pods = self.list(
            &format!("{step}:pods"),
            context,
            namespace,
            "pods",
            Some(selector),
        )?;
        let live: Vec<(String, String)> = pods
            .iter()
            .filter(|p| p.pointer("/metadata/deletionTimestamp").is_none())
            .filter_map(|p| {
                Some((
                    p.pointer("/metadata/name")?.as_str()?.to_string(),
                    p.pointer("/metadata/uid")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                ))
            })
            .collect();
        let names: Vec<String> = live.iter().map(|(n, _)| n.clone()).collect();
        if names.is_empty() {
            return Err(refused(
                step,
                format!("`{selector}` selects no pod in {namespace}"),
            ));
        }
        if let Pick::Count(n) = pick
            && usize::try_from(*n).unwrap_or(usize::MAX) > names.len()
        {
            return Err(refused(
                step,
                format!("asks for {n} pods and `{selector}` selects {}", names.len()),
            ));
        }
        let chosen = chaos::pick_pods(&names, pick, seed.unwrap_or(0));
        let before: Vec<(String, String)> = live
            .into_iter()
            .filter(|(n, _)| chosen.contains(n))
            .collect();
        self.op.evidence().note(
            &json!({"at": now(), "step": step, "deleting": before, "seed": seed.unwrap_or(0)}),
        );
        for (pod, _) in &before {
            self.act(
                step,
                &Verb::DeletePod {
                    context: context.clone(),
                    namespace: namespace.clone(),
                    pod: pod.clone(),
                    grace_period: *grace_period,
                    force: *force,
                },
            )?;
        }
        self.until(step, timeout, Duration::from_secs(2), true, || {
            let mut left = Vec::new();
            for (pod, uid) in &before {
                let o = ObjectRef {
                    api_version: "v1".into(),
                    kind: "Pod".into(),
                    name: pod.clone(),
                    uid: Some(uid.clone()),
                };
                if self
                    .read_object(&format!("{step}:gone"), context, namespace, &o)?
                    .is_some_and(|live| o.is(&live))
                {
                    left.push(pod.clone());
                }
            }
            Ok(if left.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "still the same pod (uid unchanged): {}",
                    left.join(", ")
                ))
            })
        })?;
        let after = self.list(
            &format!("{step}:after"),
            context,
            namespace,
            "pods",
            Some(selector),
        )?;
        let now_pods: Vec<Value> = after
            .iter()
            .map(
                |p| json!({"name": p.pointer("/metadata/name"), "uid": p.pointer("/metadata/uid")}),
            )
            .collect();
        self.op
            .evidence()
            .note(&json!({"at": now(), "step": step, "deleted": before, "pods-now": now_pods}));
        Ok(())
    }

    fn partition(&self, step: &str, a: &Action) -> Result<(), String> {
        let Action::Partition {
            context,
            namespace,
            selector,
            peer_namespace,
            peer_selector,
            direction,
            deny_dns,
            probe,
            timeout,
        } = a
        else {
            return Err(format!("{step}: not a partition (rig defect)"));
        };
        let timeout = duration(timeout.as_deref(), Duration::from_secs(60))?;
        let peer_ns = peer_namespace.clone().unwrap_or_else(|| namespace.clone());
        let (on_a, on_b) = chaos::partition_objects(
            &PartitionShape {
                namespace,
                selector,
                peer_namespace: &peer_ns,
                peer_selector,
                direction: *direction,
                deny_dns: *deny_dns,
            },
            &self.run_id,
        )
        .map_err(|e| refused(step, e))?;
        let pods_a = self.list(
            &format!("{step}:pods"),
            context,
            namespace,
            "pods",
            Some(selector),
        )?;
        let pods_b = self.list(
            &format!("{step}:peer-pods"),
            context,
            &peer_ns,
            "pods",
            Some(peer_selector),
        )?;
        if pods_a.is_empty() || pods_b.is_empty() {
            return Err(refused(
                step,
                format!(
                    "`{selector}` selects {} pod(s) in {namespace} and `{peer_selector}` {} in {peer_ns}; a partition needs both sides",
                    pods_a.len(),
                    pods_b.len()
                ),
            ));
        }
        let pol_a = self.list(
            &format!("{step}:policies"),
            context,
            namespace,
            "networkpolicies",
            None,
        )?;
        let pol_b = self.list(
            &format!("{step}:peer-policies"),
            context,
            &peer_ns,
            "networkpolicies",
            None,
        )?;
        let (to, from) = (
            matches!(direction, Direction::To | Direction::Both),
            matches!(direction, Direction::From | Direction::Both),
        );
        let mut held = Vec::new();
        for (on, pol, pods, ty) in [
            (to, &pol_a, &pods_a, "Egress"),
            (to, &pol_b, &pods_b, "Ingress"),
            (from, &pol_b, &pods_b, "Egress"),
            (from, &pol_a, &pods_a, "Ingress"),
        ] {
            if on {
                held.extend(
                    chaos::isolating_policies(pol, pods, ty, &self.run_id)
                        .into_iter()
                        .map(|n| format!("{n} ({ty})")),
                );
            }
        }
        if !held.is_empty() {
            return Err(refused(
                step,
                format!(
                    "NetworkPolicies already isolate these pods ({}); a NetworkPolicy can only add allows, so a partition here would widen them or be admitted by them — use network-chaos partition instead",
                    held.join(", ")
                ),
            ));
        }
        let (probe_ns, probe_sel) = if *direction == Direction::From {
            (&peer_ns, peer_selector)
        } else {
            (namespace, selector)
        };
        let pod = self
            .ready_pods(
                &format!("{step}:probe-pod"),
                context,
                probe_ns,
                probe_sel,
                false,
            )?
            .into_iter()
            .next()
            .ok_or_else(|| refused(step, "no Ready pod to probe from"))?;
        let e = self.exec_read(
            &format!("{step}:probe-before"),
            context,
            probe_ns,
            &pod,
            &probe.container,
            probe.argv.clone(),
        );
        if !e.ok() {
            return Err(refused(
                step,
                format!(
                    "the probe fails before the cut (exit {}), so its failure after would prove nothing: {}",
                    e.status,
                    e.stderr.trim()
                ),
            ));
        }
        if peer_ns == *namespace {
            let all: Vec<Value> = on_a.into_iter().chain(on_b).collect();
            self.create_objects(step, context, namespace, &all, timeout)?;
        } else {
            self.create_objects(step, context, namespace, &on_a, timeout)?;
            if !on_b.is_empty() {
                self.create_objects(&format!("{step}#peer"), context, &peer_ns, &on_b, timeout)?;
            }
        }
        self.until(step, timeout, Duration::from_secs(2), true, || {
            let e = self.exec_read(&format!("{step}:probe-after"), context, probe_ns, &pod, &probe.container, probe.argv.clone());
            Ok(if e.ok() { Err("the probe still connects across the cut".to_string()) } else { Ok(e.status) })
        })
        .map(|status| {
            self.op.evidence().note(&json!({"at": now(), "step": step, "partition": direction, "probe-pod": pod, "probe-exit-after": status}));
        })
    }

    fn df(&self, step: &str, f: &FillRan) -> Result<u64, String> {
        let e = self.exec_read(
            step,
            &f.context,
            &f.namespace,
            &f.pod,
            &f.container,
            vec!["df".into(), "-P".into(), "-k".into(), f.path.clone()],
        );
        if !e.ok() {
            return Err(format!(
                "{step}: df exited {}: {}",
                e.status,
                e.stderr.trim()
            ));
        }
        chaos::df_available(&e.stdout).map_err(|why| format!("{step}: {why}"))
    }

    fn fill_disk(&self, step: &str, a: &Action) -> Result<(), String> {
        let Action::FillDisk {
            context,
            namespace,
            pod,
            selector,
            container,
            path,
            leave_free,
            file,
        } = a
        else {
            return Err(format!("{step}: not a fill-disk (rig defect)"));
        };
        let pod = self.one_pod(step, context, namespace, pod.as_ref(), selector.as_ref())?;
        let dir = path.trim_end_matches('/');
        let name = file
            .clone()
            .unwrap_or_else(|| format!(".ensaio-fill-{}", super::super::lease::slug(&self.run_id)));
        let ran = FillRan {
            context: context.clone(),
            namespace: namespace.clone(),
            pod,
            container: container.clone(),
            path: path.clone(),
            file: format!("{}/{name}", if dir.is_empty() { "" } else { dir }),
            selector: selector.clone(),
        };
        let leave = parse_bytes(leave_free)
            .ok_or_else(|| format!("{step}: `{leave_free}` is not a byte quantity"))?;
        let before = self.df(&format!("{step}:df-before"), &ran)?;
        if before <= leave {
            return Err(refused(
                step,
                format!("{path} has {before} bytes free, already at or below :leave-free {leave}"),
            ));
        }
        let size = before - leave;
        self.fills
            .borrow_mut()
            .insert(step.to_string(), ran.clone());
        self.act(
            step,
            &Verb::Exec {
                context: ran.context.clone(),
                namespace: ran.namespace.clone(),
                pod: ran.pod.clone(),
                container: ran.container.clone(),
                argv: vec![
                    "fallocate".into(),
                    "-l".into(),
                    size.to_string(),
                    ran.file.clone(),
                ],
            },
        )?;
        let after = self.df(&format!("{step}:df-after"), &ran)?;
        let slack = (size / 50).max(16 << 20);
        self.op.evidence().note(&json!({"at": now(), "step": step, "fill": ran.file, "pod": ran.pod, "free-before": before, "free-after": after, "allocated": size, "leave-free": leave}));
        if after >= before || after > leave + slack {
            return Err(format!(
                "{step}: the fill did not take effect — {after} bytes free after allocating {size} (wanted at most {})",
                leave + slack
            ));
        }
        Ok(())
    }

    fn unfill_disk(&self, step: &str, place: &str) -> Result<(), String> {
        let Some(f) = self.fills.borrow().get(place).cloned() else {
            return Ok(());
        };
        let rm = |pod: &str| {
            self.op.run(
                step,
                &Verb::Exec {
                    context: f.context.clone(),
                    namespace: f.namespace.clone(),
                    pod: pod.to_string(),
                    container: f.container.clone(),
                    argv: vec!["rm".into(), "-f".into(), "--".into(), f.file.clone()],
                },
            )
        };
        let mut e = rm(&f.pod);
        if !e.ok() && vanished(&e.stderr) {
            if let Some(sel) = &f.selector {
                if let Some(p) = self
                    .ready_pods(
                        &format!("{step}:pods"),
                        &f.context,
                        &f.namespace,
                        sel,
                        false,
                    )?
                    .into_iter()
                    .next()
                {
                    e = rm(&p);
                }
            } else {
                self.fills.borrow_mut().remove(place);
                return Ok(());
            }
        }
        if !e.ok() {
            return Err(format!(
                "{step}: rm {} exited {}: {}",
                f.file,
                e.status,
                e.stderr.trim()
            ));
        }
        self.fills.borrow_mut().remove(place);
        self.op
            .evidence()
            .note(&json!({"at": now(), "step": step, "removed": f.file, "pod": f.pod}));
        Ok(())
    }

    fn proc_states(&self, step: &str, s: &SignalSent) -> Result<Vec<(u32, Option<char>)>, String> {
        let mut out = Vec::new();
        for pid in &s.pids {
            let e = self.exec_read(
                step,
                &s.context,
                &s.namespace,
                &s.pod,
                &s.container,
                vec!["cat".into(), format!("/proc/{pid}/stat")],
            );
            out.push((
                *pid,
                if e.ok() {
                    chaos::proc_state(&e.stdout)
                } else {
                    None
                },
            ));
        }
        Ok(out)
    }

    fn send(&self, step: &str, s: &SignalSent, sig: Sig) -> Result<(), String> {
        let mut argv = vec!["kill".to_string(), "-s".into(), sig.word().into()];
        argv.extend(s.pids.iter().map(ToString::to_string));
        self.act(
            step,
            &Verb::Exec {
                context: s.context.clone(),
                namespace: s.namespace.clone(),
                pod: s.pod.clone(),
                container: s.container.clone(),
                argv,
            },
        )
    }

    fn signal(&self, step: &str, a: &Action) -> Result<(), String> {
        let Action::Signal {
            context,
            namespace,
            pod,
            selector,
            container,
            process,
            signal,
            shares_process_namespace,
        } = a
        else {
            return Err(format!("{step}: not a signal (rig defect)"));
        };
        let pod = self.one_pod(step, context, namespace, pod.as_ref(), selector.as_ref())?;
        let o = ObjectRef {
            api_version: "v1".into(),
            kind: "Pod".into(),
            name: pod.clone(),
            uid: None,
        };
        let live = self
            .read_object(&format!("{step}:pod"), context, namespace, &o)?
            .ok_or_else(|| refused(step, format!("pod `{pod}` is not in {namespace}")))?;
        let shares = live
            .pointer("/spec/shareProcessNamespace")
            .and_then(Value::as_bool)
            == Some(true);
        if *shares_process_namespace && !shares {
            return Err(refused(
                step,
                format!("the spec says pod `{pod}` shares its process namespace, and it does not"),
            ));
        }
        let e = self.exec_read(
            &format!("{step}:pgrep"),
            context,
            namespace,
            &pod,
            container,
            vec!["pgrep".into(), "-x".into(), process.clone()],
        );
        let pids = chaos::pids(&e.stdout);
        if !e.ok() || pids.is_empty() {
            return Err(refused(
                step,
                format!(
                    "no process `{process}` in {pod}/{container} (pgrep exit {})",
                    e.status
                ),
            ));
        }
        if pids.contains(&1) && !*shares_process_namespace {
            return Err(refused(
                step,
                format!(
                    "`{process}` is PID 1 of its container; a signal to PID 1 is ignored without a handler, or ends the container — declare :shares-process-namespace #t only for a pod that shares it"
                ),
            ));
        }
        let sent = SignalSent {
            context: context.clone(),
            namespace: namespace.clone(),
            pod: pod.clone(),
            container: container.clone(),
            pids,
        };
        if *signal == Sig::Stop {
            self.signals
                .borrow_mut()
                .insert(step.to_string(), sent.clone());
        }
        self.send(step, &sent, *signal)?;
        let states = self.until(
            step,
            Duration::from_secs(30),
            Duration::from_secs(1),
            true,
            || {
                let states = match signal {
                    Sig::Term | Sig::Kill => {
                        let e = self.exec_read(
                            &format!("{step}:pgrep-after"),
                            context,
                            namespace,
                            &pod,
                            container,
                            vec!["pgrep".into(), "-x".into(), process.clone()],
                        );
                        let still: Vec<u32> = chaos::pids(&e.stdout)
                            .into_iter()
                            .filter(|p| sent.pids.contains(p))
                            .collect();
                        return Ok(if still.is_empty() {
                            Ok(Vec::new())
                        } else {
                            Err(format!("pids {still:?} still running"))
                        });
                    }
                    Sig::Stop | Sig::Cont => self.proc_states(&format!("{step}:state"), &sent)?,
                };
                let ok = states.iter().all(|(_, st)| match signal {
                    Sig::Stop => *st == Some('T'),
                    _ => st.is_some_and(|c| c != 'T'),
                });
                Ok(if ok {
                    Ok(states)
                } else {
                    Err(format!("process states {states:?}"))
                })
            },
        )?;
        self.op.evidence().note(&json!({"at": now(), "step": step, "signal": signal.word(), "pod": pod, "pids": sent.pids, "states": states.iter().map(|(p, s)| json!({"pid": p, "state": s.map(String::from)})).collect::<Vec<_>>()}));
        Ok(())
    }

    fn continue_processes(&self, step: &str, place: &str) -> Result<(), String> {
        let Some(s) = self.signals.borrow().get(place).cloned() else {
            return Ok(());
        };
        let states = self.proc_states(&format!("{step}:state"), &s)?;
        let stopped: Vec<u32> = states
            .iter()
            .filter(|(_, st)| *st == Some('T'))
            .map(|(p, _)| *p)
            .collect();
        if !stopped.is_empty() {
            let still = SignalSent {
                pids: stopped,
                ..s.clone()
            };
            self.send(step, &still, Sig::Cont)?;
            let after = self.proc_states(&format!("{step}:state-after"), &still)?;
            if after.iter().any(|(_, st)| *st == Some('T')) {
                return Err(format!("{step}: still stopped after CONT: {after:?}"));
            }
        }
        self.signals.borrow_mut().remove(place);
        self.op
            .evidence()
            .note(&json!({"at": now(), "step": step, "continued": s.pids}));
        Ok(())
    }

    fn start_fis(&self, step: &str, a: &Action) -> Result<(), String> {
        let Action::AwsFis {
            context,
            template_id,
            template,
            role_arn,
            timeout,
        } = a
        else {
            return Err(format!("{step}: not an aws-fis (rig defect)"));
        };
        let timeout = duration(timeout.as_deref(), Duration::from_secs(600))?;
        let token = format!("{}-{}", self.run_id, super::super::lease::slug(step));
        let (template, created_template) = match (template_id, template) {
            (Some(id), _) => (id.clone(), false),
            (None, Some(t)) => {
                let role = role_arn
                    .as_deref()
                    .ok_or_else(|| refused(step, "a typed :template needs :role-arn"))?;
                let input = chaos::fis_template_input(t, role, &self.run_id, &token);
                let v = self.aws_call(
                    &format!("{step}:template"),
                    context,
                    AwsCall::FisCreateTemplate {
                        input_json: input.to_string(),
                    },
                )?;
                let id = v
                    .pointer("/experimentTemplate/id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("{step}: the created template carries no id: {v}"))?;
                (id.to_string(), true)
            }
            (None, None) => return Err(refused(step, "names no :template-id or :template")),
        };
        self.fis.borrow_mut().insert(
            step.to_string(),
            FisRan {
                context: context.clone(),
                experiment: None,
                template: template.clone(),
                created_template,
                timeout,
            },
        );
        let v = self.aws_call(
            step,
            context,
            AwsCall::FisStartExperiment {
                template_id: template.clone(),
                client_token: token,
                tags: vec![(RUN_LABEL.into(), self.run_id.clone())],
            },
        )?;
        let id = v
            .pointer("/experiment/id")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{step}: started, but the answer carries no experiment id, so it cannot be stopped — stop it by hand: {v}"))?
            .to_string();
        if let Some(r) = self.fis.borrow_mut().get_mut(step) {
            r.experiment = Some(id.clone());
        }
        let status = self.until(step, timeout, Duration::from_secs(10), true, || {
            let v = self.aws_call(
                &format!("{step}:state"),
                context,
                AwsCall::FisGetExperiment { id: id.clone() },
            )?;
            let (status, reason) = chaos::experiment_state(&v)
                .ok_or_else(|| format!("{step}: no experiment state in {v}"))?;
            match status.as_str() {
                "running" | "completed" => Ok(Ok(status)),
                "failed" | "stopped" | "cancelled" => {
                    Err(format!("{step}: the experiment is {status}: {reason}"))
                }
                _ => Ok(Err(format!("experiment {id} is {status}"))),
            }
        })?;
        self.op.evidence().note(&json!({"at": now(), "step": step, "fis-experiment": id, "template": template, "created-template": created_template, "status": status}));
        Ok(())
    }

    fn stop_fis(&self, step: &str, place: &str) -> Result<(), String> {
        let Some(r) = self.fis.borrow().get(place).cloned() else {
            return Ok(());
        };
        let mut errs = Vec::new();
        if let Some(id) = &r.experiment {
            let state = |label: &str| -> Result<String, String> {
                let v = self.aws_call(
                    label,
                    &r.context,
                    AwsCall::FisGetExperiment { id: id.clone() },
                )?;
                chaos::experiment_state(&v)
                    .map(|(s, _)| s)
                    .ok_or_else(|| format!("no experiment state in {v}"))
            };
            match state(&format!("{step}:state")) {
                Ok(s) if FIS_LIVE.contains(&s.as_str()) => {
                    if let Err(e) = self.aws_call(
                        step,
                        &r.context,
                        AwsCall::FisStopExperiment { id: id.clone() },
                    ) {
                        errs.push(e);
                    }
                    if let Err(e) =
                        self.until(step, r.timeout, Duration::from_secs(10), false, || {
                            let s = state(&format!("{step}:stopped"))?;
                            Ok(if FIS_ENDED.contains(&s.as_str()) {
                                Ok(())
                            } else {
                                Err(format!("experiment {id} is {s}"))
                            })
                        })
                    {
                        errs.push(e);
                    }
                }
                Ok(_) => {}
                Err(e) => errs.push(e),
            }
        }
        if r.created_template
            && errs.is_empty()
            && let Err(e) = self.aws_call(
                &format!("{step}:template"),
                &r.context,
                AwsCall::FisDeleteTemplate {
                    id: r.template.clone(),
                },
            )
        {
            errs.push(e);
        }
        self.op.evidence().note(&json!({"at": now(), "step": step, "fis-experiment": r.experiment, "template-deleted": r.created_template && errs.is_empty(), "errors": errs}));
        if errs.is_empty() {
            self.fis.borrow_mut().remove(place);
            Ok(())
        } else {
            Err(format!("{step}: {}", errs.join("; ")))
        }
    }

    fn ec2_force_stop(&self, step: &str, a: &Action) -> Result<(), String> {
        let Action::Ec2ForceStop {
            context,
            nodepool,
            timeout,
        } = a
        else {
            return Err(format!("{step}: not an ec2-force-stop (rig defect)"));
        };
        let timeout = duration(timeout.as_deref(), Duration::from_secs(300))?;
        let pool = self
            .pools
            .borrow()
            .get(&format!("place:{nodepool}"))
            .cloned()
            .ok_or_else(|| refused(step, format!("nodepool fixture `{nodepool}` is not placed in this run; only carved hardware may be stopped")))?;
        let selector = format!("{}={}", chaos::NODEPOOL_LABEL, pool.name);
        let mut nodes: Vec<Value> = self
            .list(
                &format!("{step}:nodes"),
                context,
                "default",
                "nodes",
                Some(&selector),
            )?
            .into_iter()
            .filter(chaos::node_ready)
            .collect();
        nodes.sort_by_key(|n| {
            n.pointer("/metadata/name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        });
        let node = nodes
            .first()
            .ok_or_else(|| refused(step, format!("NodePool `{}` has no Ready node", pool.name)))?;
        let name = node
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let instance = chaos::instance_id(node)
            .ok_or_else(|| refused(step, format!("node `{name}` carries no EC2 providerID")))?;
        self.op.evidence().note(&json!({"at": now(), "step": step, "node": name, "instance": instance, "providerID": node.pointer("/spec/providerID")}));
        self.aws_call(
            step,
            context,
            AwsCall::Ec2StopInstances {
                ids: vec![instance.clone()],
                force: true,
            },
        )?;
        let state = self.until(step, timeout, Duration::from_secs(5), true, || {
            let v = self.aws_call(
                &format!("{step}:state"),
                context,
                AwsCall::Ec2DescribeInstances {
                    ids: vec![instance.clone()],
                },
            )?;
            let states = chaos::instance_states(&v);
            Ok(match states.iter().find(|(i, _)| i == &instance) {
                Some((_, s)) if EC2_STOPPING.contains(&s.as_str()) => Ok(s.clone()),
                Some((_, s)) => Err(format!("instance {instance} is {s}")),
                None => Err(format!("instance {instance} not described")),
            })
        })?;
        self.op
            .evidence()
            .note(&json!({"at": now(), "step": step, "instance": instance, "state": state}));
        Ok(())
    }

    pub(super) fn assert_delivery_ledger(&self, a: &AssertionSpec) -> Result<Verdict, String> {
        let o = &a.operator;
        let ctx = o.context.clone().unwrap_or_default();
        let ns = a
            .target_namespace
            .clone()
            .unwrap_or_else(|| "default".into());
        let container = o
            .container
            .clone()
            .ok_or("DeliveryLedger needs :container")?;
        let planted = o
            .planted_gap
            .clone()
            .ok_or("DeliveryLedger needs :planted-gap")?;
        let argv = a.command.clone().unwrap_or_default();
        let pod = match self.one_pod(&a.id, &ctx, &ns, o.pod.as_ref(), o.selector.as_ref()) {
            Ok(p) => p,
            Err(e) => {
                return Ok(Verdict::Skipped {
                    reason: format!("unobserved (blind): {e}"),
                });
            }
        };
        let e = self.exec_read(
            &format!("{}:verify", a.id),
            &ctx,
            &ns,
            &pod,
            &container,
            argv,
        );
        if !e.ok() {
            return Ok(Verdict::Skipped {
                reason: format!(
                    "unobserved (blind): the verifier exited {}: {}",
                    e.status,
                    e.stderr.trim()
                ),
            });
        }
        let gap = ledger::parse_gap(&planted)?;
        let read = match ledger::read(&e.stdout) {
            Ok(r) => r,
            Err(why) => {
                return Ok(Verdict::Skipped {
                    reason: format!("unobserved (blind): {why}"),
                });
            }
        };
        let judged = ledger::judge(
            &read,
            &ledger::VendavalChecker,
            gap,
            o.max_duplicates.unwrap_or(0),
        );
        let verdict = judged.verdict;
        let _ = self.op.evidence().write(
            &format!("ledger-{}.json", a.id),
            serde_json::to_vec_pretty(
                &json!({"pod": pod, "plantedGap": planted, "sinks": judged.reports, "verdict": verdict}),
            )
            .unwrap_or_default()
            .as_slice(),
        );
        Ok(verdict)
    }
}
