use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use shikumi::TieredConfig;

use super::spec::Action;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum FixtureClass {
    Annotate,
    Patch,
    ResizePod,
    RolloutRestart,
    DispatchWorkflow,
    ArgoSync,
    RabbitmqCloseConnections,
    ApplyManifest,
    Exec,
    CarveNamespace,
    Fence,
    CarveNode,
    ArgocdPause,
    DeleteRunnerPod,
    CarveNodepool,
    ChaosEngine,
    PodChaos,
    NetworkChaos,
    IoChaos,
    TimeChaos,
    StressChaos,
    DeletePod,
    Partition,
    FillDisk,
    Signal,
    AwsFis,
    Ec2ForceStop,
    InClusterReaper,
}

impl FixtureClass {
    pub const ALL: &'static [Self] = &[
        Self::Annotate,
        Self::Patch,
        Self::ResizePod,
        Self::RolloutRestart,
        Self::DispatchWorkflow,
        Self::ArgoSync,
        Self::RabbitmqCloseConnections,
        Self::ApplyManifest,
        Self::Exec,
        Self::CarveNamespace,
        Self::Fence,
        Self::CarveNode,
        Self::ArgocdPause,
        Self::DeleteRunnerPod,
        Self::CarveNodepool,
        Self::ChaosEngine,
        Self::PodChaos,
        Self::NetworkChaos,
        Self::IoChaos,
        Self::TimeChaos,
        Self::StressChaos,
        Self::DeletePod,
        Self::Partition,
        Self::FillDisk,
        Self::Signal,
        Self::AwsFis,
        Self::Ec2ForceStop,
        Self::InClusterReaper,
    ];

    #[must_use]
    pub fn of(a: &Action) -> Self {
        match a {
            Action::Annotate { .. } => Self::Annotate,
            Action::Patch { .. } => Self::Patch,
            Action::ResizePod { .. } => Self::ResizePod,
            Action::RolloutRestart { .. } => Self::RolloutRestart,
            Action::DispatchWorkflow { .. } => Self::DispatchWorkflow,
            Action::ArgoSync { .. } => Self::ArgoSync,
            Action::RabbitmqCloseConnections { .. } => Self::RabbitmqCloseConnections,
            Action::ApplyManifest { .. } => Self::ApplyManifest,
            Action::Exec { .. } => Self::Exec,
            Action::CarveNamespace { .. } => Self::CarveNamespace,
            Action::Fence { .. } => Self::Fence,
            Action::CarveNode { .. } => Self::CarveNode,
            Action::ArgocdPause { .. } => Self::ArgocdPause,
            Action::DeleteRunnerPod { .. } => Self::DeleteRunnerPod,
            Action::CarveNodepool { .. } => Self::CarveNodepool,
            Action::ChaosEngine { .. } => Self::ChaosEngine,
            Action::PodChaos { .. } => Self::PodChaos,
            Action::NetworkChaos { .. } => Self::NetworkChaos,
            Action::IoChaos { .. } => Self::IoChaos,
            Action::TimeChaos { .. } => Self::TimeChaos,
            Action::StressChaos { .. } => Self::StressChaos,
            Action::DeletePod { .. } => Self::DeletePod,
            Action::Partition { .. } => Self::Partition,
            Action::FillDisk { .. } => Self::FillDisk,
            Action::Signal { .. } => Self::Signal,
            Action::AwsFis { .. } => Self::AwsFis,
            Action::Ec2ForceStop { .. } => Self::Ec2ForceStop,
            Action::InClusterReaper { .. } => Self::InClusterReaper,
        }
    }

    #[must_use]
    pub fn word(self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Tier {
    Production,
    Staging,
    Development,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Carve {
    pub allow: BTreeSet<FixtureClass>,
    pub requires_window: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_tag: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Target {
    pub context: String,
    pub tier: Tier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default)]
    pub carve: Carve,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws: Option<AwsAccess>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop_windows: Vec<super::stopwindow::StopWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disabled {
    pub reason: String,
    pub raw: serde_json::Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Targets {
    loaded: BTreeMap<String, Target>,
    disabled: BTreeMap<String, Disabled>,
}

impl Targets {
    #[must_use]
    pub fn disabled(&self) -> &BTreeMap<String, Disabled> {
        &self.disabled
    }

    pub fn entry(&self, name: &str) -> Result<&Target, String> {
        if let Some(t) = self.loaded.get(name) {
            return Ok(t);
        }
        match self.disabled.get(name) {
            Some(d) => Err(format!(
                "target `{name}` is disabled: {}; the other targets load",
                d.reason
            )),
            None => Err(format!(
                "target `{name}` is not in the visita target registry"
            )),
        }
    }
}

impl From<BTreeMap<String, Target>> for Targets {
    fn from(loaded: BTreeMap<String, Target>) -> Self {
        Self {
            loaded,
            disabled: BTreeMap::new(),
        }
    }
}

impl std::ops::Deref for Targets {
    type Target = BTreeMap<String, Target>;
    fn deref(&self) -> &Self::Target {
        &self.loaded
    }
}

impl std::ops::DerefMut for Targets {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.loaded
    }
}

impl Serialize for Targets {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut m = s.serialize_map(Some(self.loaded.len() + self.disabled.len()))?;
        for (k, v) in &self.loaded {
            m.serialize_entry(k, v)?;
        }
        for (k, v) in &self.disabled {
            m.serialize_entry(k, &v.raw)?;
        }
        m.end()
    }
}

impl<'de> Deserialize<'de> for Targets {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = BTreeMap::<String, serde_json::Value>::deserialize(d)?;
        let mut out = Self::default();
        for (name, v) in raw {
            match serde_json::from_value::<Target>(v.clone()) {
                Ok(t) => {
                    out.loaded.insert(name, t);
                }
                Err(e) => {
                    out.disabled.insert(
                        name,
                        Disabled {
                            reason: e.to_string(),
                            raw: v,
                        },
                    );
                }
            }
        }
        Ok(out)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct AwsAccess {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct LeaseDefaults {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub ttl: String,
    pub renewal: super::lease::Renewal,
}

impl Default for LeaseDefaults {
    fn default() -> Self {
        Self {
            enabled: false,
            namespace: None,
            ttl: String::new(),
            renewal: super::lease::Renewal::Renewing,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct ReaperPolicy {
    pub enabled: bool,
    pub every: String,
    pub acquire_grace: String,
    pub in_cluster: InClusterReaper,
}

impl Default for ReaperPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            every: "1m".into(),
            acquire_grace: "15m".into(),
            in_cluster: InClusterReaper::default(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct InClusterReaper {
    pub enabled: bool,
    pub tiers: Vec<Tier>,
    pub image: String,
    pub schedule: String,
    pub grace: String,
    pub owners: Vec<super::incluster::OwnerRule>,
}

impl Default for InClusterReaper {
    fn default() -> Self {
        Self {
            enabled: true,
            tiers: vec![Tier::Staging],
            image: String::new(),
            schedule: "*/2 * * * *".into(),
            grace: "5m".into(),
            owners: vec![super::incluster::OwnerRule::default()],
        }
    }
}

impl InClusterReaper {
    #[must_use]
    pub fn grace_secs(&self) -> u64 {
        humantime::parse_duration(&self.grace).map_or(300, |d| d.as_secs())
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum OnBlind {
    #[default]
    Refuse,
    Warn,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct CredentialPreflight {
    pub enabled: bool,
    pub margin: String,
    pub blind: OnBlind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

impl Default for CredentialPreflight {
    fn default() -> Self {
        Self {
            enabled: true,
            margin: "15m".into(),
            blind: OnBlind::Refuse,
            profile: None,
        }
    }
}

impl CredentialPreflight {
    #[must_use]
    pub fn margin(&self) -> std::time::Duration {
        humantime::parse_duration(&self.margin).unwrap_or(std::time::Duration::from_secs(900))
    }
}

impl ReaperPolicy {
    #[must_use]
    pub fn interval(&self) -> std::time::Duration {
        humantime::parse_duration(&self.every).unwrap_or(std::time::Duration::from_secs(60))
    }

    #[must_use]
    pub fn grace(&self) -> std::time::Duration {
        humantime::parse_duration(&self.acquire_grace)
            .unwrap_or(std::time::Duration::from_secs(900))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct InterruptPolicy {
    pub enabled: bool,
}

impl Default for InterruptPolicy {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct Windows {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct SimulationPolicy {
    pub enabled: bool,
    pub max_age: String,
    pub name_patterns: Vec<String>,
}

impl Default for SimulationPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_age: "24h".into(),
            name_patterns: vec!["repro".into(), "simulat".into()],
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct CoveragePolicy {
    pub enabled: bool,
}

impl Default for CoveragePolicy {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct Hazard {
    pub id: String,
    pub enabled: bool,
    pub images_all: Vec<Vec<String>>,
    pub satisfied_by: Vec<String>,
    pub why: String,
    pub read: String,
}

impl Default for Hazard {
    fn default() -> Self {
        Self {
            id: String::new(),
            enabled: true,
            images_all: Vec::new(),
            satisfied_by: Vec::new(),
            why: String::new(),
            read: String::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct ExtendPolicy {
    pub max_total: String,
    pub poll: String,
    pub requests: EnabledByDefault,
    pub follow: EnabledByDefault,
    pub ack_wait: String,
}

impl Default for ExtendPolicy {
    fn default() -> Self {
        Self {
            max_total: "12h".into(),
            poll: "30s".into(),
            requests: EnabledByDefault::default(),
            follow: EnabledByDefault::default(),
            ack_wait: "75s".into(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct EnabledByDefault {
    pub enabled: bool,
}

impl Default for EnabledByDefault {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl ExtendPolicy {
    #[must_use]
    pub fn cap(&self) -> std::time::Duration {
        humantime::parse_duration(&self.max_total).unwrap_or_default()
    }

    #[must_use]
    pub fn poll_every(&self) -> std::time::Duration {
        humantime::parse_duration(&self.poll).unwrap_or(std::time::Duration::from_secs(30))
    }

    #[must_use]
    pub fn ack_wait(&self) -> std::time::Duration {
        humantime::parse_duration(&self.ack_wait).unwrap_or(std::time::Duration::from_secs(75))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct Kubectl {
    pub client_validation: bool,
}

impl Default for Kubectl {
    fn default() -> Self {
        Self {
            client_validation: true,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct VisitaConfig {
    pub targets: Targets,
    pub lease: LeaseDefaults,
    pub windows: Windows,
    pub kubectl: Kubectl,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
    pub simulation: SimulationPolicy,
    pub hazards: Vec<Hazard>,
    pub coverage: CoveragePolicy,
    pub extend: ExtendPolicy,
    pub reaper: ReaperPolicy,
    pub interrupt: InterruptPolicy,
    pub credential: CredentialPreflight,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
}

pub const APP: &str = "visita";

impl TieredConfig for VisitaConfig {
    fn bare() -> Self {
        Self::default()
    }

    fn prescribed_default() -> Self {
        Self {
            lease: LeaseDefaults {
                enabled: true,
                namespace: None,
                ttl: "1h".into(),
                renewal: super::lease::Renewal::Renewing,
            },
            ..Self::default()
        }
    }
}

#[derive(Serialize, Debug, Clone, Default, clap::Args)]
pub struct VisitaFlags {
    #[arg(long = "operator")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
    #[command(flatten)]
    #[serde(skip_serializing_if = "LeaseFlags::is_empty")]
    pub lease: LeaseFlags,
    #[arg(long = "param", value_name = "NAME=VALUE")]
    #[serde(skip)]
    pub params: Vec<String>,
}

#[derive(Serialize, Debug, Clone, Default, clap::Args)]
pub struct LeaseFlags {
    #[arg(long = "lease-ttl")]
    #[serde(rename = "ttl", skip_serializing_if = "Option::is_none")]
    pub lease_ttl: Option<String>,
    #[arg(long = "lease-namespace")]
    #[serde(rename = "namespace", skip_serializing_if = "Option::is_none")]
    pub lease_namespace: Option<String>,
    #[arg(long = "lease-enabled")]
    #[serde(rename = "enabled", skip_serializing_if = "Option::is_none")]
    pub lease_enabled: Option<bool>,
}

impl LeaseFlags {
    fn is_empty(&self) -> bool {
        self.lease_ttl.is_none() && self.lease_namespace.is_none() && self.lease_enabled.is_none()
    }
}

impl VisitaConfig {
    pub fn resolve(args: &shikumi::cli::ConfigArgs, flags: &VisitaFlags) -> Result<Self, String> {
        args.resolve::<Self>(APP, flags)
            .map(shikumi::ProgressiveResolution::into_value)
            .map_err(|e| format!("visita config: {e}"))
    }

    pub fn from_layers(layers: &[shikumi::ProgressiveLayer]) -> Result<Self, String> {
        Self::try_resolve_progressive_with(layers)
            .map(shikumi::ProgressiveResolution::into_value)
            .map_err(|e| format!("visita config: {e}"))
    }

    pub fn check(&self) -> Result<(), String> {
        let mut errs = Vec::new();
        for (name, t) in self.targets.iter() {
            if t.context.is_empty() {
                errs.push(format!("target `{name}`: no context"));
            }
            if t.tier == Tier::Production && !t.carve.requires_window {
                errs.push(format!(
                    "target `{name}` is tier production and does not require a change window; production writes only inside one"
                ));
            }
        }
        if self.lease.enabled && humantime::parse_duration(&self.lease.ttl).is_err() {
            errs.push(format!("lease.ttl `{}` is not a duration", self.lease.ttl));
        }
        for (name, t) in self.targets.iter() {
            for w in &t.stop_windows {
                if let Err(e) = w.check() {
                    errs.push(format!("target `{name}`: {e}"));
                }
            }
        }
        for (k, v) in [
            ("extend.maxTotal", &self.extend.max_total),
            ("extend.poll", &self.extend.poll),
            ("extend.ackWait", &self.extend.ack_wait),
            ("reaper.every", &self.reaper.every),
            ("reaper.acquireGrace", &self.reaper.acquire_grace),
            ("reaper.inCluster.grace", &self.reaper.in_cluster.grace),
            ("credential.margin", &self.credential.margin),
        ] {
            if humantime::parse_duration(v).is_err() {
                errs.push(format!("{k} `{v}` is not a duration"));
            }
        }
        if self.reaper.in_cluster.enabled
            && self.reaper.in_cluster.schedule.split_whitespace().count() != 5
        {
            errs.push(format!(
                "reaper.inCluster.schedule `{}` is not a five-field cron schedule",
                self.reaper.in_cluster.schedule
            ));
        }
        if self.reaper.in_cluster.enabled
            && !self.reaper.in_cluster.image.is_empty()
            && let Some(why) = super::incluster::image_refusal(&self.reaper.in_cluster.image)
        {
            errs.push(why);
        }
        if self.simulation.enabled && humantime::parse_duration(&self.simulation.max_age).is_err() {
            errs.push(format!(
                "simulation.maxAge `{}` is not a duration",
                self.simulation.max_age
            ));
        }
        for h in &self.hazards {
            if h.id.is_empty() || h.images_all.is_empty() || h.why.is_empty() {
                errs.push(format!(
                    "hazard `{}`: id, imagesAll and why are required",
                    h.id
                ));
            }
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(errs.join("\n"))
        }
    }

    #[must_use]
    pub fn target_for_context(&self, context: &str) -> Option<(&str, &Target)> {
        self.targets
            .iter()
            .find(|(_, t)| t.context == context)
            .map(|(n, t)| (n.as_str(), t))
    }

    #[must_use]
    pub fn aws_access(&self) -> BTreeMap<String, AwsAccess> {
        self.targets
            .values()
            .filter_map(|t| t.aws.clone().map(|a| (t.context.clone(), a)))
            .collect()
    }

    #[must_use]
    pub fn operator_id(&self) -> String {
        self.operator
            .clone()
            .or_else(|| std::env::var("USER").ok())
            .unwrap_or_else(|| "operator".into())
    }

    #[must_use]
    pub fn lease_namespace(&self, target: &Target) -> String {
        self.lease
            .namespace
            .clone()
            .or_else(|| target.namespace.clone())
            .unwrap_or_else(|| "default".into())
    }

    #[must_use]
    pub fn windows_dir(&self) -> PathBuf {
        self.windows
            .dir
            .clone()
            .unwrap_or_else(|| state_home().join("guardrail/windows.d"))
    }
}

#[must_use]
pub fn state_home() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("."))
}
