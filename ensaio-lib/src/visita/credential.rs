use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sha1::Digest;

use super::config::{CredentialPreflight, OnBlind};
use super::lease::micro;

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", tag = "credential")]
pub enum Expiry {
    At {
        profile: String,
        expires: String,
        source: String,
    },
    Never {
        profile: String,
        source: String,
    },
    Blind {
        profile: Option<String>,
        reason: String,
    },
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", tag = "preflight")]
pub enum Preflight {
    Clear { expiry: Expiry },
    Refused { reason: String },
    Warned { reason: String },
    Off,
}

impl Preflight {
    #[must_use]
    pub fn refusal(&self) -> Option<&str> {
        match self {
            Self::Refused { reason } => Some(reason),
            _ => None,
        }
    }
}

type Ini = BTreeMap<String, BTreeMap<String, String>>;

#[must_use]
pub fn parse_ini(text: &str) -> Ini {
    let mut out: Ini = BTreeMap::new();
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(s) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = s.trim().split_whitespace().collect::<Vec<_>>().join(" ");
            out.entry(section.clone()).or_default();
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            out.entry(section.clone())
                .or_default()
                .insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    out
}

fn profile_section<'a>(ini: &'a Ini, profile: &str) -> Option<&'a BTreeMap<String, String>> {
    ini.get(&format!("profile {profile}"))
        .or_else(|| (profile == "default").then(|| ini.get("default")).flatten())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsoKey {
    Session { name: String, start_url: String },
    Legacy { start_url: String },
    NotSso,
}

pub fn sso_key(ini: &Ini, profile: &str) -> Result<SsoKey, String> {
    let mut p = profile.to_string();
    for _ in 0..8 {
        let sec = profile_section(ini, &p)
            .ok_or_else(|| format!("profile `{p}` is not in the AWS config"))?;
        if let Some(s) = sec.get("sso_session") {
            let start_url = ini
                .get(&format!("sso-session {s}"))
                .and_then(|x| x.get("sso_start_url"))
                .cloned()
                .ok_or_else(|| {
                    format!("sso-session `{s}` (profile `{p}`) names no sso_start_url")
                })?;
            return Ok(SsoKey::Session {
                name: s.clone(),
                start_url,
            });
        }
        if let Some(u) = sec.get("sso_start_url") {
            return Ok(SsoKey::Legacy {
                start_url: u.clone(),
            });
        }
        match sec.get("source_profile") {
            Some(src) if src != &p => p.clone_from(src),
            _ => return Ok(SsoKey::NotSso),
        }
    }
    Err(format!(
        "profile `{profile}`: source_profile chain deeper than 8"
    ))
}

#[must_use]
pub fn cache_file(key: &SsoKey) -> Option<String> {
    let input = match key {
        SsoKey::Session { name, .. } => name,
        SsoKey::Legacy { start_url } => start_url,
        SsoKey::NotSso => return None,
    };
    let digest = sha1::Sha1::digest(input.as_bytes());
    Some(format!(
        "{}.json",
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    ))
}

pub fn token_expiry(cache_json: &str) -> Result<DateTime<Utc>, String> {
    let v: Value = serde_json::from_str(cache_json).map_err(|e| format!("not JSON: {e}"))?;
    let t = v
        .get("expiresAt")
        .and_then(Value::as_str)
        .ok_or("names no expiresAt")?;
    DateTime::parse_from_rfc3339(t)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| format!("expiresAt `{t}`: {e}"))
}

#[must_use]
pub fn effective_expiry(
    cache_json: &str,
    file: &str,
    token: DateTime<Utc>,
    export: &dyn Fn() -> Result<Option<DateTime<Utc>>, String>,
) -> (DateTime<Utc>, String) {
    let at_token = (
        token,
        format!("~/.aws/sso/cache/{file} expiresAt (access token)"),
    );
    let Ok(v) = serde_json::from_str::<Value>(cache_json) else {
        return at_token;
    };
    let ts = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc))
    };
    let refreshable = v
        .get("refreshToken")
        .and_then(Value::as_str)
        .is_some_and(|r| !r.is_empty());
    let Some(registration) = ts("registrationExpiresAt").filter(|_| refreshable) else {
        return at_token;
    };
    let session = ts("sessionExpiry")
        .map(|t| {
            (
                t,
                format!("~/.aws/sso/cache/{file} sessionExpiry (SSO session end, refreshToken)"),
            )
        })
        .or_else(|| {
            export().ok().flatten().filter(|t| *t > token).map(|t| {
                (
                    t,
                    "aws configure export-credentials Expiration after a refresh (refreshToken)"
                        .to_string(),
                )
            })
        });
    match session {
        None => at_token,
        Some((t, source)) if t <= registration => (t, source),
        Some(_) => (
            registration,
            format!(
                "~/.aws/sso/cache/{file} registrationExpiresAt (client registration, refreshToken)"
            ),
        ),
    }
}

pub fn export_expiry(export_json: &str) -> Result<Option<DateTime<Utc>>, String> {
    let v: Value = serde_json::from_str(export_json).map_err(|e| format!("not JSON: {e}"))?;
    match v.get("Expiration").and_then(Value::as_str) {
        None => Ok(None),
        Some(t) => DateTime::parse_from_rfc3339(t)
            .map(|t| Some(t.with_timezone(&Utc)))
            .map_err(|e| format!("Expiration `{t}`: {e}")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KubeAuth {
    Unknown { reason: String },
    NoExec,
    OtherExec { command: String },
    Aws { profile: Option<String> },
}

#[must_use]
pub fn kube_auth(kubeconfigs: &[Value], context: &str) -> KubeAuth {
    let find = |list: &str, name: &str| {
        kubeconfigs.iter().find_map(|k| {
            k.get(list)
                .and_then(Value::as_array)
                .and_then(|a| {
                    a.iter()
                        .find(|e| e.get("name").and_then(Value::as_str) == Some(name))
                })
                .cloned()
        })
    };
    let Some(ctx) = find("contexts", context) else {
        return KubeAuth::Unknown {
            reason: format!("context `{context}` is in no readable kubeconfig"),
        };
    };
    let Some(user) = ctx.pointer("/context/user").and_then(Value::as_str) else {
        return KubeAuth::Unknown {
            reason: format!("context `{context}` names no user"),
        };
    };
    let Some(u) = find("users", user) else {
        return KubeAuth::Unknown {
            reason: format!("user `{user}` of context `{context}` is in no readable kubeconfig"),
        };
    };
    let Some(exec) = u.pointer("/user/exec") else {
        return KubeAuth::NoExec;
    };
    let command = exec
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let args: Vec<&str> = exec
        .get("args")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let base = Path::new(&command)
        .file_name()
        .and_then(|b| b.to_str())
        .unwrap_or_default();
    let aws = base == "aws" || base.starts_with("aws-") || args.iter().any(|a| *a == "eks");
    if !aws {
        return KubeAuth::OtherExec { command };
    }
    for (i, a) in args.iter().enumerate() {
        if *a == "--profile" {
            return KubeAuth::Aws {
                profile: args.get(i + 1).map(ToString::to_string),
            };
        }
        if let Some(p) = a.strip_prefix("--profile=") {
            return KubeAuth::Aws {
                profile: Some(p.to_string()),
            };
        }
    }
    KubeAuth::Aws {
        profile: exec
            .get("env")
            .and_then(Value::as_array)
            .and_then(|env| {
                env.iter()
                    .find(|e| e.get("name").and_then(Value::as_str) == Some("AWS_PROFILE"))
            })
            .and_then(|e| e.get("value").and_then(Value::as_str))
            .map(str::to_string),
    }
}

pub struct Sources<'a> {
    pub aws_config: Option<&'a str>,
    pub sso_cache: &'a dyn Fn(&str) -> Option<String>,
    pub export: &'a dyn Fn(&str) -> Result<String, String>,
}

#[must_use]
pub fn expiry(profile: Option<&str>, src: &Sources<'_>) -> Expiry {
    let Some(profile) = profile else {
        return Expiry::Blind {
            profile: None,
            reason: "no AWS profile: the kubeconfig exec names none (--profile, AWS_PROFILE) and neither credential.profile nor AWS_PROFILE is set".into(),
        };
    };
    let blind = |reason: String| Expiry::Blind {
        profile: Some(profile.to_string()),
        reason,
    };
    let key = match src.aws_config.map(parse_ini) {
        Some(ini) => match sso_key(&ini, profile) {
            Ok(k) => k,
            Err(e) => return blind(e),
        },
        None => SsoKey::NotSso,
    };
    if let Some(file) = cache_file(&key) {
        let Some(text) = (src.sso_cache)(&file) else {
            return blind(format!(
                "the SSO token cache ~/.aws/sso/cache/{file} is unreadable or absent; run `aws sso login --profile {profile}`"
            ));
        };
        return match token_expiry(&text) {
            Ok(t) => {
                let export = || (src.export)(profile).and_then(|x| export_expiry(&x));
                let (at, source) = effective_expiry(&text, &file, t, &export);
                Expiry::At {
                    profile: profile.into(),
                    expires: micro(at),
                    source,
                }
            }
            Err(e) => blind(format!("~/.aws/sso/cache/{file}: {e}")),
        };
    }
    match (src.export)(profile).and_then(|t| export_expiry(&t)) {
        Ok(Some(t)) => Expiry::At {
            profile: profile.into(),
            expires: micro(t),
            source: format!("aws configure export-credentials --profile {profile} Expiration"),
        },
        Ok(None) => Expiry::Never {
            profile: profile.into(),
            source: format!(
                "aws configure export-credentials --profile {profile} names no Expiration"
            ),
        },
        Err(e) => blind(format!(
            "aws configure export-credentials --profile {profile}: {e}"
        )),
    }
}

#[must_use]
pub fn judge(
    cfg: &CredentialPreflight,
    expiry: Expiry,
    planned_end: DateTime<Utc>,
    what: &str,
) -> Preflight {
    if !cfg.enabled {
        return Preflight::Off;
    }
    let margin = chrono::Duration::from_std(cfg.margin()).unwrap_or_default();
    match &expiry {
        Expiry::At {
            profile,
            expires,
            source,
        } => {
            let at = DateTime::parse_from_rfc3339(expires)
                .map(|t| t.with_timezone(&Utc))
                .unwrap_or(planned_end);
            if planned_end > at - margin {
                Preflight::Refused {
                    reason: format!(
                        "refused: {what} ends {} but AWS profile `{profile}` expires {expires} ({source}), less than the {} margin after; run `aws sso login --profile {profile}` and retry, or set credential.enabled false",
                        micro(planned_end),
                        cfg.margin
                    ),
                }
            } else {
                Preflight::Clear { expiry }
            }
        }
        Expiry::Never { .. } => Preflight::Clear { expiry },
        Expiry::Blind { profile, reason } => {
            let reason = format!(
                "{what}: the credential expiry of AWS profile {} is unreadable: {reason}",
                profile
                    .as_deref()
                    .map_or_else(|| "?".into(), |p| format!("`{p}`"))
            );
            match cfg.blind {
                OnBlind::Refuse => Preflight::Refused {
                    reason: format!("refused: {reason}; credential.blind warn runs anyway"),
                },
                OnBlind::Warn => Preflight::Warned { reason },
            }
        }
    }
}

#[must_use]
pub fn kubeconfig_paths(explicit: Option<&Path>) -> Vec<PathBuf> {
    if let Some(p) = explicit {
        return vec![p.to_path_buf()];
    }
    if let Some(k) = std::env::var_os("KUBECONFIG").filter(|k| !k.is_empty()) {
        return std::env::split_paths(&k).collect();
    }
    std::env::var_os("HOME")
        .map(|h| vec![PathBuf::from(h).join(".kube/config")])
        .unwrap_or_default()
}

#[must_use]
pub fn read_kubeconfigs(paths: &[PathBuf]) -> Vec<Value> {
    paths
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .filter_map(|t| serde_yaml_ng::from_str::<Value>(&t).ok())
        .collect()
}

fn aws_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".aws"))
}

#[must_use]
pub fn host_expiry(profile: Option<&str>) -> Expiry {
    let config_path = std::env::var_os("AWS_CONFIG_FILE")
        .map(PathBuf::from)
        .or_else(|| aws_home().map(|h| h.join("config")));
    let config = config_path.and_then(|p| std::fs::read_to_string(p).ok());
    let cache = |file: &str| {
        aws_home().and_then(|h| std::fs::read_to_string(h.join("sso/cache").join(file)).ok())
    };
    let export = |p: &str| {
        let out = std::process::Command::new("aws")
            .args([
                "configure",
                "export-credentials",
                "--profile",
                p,
                "--format",
                "process",
            ])
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("aws: {e}"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(format!(
                "exit {}: {}",
                out.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    };
    expiry(
        profile,
        &Sources {
            aws_config: config.as_deref(),
            sso_cache: &cache,
            export: &export,
        },
    )
}

#[must_use]
pub fn resolve(
    cfg: &CredentialPreflight,
    auth: &KubeAuth,
    env_profile: Option<String>,
    host: &dyn Fn(Option<&str>) -> Expiry,
) -> Expiry {
    if let Some(p) = &cfg.profile {
        return host(Some(p));
    }
    match auth {
        KubeAuth::Unknown { reason } => Expiry::Blind {
            profile: None,
            reason: reason.clone(),
        },
        KubeAuth::NoExec => Expiry::Never {
            profile: String::new(),
            source: "the kubeconfig user runs no exec credential plugin".into(),
        },
        KubeAuth::OtherExec { command } => Expiry::Never {
            profile: String::new(),
            source: format!("the kubeconfig exec `{command}` is not an AWS credential"),
        },
        KubeAuth::Aws { profile } => host(profile.clone().or(env_profile).as_deref()),
    }
}

#[must_use]
pub fn preflight(
    cfg: &CredentialPreflight,
    kubeconfig: Option<&Path>,
    context: &str,
    planned_end: DateTime<Utc>,
    what: &str,
) -> Preflight {
    if !cfg.enabled {
        return Preflight::Off;
    }
    let auth = kube_auth(&read_kubeconfigs(&kubeconfig_paths(kubeconfig)), context);
    let env_profile = std::env::var("AWS_PROFILE").ok().filter(|p| !p.is_empty());
    judge(
        cfg,
        resolve(cfg, &auth, env_profile, &host_expiry),
        planned_end,
        what,
    )
}
