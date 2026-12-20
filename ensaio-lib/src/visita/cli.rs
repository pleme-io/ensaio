//! `ensaio visita …` — the operator's handle on a guest trial.
//!
//! Every verb loads and validates the spec first, including that every kube
//! context it names was passed with `--allow-context`. A context the operator
//! did not name on the command line is never acted on.

use std::path::{Path, PathBuf};

use clap::Subcommand;

use super::command::{Evidence, Operator, ProcessRunner};
use super::config::{Target, VisitaConfig, VisitaFlags};
use super::env::OperatorEnvironment;
use super::snapshot::{self, NaturalState};
use super::spec::VisitaSpec;

#[derive(Subcommand, Debug)]
pub enum VisitaCommand {
    /// Compile and validate a `(defvisita …)` file; touch nothing.
    Validate {
        path: PathBuf,
        /// Kube context the spec may act on (repeatable). Every context the
        /// spec names must be listed.
        #[arg(long = "allow-context")]
        allow_context: Vec<String>,
        #[arg(long = "target")]
        target: Vec<String>,
        #[command(flatten)]
        config: shikumi::cli::ConfigArgs,
        #[command(flatten)]
        flags: VisitaFlags,
    },
    /// Capture the natural state only, into `<evidence>/natural-state.json`.
    Snapshot {
        path: PathBuf,
        #[arg(long = "allow-context")]
        allow_context: Vec<String>,
        #[arg(long = "target")]
        target: Vec<String>,
        #[command(flatten)]
        config: shikumi::cli::ConfigArgs,
        #[command(flatten)]
        flags: VisitaFlags,
        #[arg(long)]
        evidence: Option<PathBuf>,
        /// Read clusters through this kubeconfig instead of the ambient chain.
        #[arg(long)]
        kubeconfig: Option<PathBuf>,
    },
    /// Diff live state against a captured natural state. Exit 0 = restored.
    Diff {
        path: PathBuf,
        /// A `natural-state.json` written by `snapshot` or `run`.
        #[arg(long)]
        against: PathBuf,
        #[arg(long = "allow-context")]
        allow_context: Vec<String>,
        #[arg(long = "target")]
        target: Vec<String>,
        #[command(flatten)]
        config: shikumi::cli::ConfigArgs,
        #[command(flatten)]
        flags: VisitaFlags,
        #[arg(long)]
        evidence: Option<PathBuf>,
        #[arg(long)]
        kubeconfig: Option<PathBuf>,
    },
    /// Judge a recorded rollout (a visita's `rollout-*.jsonl` or a hand-run
    /// recorder's JSONL) against a surge bound. Touches no cluster. Exit 0 =
    /// held.
    JudgeRollout {
        /// JSONL, one sample per line.
        samples: PathBuf,
        /// `name=generation` baseline per Deployment (repeatable); a
        /// Deployment without one is judged from its first recorded
        /// generation onward.
        #[arg(long = "baseline")]
        baseline: Vec<String>,
        #[arg(long, default_value_t = 1)]
        max_surge: i64,
        #[arg(long, default_value_t = 0)]
        max_unavailable: i64,
        /// Judge only generations whose image tag starts with this.
        #[arg(long)]
        expect_image: Option<String>,
    },
    #[command(
        about = "Judge a branch plan against its trunk's plan (both `terraform show -json`, same live state): drift pending on trunk is absorbed, the rest must be declared occupancy. Touches nothing. Exit 0 = held"
    )]
    PlanDelta {
        baseline: PathBuf,
        candidate: PathBuf,
        #[arg(
            long = "expect",
            help = "`address#/json/pointer` (or `*#/pointer`) the branch may change; repeatable"
        )]
        expect: Vec<String>,
    },
    /// Snapshot, run the steps, undo, prove. Exit 0 = Certified (restored and
    /// every observation held), 1 = NotCertified, 2 = Inconclusive.
    Run {
        path: PathBuf,
        #[arg(long = "allow-context")]
        allow_context: Vec<String>,
        #[arg(long = "target")]
        target: Vec<String>,
        #[command(flatten)]
        config: shikumi::cli::ConfigArgs,
        #[command(flatten)]
        flags: VisitaFlags,
        #[arg(long)]
        evidence: Option<PathBuf>,
        #[arg(long)]
        kubeconfig: Option<PathBuf>,
    },
    #[command(
        about = "Finish runs whose process died: for each expired visita lease this operator holds (or --run), replay the persisted undo plan, release the lease, and diff against the run's natural state. Exit 0 = every reaped run restored"
    )]
    Reap {
        #[arg(long = "target", conflicts_with = "context")]
        target: Option<String>,
        #[arg(long = "context")]
        context: Option<String>,
        #[arg(long = "run")]
        run: Option<String>,
        #[arg(
            long = "watch",
            help = "Keep sweeping every reaper.every: reap each expired lease this operator holds; with --run, wait for that run's lease to lapse (reap it) or be released (exit 0)"
        )]
        watch: bool,
        #[command(flatten)]
        config: shikumi::cli::ConfigArgs,
        #[command(flatten)]
        flags: VisitaFlags,
        #[arg(long)]
        kubeconfig: Option<PathBuf>,
    },
    #[command(
        about = "Move a held carve's end later: the running wait, the lease expiry and every placed NodePool's expireAfter, under extend.maxTotal from the run start. Refused, before any write, past the cap or when a node expires first (unless --allow-node-expiry). Exit 0 = extended, 1 = refused"
    )]
    Extend {
        #[arg(long = "run")]
        run: Option<String>,
        #[arg(
            long = "by",
            conflicts_with = "until",
            required_unless_present = "until"
        )]
        by: Option<String>,
        #[arg(long = "until")]
        until: Option<String>,
        #[arg(long = "allow-node-expiry")]
        allow_node_expiry: bool,
        #[arg(long = "target", conflicts_with = "context")]
        target: Option<String>,
        #[arg(long = "context")]
        context: Option<String>,
        #[command(flatten)]
        config: shikumi::cli::ConfigArgs,
        #[command(flatten)]
        flags: VisitaFlags,
        #[arg(long)]
        kubeconfig: Option<PathBuf>,
    },
    #[command(
        about = "Run inside the target cluster as the in-cluster reaper's CronJob: read the run's visita Lease and, once past its deadline or lapsed, delete exactly what the plan names (NodePools, carved namespaces, owner-labelled namespaces), then the Lease, then the reaper's own namespace. Exit 0 = held or swept, 1 = a delete failed"
    )]
    ReapCluster {
        #[arg(long)]
        plan: PathBuf,
    },
}

pub struct Loaded {
    pub spec: VisitaSpec,
    pub config: VisitaConfig,
    pub target: Option<(String, Target)>,
}

fn load(
    path: &Path,
    allow: &[String],
    targets: &[String],
    config: &shikumi::cli::ConfigArgs,
    flags: &VisitaFlags,
) -> anyhow::Result<Loaded> {
    let cfg = VisitaConfig::resolve(config, flags).map_err(|e| anyhow::anyhow!(e))?;
    for (name, d) in cfg.targets.disabled() {
        eprintln!("visita config: target `{name}` disabled: {}", d.reason);
    }
    let src = std::fs::read_to_string(path)?;
    let given = super::params::flag_map(&flags.params)?;
    let spec = super::params::load(&src, &cfg.params, &given)
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?
        .relative_to(path.parent().unwrap_or_else(|| Path::new(".")));
    prepare(
        spec,
        &cfg,
        allow,
        targets,
        &super::tier::open_windows(&cfg.windows_dir()),
        guardrail::windows::now_unix(),
    )
    .map_err(|e| anyhow::anyhow!("{} is not runnable:\n{e}", path.display()))
}

pub fn prepare(
    mut spec: VisitaSpec,
    cfg: &VisitaConfig,
    allow: &[String],
    targets: &[String],
    windows: &[guardrail::model::ChangeWindow],
    now_unix: i64,
) -> Result<Loaded, String> {
    cfg.check()?;
    let mut allowed: Vec<String> = allow.to_vec();
    for t in targets {
        let entry = cfg.targets.entry(t).map_err(|e| format!("--target: {e}"))?;
        allowed.push(entry.context.clone());
    }
    if let Some(t) = spec.target.clone() {
        let entry = cfg.targets.entry(&t).map_err(|e| format!(":target: {e}"))?;
        if !targets.contains(&t) {
            return Err(format!(
                ":target `{t}` is not allowed; pass --target {t} to name it"
            ));
        }
        spec.fill_target_context(&entry.context);
    }
    spec.expand_schedules(&super::schedule::VendavalScheduler)?;
    spec.validate(&allowed)?;
    let mut no_aws = Vec::new();
    for f in &spec.fixtures {
        if let Some(
            a @ (super::spec::Action::AwsFis { .. } | super::spec::Action::Ec2ForceStop { .. }),
        ) = &f.action
        {
            let ok = a.contexts().iter().all(|c| {
                cfg.target_for_context(c)
                    .is_some_and(|(_, t)| t.aws.is_some())
            });
            if !ok {
                no_aws.push(format!(
                    "fixture `{}`: its context is not a registry target with `aws` access; cloud credentials come from the target config (targets.<name>.aws.profile/region), never from the spec",
                    f.name
                ));
            }
        }
    }
    if !no_aws.is_empty() {
        return Err(no_aws.join("\n"));
    }
    let gated = super::simulation::gate(&spec, cfg, now_unix);
    if !gated.is_empty() {
        return Err(gated.join("\n"));
    }
    let refusals = super::tier::check(&spec, cfg, windows, now_unix);
    if !refusals.is_empty() {
        return Err(refusals
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"));
    }
    let uncovered = super::coverage::gate(&spec, &cfg.coverage);
    if !uncovered.is_empty() {
        return Err(uncovered.join("\n"));
    }
    let target = spec
        .target
        .as_ref()
        .and_then(|t| cfg.targets.get(t).map(|e| (t.clone(), e.clone())))
        .or_else(|| {
            spec.contexts().iter().find_map(|c| {
                cfg.target_for_context(c)
                    .map(|(n, e)| (n.to_string(), e.clone()))
            })
        });
    if let Some((name, t)) = &target {
        let from = chrono::DateTime::from_timestamp(now_unix, 0).unwrap_or_default();
        let until = from + chrono::Duration::from_std(spec.held_for()).unwrap_or_default();
        if let Some(c) = super::stopwindow::crossing(&t.stop_windows, from, until)? {
            return Err(format!("target `{name}`: {c}"));
        }
    }
    Ok(Loaded {
        spec,
        config: cfg.clone(),
        target,
    })
}

fn evidence_dir(explicit: Option<PathBuf>, name: &str) -> PathBuf {
    explicit.unwrap_or_else(|| {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("ensaio/visita")
            .join(name)
            .join(chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string())
    })
}

/// Run one verb; returns the process exit code.
///
/// # Errors
///
/// A spec that does not load or validate, or an evidence directory that
/// cannot be created.
pub fn dispatch(cmd: VisitaCommand) -> anyhow::Result<i32> {
    let runner = ProcessRunner;
    match cmd {
        VisitaCommand::Validate {
            path,
            allow_context,
            target,
            config,
            flags,
        } => {
            let loaded = load(&path, &allow_context, &target, &config, &flags)?;
            if let Some((name, t)) = &loaded.target {
                println!("target {name}: context={} tier={:?}", t.context, t.tier);
            }
            let spec = loaded.spec;
            println!(
                "{}  natural-state={} fixtures={} assertions={} steps={} contexts={:?}",
                spec.name,
                spec.natural_state.len(),
                spec.fixtures.len(),
                spec.assertions.len(),
                spec.steps.len(),
                spec.contexts()
            );
            for (name, b) in &spec.bound {
                println!("param {name}={} ({})", b.value, b.from.word());
            }
            Ok(0)
        }
        VisitaCommand::Snapshot {
            path,
            allow_context,
            target,
            config,
            flags,
            evidence,
            kubeconfig,
        } => {
            let spec = load(&path, &allow_context, &target, &config, &flags)?.spec;
            let dir = evidence_dir(evidence, &spec.name);
            let ev = Evidence::open(&dir)?;
            let op = Operator::new(&runner, &ev, kubeconfig);
            let n = snapshot::capture(&op, &spec.natural_state, "natural-state")
                .map_err(|e| anyhow::anyhow!(e))?;
            let p = ev.write("natural-state.json", &serde_json::to_vec_pretty(&n)?)?;
            println!(
                "{} objects, address {}, {}",
                n.objects.len(),
                n.address,
                p.display()
            );
            Ok(0)
        }
        VisitaCommand::Diff {
            path,
            against,
            allow_context,
            target,
            config,
            flags,
            evidence,
            kubeconfig,
        } => {
            let spec = load(&path, &allow_context, &target, &config, &flags)?.spec;
            let natural: NaturalState = serde_json::from_slice(&std::fs::read(&against)?)?;
            let dir = evidence_dir(evidence, &spec.name);
            let ev = Evidence::open(&dir)?;
            let op = Operator::new(&runner, &ev, kubeconfig);
            let live = snapshot::capture(&op, &spec.natural_state, "restore-check")
                .map_err(|e| anyhow::anyhow!(e))?;
            let d = snapshot::diff(&natural, &live, &snapshot::effective_allow(&spec.allow));
            let body = serde_json::to_vec_pretty(&d)?;
            ev.write("restore-diff.json", &body)?;
            println!("{}", String::from_utf8_lossy(&body));
            eprintln!("evidence: {}", dir.display());
            Ok(i32::from(!d.is_empty()))
        }
        VisitaCommand::JudgeRollout {
            samples,
            baseline,
            max_surge,
            max_unavailable,
            expect_image,
        } => {
            let text = std::fs::read_to_string(&samples)?;
            let rows: Vec<super::judge::RolloutSample> = text
                .lines()
                .filter(|l| l.contains("\"name\""))
                .map(serde_json::from_str)
                .collect::<Result<_, _>>()?;
            let mut base: std::collections::BTreeMap<String, i64> =
                std::collections::BTreeMap::new();
            for b in &baseline {
                let (n, g) = b
                    .split_once('=')
                    .ok_or_else(|| anyhow::anyhow!("--baseline `{b}`: want name=generation"))?;
                base.insert(n.to_string(), g.parse()?);
            }
            for r in &rows {
                base.entry(r.name.clone()).or_insert(r.generation - 1);
            }
            let expect = expect_image.as_deref();
            let events =
                super::judge::rollout_events(&rows, &base, max_surge, max_unavailable, expect);
            let v = super::judge::rollout(&rows, &base, max_surge, max_unavailable, expect);
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({ "verdict": v, "events": events })
                )?
            );
            Ok(i32::from(!v.held()))
        }
        VisitaCommand::PlanDelta {
            baseline,
            candidate,
            expect,
        } => {
            let b: serde_json::Value = serde_json::from_slice(&std::fs::read(&baseline)?)?;
            let c: serde_json::Value = serde_json::from_slice(&std::fs::read(&candidate)?)?;
            let d = super::absorb::plan_delta(&b, &c, &expect).map_err(|e| anyhow::anyhow!(e))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "held": d.held(), "delta": d }))?
            );
            Ok(i32::from(!d.held()))
        }
        VisitaCommand::Run {
            path,
            allow_context,
            target,
            config,
            flags,
            evidence,
            kubeconfig,
        } => {
            let mut loaded = load(&path, &allow_context, &target, &config, &flags)?;
            let run_id = super::lease::run_id(&loaded.spec.name, chrono::Utc::now());
            if let Some(why) = install_in_cluster_reaper(&mut loaded, &run_id)? {
                eprintln!("{why}");
                return Ok(2);
            }
            if let Some(why) = credential_preflight(&loaded, kubeconfig.as_deref())? {
                eprintln!("{why}");
                return Ok(2);
            }
            let spec = &loaded.spec;
            let run_dir = super::lease::run_dir(&super::config::state_home(), &run_id);
            let dir = match (&evidence, &loaded.target) {
                (Some(e), _) => e.clone(),
                (None, Some(_)) => run_dir.clone(),
                (None, None) => evidence_dir(None, &spec.name),
            };
            let ev = Evidence::open(&dir)?;
            let op = Operator::new(&runner, &ev, kubeconfig.clone())
                .with_client_validation(loaded.config.kubectl.client_validation);
            let mut env = OperatorEnvironment::new(op)
                .with_run(&run_id)
                .with_aws(loaded.config.aws_access())
                .with_hold_poll(loaded.config.extend.poll_every());
            let interrupt = if loaded.config.interrupt.enabled {
                let i = super::interrupt::Interrupt::install().map_err(|e| anyhow::anyhow!(e))?;
                env = env.with_interrupt(i.clone());
                Some(i)
            } else {
                None
            };
            if let Some((name, t)) = &loaded.target {
                let cfg = &loaded.config;
                let operator = cfg.operator_id();
                env = env.with_stop_windows(t.stop_windows.clone());
                if cfg.lease.enabled {
                    let ttl = humantime::parse_duration(&cfg.lease.ttl)?;
                    env = env.with_lease(
                        super::lease::LeaseRequest::new(
                            spec,
                            &t.context,
                            &cfg.lease_namespace(t),
                            &operator,
                            &run_id,
                            ttl,
                        )
                        .with_renewal(cfg.lease.renewal)
                        .in_force(
                            super::extend::REQUESTS,
                            if cfg.extend.requests.enabled {
                                "enabled"
                            } else {
                                "disabled"
                            },
                        )
                        .in_force(super::extend::MAX_TOTAL, cfg.extend.max_total.clone()),
                    );
                    if cfg.extend.requests.enabled {
                        env = env.with_extend_requests(cfg.extend.cap(), &operator);
                    }
                    if cfg.extend.follow.enabled {
                        env = env.with_deadline_follow(cfg.extend.cap(), &operator);
                    }
                    if cfg.reaper.enabled {
                        let argv = reaper_argv(
                            &run_id,
                            name,
                            &operator,
                            &config,
                            &flags,
                            kubeconfig.as_ref(),
                        );
                        match spawn_reaper(&argv, &run_dir) {
                            Ok(pid) => eprintln!(
                                "run {run_id}: reaper watching (pid {pid}, log {})",
                                run_dir.join("reaper.log").display()
                            ),
                            Err(e) => eprintln!(
                                "run {run_id}: reaper not started ({e}); `ensaio {}` finishes it",
                                argv.join(" ")
                            ),
                        }
                    }
                }
                env = env.with_plan(
                    run_dir.clone(),
                    super::lease::RunPlan {
                        run: run_id.clone(),
                        operator,
                        target: Some(name.clone()),
                        lease: None,
                        spec: spec.clone(),
                        placed: Vec::new(),
                        ledger: serde_json::Value::Null,
                        finished: false,
                    },
                );
                eprintln!(
                    "run {run_id}: target {name} ({:?}), plan {}",
                    t.tier,
                    run_dir.display()
                );
            }

            let report = super::run(spec, &env).map_err(|e| anyhow::anyhow!(e))?;
            if dir != run_dir && loaded.target.is_some() {
                let _ = std::fs::copy(
                    dir.join("natural-state.json"),
                    run_dir.join("natural-state.json"),
                );
            }
            println!(
                "{}",
                std::fs::read_to_string(dir.join("summary.md")).unwrap_or_default()
            );
            eprintln!("evidence: {}", dir.display());
            if let Some(sig) = interrupt
                .as_ref()
                .and_then(super::interrupt::Interrupt::signal)
            {
                eprintln!(
                    "{}: undone {:?}, restore verdict {:?}",
                    super::interrupt::name(sig),
                    report.undone,
                    report.receipt.verdict
                );
                return Ok(super::interrupt::exit_code(sig));
            }
            Ok(match report.receipt.verdict {
                crate::CertVerdict::Certified => 0,
                crate::CertVerdict::NotCertified => 1,
                crate::CertVerdict::Inconclusive => 2,
            })
        }
        VisitaCommand::Reap {
            target,
            context,
            run,
            watch,
            config,
            flags,
            kubeconfig,
        } => reap(
            &runner,
            &ReapArgs {
                target,
                context,
                run,
                watch,
            },
            &config,
            &flags,
            kubeconfig.as_ref(),
        ),
        VisitaCommand::ReapCluster { plan } => reap_cluster(&plan),
        VisitaCommand::Extend {
            run,
            by,
            until,
            allow_node_expiry,
            target,
            context,
            config,
            flags,
            kubeconfig,
        } => extend(
            &runner,
            &ExtendArgs {
                run,
                by,
                until,
                allow_node_expiry,
                target,
                context,
            },
            &config,
            &flags,
            kubeconfig.as_ref(),
        ),
    }
}

fn install_in_cluster_reaper(loaded: &mut Loaded, run_id: &str) -> anyhow::Result<Option<String>> {
    let Some((name, t)) = loaded.target.clone() else {
        return Ok(None);
    };
    let cfg = &loaded.config;
    let rc = &cfg.reaper.in_cluster;
    if !super::incluster::eligible(rc, t.tier, cfg.lease.enabled) {
        return Ok(None);
    }
    if let Some(why) = super::incluster::image_refusal(&rc.image) {
        return Ok(Some(format!(
            "target `{name}` ({:?}) is not runnable before any write: {why}",
            t.tier
        )));
    }
    let ttl = humantime::parse_duration(&cfg.lease.ttl)?;
    let reaper = super::incluster::plan_of(
        &loaded.spec,
        &super::incluster::Params {
            run: run_id,
            context: &t.context,
            lease_namespace: &cfg.lease_namespace(&t),
            ttl_secs: ttl.as_secs(),
            grace_secs: rc.grace_secs(),
            image: &rc.image,
            schedule: &rc.schedule,
            rules: &rc.owners,
        },
    );
    eprintln!(
        "run {run_id}: in-cluster reaper {} on {name}: nodepools {:?}, namespaces {:?}, owners {:?}",
        reaper.plan.home, reaper.plan.nodepools, reaper.plan.namespaces, reaper.plan.owners
    );
    super::incluster::install(&mut loaded.spec, &t.context, reaper);
    Ok(None)
}

fn credential_preflight(
    loaded: &Loaded,
    kubeconfig: Option<&Path>,
) -> anyhow::Result<Option<String>> {
    let cfg = &loaded.config.credential;
    let ctx = loaded
        .target
        .as_ref()
        .map(|(_, t)| t.context.clone())
        .or_else(|| loaded.spec.contexts().first().map(ToString::to_string));
    let Some(ctx) = ctx else {
        return Ok(None);
    };
    let end =
        chrono::Utc::now() + chrono::Duration::from_std(loaded.spec.held_for()).unwrap_or_default();
    match super::credential::preflight(cfg, kubeconfig, &ctx, end, "the run") {
        super::credential::Preflight::Refused { reason } => Ok(Some(reason)),
        super::credential::Preflight::Warned { reason } => {
            eprintln!("warning: {reason}");
            Ok(None)
        }
        super::credential::Preflight::Clear { expiry } => {
            eprintln!("credential: {}", serde_json::to_string(&expiry)?);
            Ok(None)
        }
        super::credential::Preflight::Off => Ok(None),
    }
}

fn reap_cluster(plan_path: &Path) -> anyhow::Result<i32> {
    let plan = super::incluster::read_plan(plan_path).map_err(|e| anyhow::anyhow!(e))?;
    let sweep = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async {
            let client = kube::Client::try_default()
                .await
                .map_err(|e| anyhow::anyhow!("in-cluster client: {e}"))?;
            let cluster = super::incluster::KubeCluster { client };
            Ok::<_, anyhow::Error>(
                super::incluster::sweep(&plan, &cluster, chrono::Utc::now()).await,
            )
        })
    })?;
    println!("{}", serde_json::to_string(&sweep)?);
    Ok(i32::from(sweep.failed()))
}

fn lease_site(
    cfg: &VisitaConfig,
    target: Option<&str>,
    context: Option<&str>,
    verb: &str,
) -> anyhow::Result<(String, String)> {
    Ok(match (target, context) {
        (Some(t), _) => {
            let e = cfg
                .targets
                .entry(t)
                .map_err(|e| anyhow::anyhow!("--target: {e}"))?;
            (e.context.clone(), cfg.lease_namespace(e))
        }
        (None, Some(c)) => match cfg.target_for_context(c) {
            Some((_, e)) => (c.to_string(), cfg.lease_namespace(e)),
            None => (
                c.to_string(),
                cfg.lease
                    .namespace
                    .clone()
                    .unwrap_or_else(|| "default".into()),
            ),
        },
        (None, None) => anyhow::bail!("{verb} needs --target <name> or --context <ctx>"),
    })
}

struct ExtendArgs {
    run: Option<String>,
    by: Option<String>,
    until: Option<String>,
    allow_node_expiry: bool,
    target: Option<String>,
    context: Option<String>,
}

fn extend(
    runner: &ProcessRunner,
    a: &ExtendArgs,
    config: &shikumi::cli::ConfigArgs,
    flags: &VisitaFlags,
    kubeconfig: Option<&PathBuf>,
) -> anyhow::Result<i32> {
    let cfg = VisitaConfig::resolve(config, flags).map_err(|e| anyhow::anyhow!(e))?;
    cfg.check().map_err(|e| anyhow::anyhow!(e))?;
    let ask = match (&a.by, &a.until) {
        (Some(b), _) => super::extend::Ask::By(humantime::parse_duration(b)?),
        (None, Some(u)) => super::extend::Ask::Until(
            chrono::DateTime::parse_from_rfc3339(u)
                .map_err(|e| anyhow::anyhow!("--until `{u}`: {e}"))?
                .with_timezone(&chrono::Utc),
        ),
        (None, None) => anyhow::bail!("extend needs --by <duration> or --until <rfc3339>"),
    };
    let operator = cfg.operator_id();
    let state = super::config::state_home();
    let run = match &a.run {
        Some(r) => r.clone(),
        None => {
            let (ctx, ns) = lease_site(
                &cfg,
                a.target.as_deref(),
                a.context.as_deref(),
                "extend without --run",
            )?;
            let scratch = state
                .join("ensaio/visita/extend")
                .join(chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string());
            let ev = Evidence::open(&scratch)?;
            let lister = OperatorEnvironment::new(Operator::new(runner, &ev, kubeconfig.cloned()));
            let leases = lister.leases(&ctx, &ns).map_err(|e| anyhow::anyhow!(e))?;
            super::extend::pick_run(&leases, &operator, None).map_err(|e| anyhow::anyhow!(e))?
        }
    };
    let dir = super::lease::run_dir(&state, &run);
    let plan = super::lease::read_plan(&dir).map_err(|e| anyhow::anyhow!(e))?;
    let ev_dir = dir.join(format!(
        "extend-{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ")
    ));
    let ev = Evidence::open(&ev_dir)?;
    let windows = plan
        .target
        .as_deref()
        .and_then(|t| cfg.targets.get(t))
        .map(|t| t.stop_windows.clone())
        .unwrap_or_default();
    let gate_cfg = cfg.credential.clone();
    let gate_ctx = plan.lease.as_ref().map(|l| l.context.clone());
    let gate_kube = kubeconfig.cloned();
    let env = OperatorEnvironment::new(Operator::new(runner, &ev, kubeconfig.cloned()))
        .with_run(&plan.run)
        .with_plan(dir.clone(), plan.clone())
        .with_stop_windows(windows)
        .with_credential_gate(Box::new(move |end| {
            let ctx = gate_ctx.as_deref()?;
            match super::credential::preflight(
                &gate_cfg,
                gate_kube.as_deref(),
                ctx,
                end,
                "the extended hold",
            ) {
                super::credential::Preflight::Refused { reason } => Some(reason),
                super::credential::Preflight::Warned { reason } => {
                    eprintln!("warning: {reason}");
                    None
                }
                _ => None,
            }
        }));
    match env.extend(&plan, ask, cfg.extend.cap(), a.allow_node_expiry, &operator) {
        Ok(mut r) => {
            let code = if cfg.extend.follow.enabled {
                let ack = env.await_holder(
                    &plan,
                    &r.until,
                    cfg.extend.ack_wait(),
                    cfg.extend
                        .poll_every()
                        .min(std::time::Duration::from_secs(5)),
                );
                let code = match &ack {
                    super::extend::HolderAck::HeldByRunningWait { .. } => 0,
                    super::extend::HolderAck::RefusedByRunningWait { .. } => 1,
                    super::extend::HolderAck::NoLiveHolder { .. } => 2,
                };
                r.holder = Some(ack);
                code
            } else {
                0
            };
            println!("{}", serde_json::to_string_pretty(&r)?);
            println!(
                "{}: lease granted until {} (was {}); existing nodes keep the expiry they were created with",
                r.run, r.until, r.from
            );
            if let Some(h) = &r.holder {
                println!("{h}");
            }
            eprintln!("evidence: {}", ev_dir.display());
            Ok(code)
        }
        Err(super::extend::ExtendError::Refused(why)) => {
            println!("{}", serde_json::to_string_pretty(&why)?);
            eprintln!("{why}");
            Ok(1)
        }
        Err(super::extend::ExtendError::Failed(e)) => {
            Err(anyhow::anyhow!("{run}: {e}; evidence {}", ev_dir.display()))
        }
    }
}

struct ReapArgs {
    target: Option<String>,
    context: Option<String>,
    run: Option<String>,
    watch: bool,
}

#[must_use]
pub fn reaper_argv(
    run: &str,
    target: &str,
    operator: &str,
    config: &shikumi::cli::ConfigArgs,
    flags: &VisitaFlags,
    kubeconfig: Option<&PathBuf>,
) -> Vec<String> {
    let mut a: Vec<String> = [
        "visita",
        "reap",
        "--watch",
        "--run",
        run,
        "--target",
        target,
        "--operator",
        operator,
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    for c in &config.config {
        a.extend(["--config".into(), c.display().to_string()]);
    }
    for s in &config.set {
        a.extend(["--set".into(), s.to_string()]);
    }
    if let Some(ns) = &flags.lease.lease_namespace {
        a.extend(["--lease-namespace".into(), ns.clone()]);
    }
    if let Some(k) = kubeconfig {
        a.extend(["--kubeconfig".into(), k.display().to_string()]);
    }
    a
}

fn spawn_reaper(argv: &[String], run_dir: &Path) -> Result<u32, String> {
    use std::os::unix::process::CommandExt;
    std::fs::create_dir_all(run_dir).map_err(|e| e.to_string())?;
    let log = std::fs::File::create(run_dir.join("reaper.log")).map_err(|e| e.to_string())?;
    let err = log.try_clone().map_err(|e| e.to_string())?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    std::process::Command::new(exe)
        .args(argv)
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(err)
        .process_group(0)
        .spawn()
        .map(|c| c.id())
        .map_err(|e| e.to_string())
}

fn reap(
    runner: &ProcessRunner,
    a: &ReapArgs,
    config: &shikumi::cli::ConfigArgs,
    flags: &VisitaFlags,
    kubeconfig: Option<&PathBuf>,
) -> anyhow::Result<i32> {
    let cfg = VisitaConfig::resolve(config, flags).map_err(|e| anyhow::anyhow!(e))?;
    let (ctx, ns) = lease_site(&cfg, a.target.as_deref(), a.context.as_deref(), "reap")?;
    let site = super::reap::Site {
        runner,
        state: super::config::state_home(),
        operator: cfg.operator_id(),
        context: ctx.clone(),
        namespace: ns.clone(),
        kubeconfig: kubeconfig.cloned(),
        client_validation: cfg.kubectl.client_validation,
        aws: cfg.aws_access(),
    };
    if a.watch {
        let interrupt = super::interrupt::Interrupt::install().map_err(|e| anyhow::anyhow!(e))?;
        let which = a
            .run
            .clone()
            .map_or(super::reap::Watch::Every, super::reap::Watch::Run);
        eprintln!(
            "reaper: watching {ctx}/{ns} for `{}` every {} ({which:?})",
            site.operator, cfg.reaper.every
        );
        let end = super::reap::watch(
            &site,
            &which,
            cfg.reaper.interval(),
            cfg.reaper.grace(),
            &|| interrupt.signal().is_some(),
            &mut |o| println!("{} {}", chrono::Utc::now().to_rfc3339(), o.line),
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        println!("reaper: {end:?}");
        return Ok(match end {
            super::reap::WatchEnd::Reaped {
                restored: false, ..
            } => 1,
            _ => 0,
        });
    }
    let leases = site.leases().map_err(|e| anyhow::anyhow!(e))?;
    let chosen = super::reap::select(
        &leases,
        &site.operator,
        a.run.as_deref(),
        chrono::Utc::now(),
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    if chosen.is_empty() {
        println!(
            "nothing to reap: no expired visita lease held by `{}` in {ctx}/{ns}",
            site.operator
        );
        return Ok(0);
    }
    let outcomes = site.reap_all(&chosen).map_err(|e| anyhow::anyhow!(e))?;
    for o in &outcomes {
        println!("{}", o.line);
    }
    Ok(i32::from(!outcomes.iter().all(|o| o.restored)))
}
