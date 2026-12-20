use chrono::{DateTime, Duration, Utc};
use ensaio::visita::config::{CredentialPreflight, OnBlind};
use ensaio::visita::credential::{
    self, Expiry, KubeAuth, Preflight, Sources, SsoKey, cache_file, kube_auth, sso_key,
};
use serde_json::json;

const AWS_CONFIG: &str = r"
[profile lab-admin]
sso_session = lab-sso
sso_role_name = Admin

[profile lab-role]
role_arn = arn:aws:iam::lab:role/lab
source_profile = lab-admin

[profile legacy]
sso_start_url = https://lab.example/start
sso_region = us-east-1

[profile static]
region = us-east-1

[sso-session lab-sso]
sso_start_url = https://lab.example/session
sso_region = us-east-2
";

const SESSION_FILE: &str = "3d30ef91eb03d0fad9de17775b17e468098fba17.json";
const LEGACY_FILE: &str = "c11ef17b758808e103c6e1d17544b6c82f81d5ef.json";

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn token(expires: &str) -> String {
    json!({"startUrl": "https://lab.example/session", "accessToken": "x", "expiresAt": expires})
        .to_string()
}

fn sources_with<'a>(
    cache: &'a dyn Fn(&str) -> Option<String>,
    export: &'a dyn Fn(&str) -> Result<String, String>,
) -> Sources<'a> {
    Sources {
        aws_config: Some(AWS_CONFIG),
        sso_cache: cache,
        export,
    }
}

fn no_export(_: &str) -> Result<String, String> {
    Err("not called".into())
}

#[test]
fn the_sso_cache_file_is_the_sha1_of_the_session_name_or_the_legacy_start_url() {
    let ini = credential::parse_ini(AWS_CONFIG);
    let session = sso_key(&ini, "lab-admin").unwrap();
    assert_eq!(
        session,
        SsoKey::Session {
            name: "lab-sso".into(),
            start_url: "https://lab.example/session".into()
        }
    );
    assert_eq!(cache_file(&session).unwrap(), SESSION_FILE);
    let legacy = sso_key(&ini, "legacy").unwrap();
    assert_eq!(cache_file(&legacy).unwrap(), LEGACY_FILE);
    assert_eq!(sso_key(&ini, "static").unwrap(), SsoKey::NotSso);
    assert_eq!(cache_file(&SsoKey::NotSso), None);
}

#[test]
fn a_role_profile_reads_the_sso_session_of_its_source_profile() {
    let ini = credential::parse_ini(AWS_CONFIG);
    assert!(matches!(
        sso_key(&ini, "lab-role").unwrap(),
        SsoKey::Session { name, .. } if name == "lab-sso"
    ));
}

#[test]
fn the_expiry_is_read_from_the_session_token_cache() {
    let cache = |f: &str| (f == SESSION_FILE).then(|| token("2026-12-20T03:00:00Z"));
    let e = credential::expiry(Some("lab-role"), &sources_with(&cache, &no_export));
    match e {
        Expiry::At {
            profile,
            expires,
            source,
        } => {
            assert_eq!(profile, "lab-role");
            assert_eq!(at(&expires), at("2026-12-20T03:00:00Z"));
            assert!(source.contains(SESSION_FILE), "{source}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_run_ending_after_the_expiry_minus_the_margin_is_refused_naming_profile_and_expiry() {
    let cache = |f: &str| (f == SESSION_FILE).then(|| token("2026-12-20T03:00:00Z"));
    let e = credential::expiry(Some("lab-admin"), &sources_with(&cache, &no_export));
    let cfg = CredentialPreflight::default();
    let p = credential::judge(&cfg, e, at("2026-12-20T02:50:00Z"), "the run");
    let reason = p.refusal().expect("refused").to_string();
    assert!(reason.contains("`lab-admin`"), "{reason}");
    assert!(reason.contains("2026-12-20T03:00:00"), "{reason}");
    assert!(reason.contains("15m"), "{reason}");
}

#[test]
fn a_run_ending_before_the_expiry_minus_the_margin_is_clear() {
    let cache = |f: &str| (f == SESSION_FILE).then(|| token("2026-12-20T03:00:00Z"));
    let e = credential::expiry(Some("lab-admin"), &sources_with(&cache, &no_export));
    let p = credential::judge(
        &CredentialPreflight::default(),
        e,
        at("2026-12-20T02:44:00Z"),
        "the run",
    );
    assert!(matches!(p, Preflight::Clear { .. }), "{p:?}");
}

#[test]
fn the_margin_is_typed_and_moves_the_line() {
    let cache = |f: &str| (f == SESSION_FILE).then(|| token("2026-12-20T03:00:00Z"));
    let cfg = CredentialPreflight {
        margin: "1h".into(),
        ..CredentialPreflight::default()
    };
    let e = credential::expiry(Some("lab-admin"), &sources_with(&cache, &no_export));
    assert!(
        credential::judge(&cfg, e, at("2026-12-20T02:30:00Z"), "the run")
            .refusal()
            .is_some()
    );
}

#[test]
fn an_unreadable_cache_is_blind_and_blind_refuses_by_default() {
    let cache = |_: &str| None;
    let e = credential::expiry(Some("lab-admin"), &sources_with(&cache, &no_export));
    assert!(matches!(e, Expiry::Blind { .. }), "{e:?}");
    let p = credential::judge(&CredentialPreflight::default(), e, Utc::now(), "the run");
    let reason = p.refusal().expect("blind refuses").to_string();
    assert!(reason.contains("unreadable"), "{reason}");
    assert!(
        reason.contains("aws sso login --profile lab-admin"),
        "{reason}"
    );
}

#[test]
fn blind_warns_instead_when_configured() {
    let cache = |_: &str| None;
    let e = credential::expiry(Some("lab-admin"), &sources_with(&cache, &no_export));
    let cfg = CredentialPreflight {
        blind: OnBlind::Warn,
        ..CredentialPreflight::default()
    };
    assert!(matches!(
        credential::judge(&cfg, e, Utc::now(), "the run"),
        Preflight::Warned { .. }
    ));
}

#[test]
fn a_non_sso_profile_reads_export_credentials_expiration() {
    let cache = |_: &str| None;
    let export = |p: &str| {
        assert_eq!(p, "static");
        Ok(
            json!({"Version": 1, "AccessKeyId": "x", "Expiration": "2026-12-20T05:00:00Z"})
                .to_string(),
        )
    };
    let e = credential::expiry(Some("static"), &sources_with(&cache, &export));
    assert!(
        matches!(&e, Expiry::At { expires, .. } if at(expires) == at("2026-12-20T05:00:00Z")),
        "{e:?}"
    );
    let never = |_: &str| Ok(json!({"Version": 1, "AccessKeyId": "x"}).to_string());
    assert!(matches!(
        credential::expiry(Some("static"), &sources_with(&cache, &never)),
        Expiry::Never { .. }
    ));
    let failed = |_: &str| Err("exit 255: expired".to_string());
    assert!(matches!(
        credential::expiry(Some("static"), &sources_with(&cache, &failed)),
        Expiry::Blind { .. }
    ));
}

#[test]
fn disabled_is_off_whatever_the_expiry() {
    let cfg = CredentialPreflight {
        enabled: false,
        ..CredentialPreflight::default()
    };
    let e = Expiry::Blind {
        profile: None,
        reason: "x".into(),
    };
    assert_eq!(
        credential::judge(&cfg, e, Utc::now(), "the run"),
        Preflight::Off
    );
}

fn kubeconfig(user: serde_json::Value) -> serde_json::Value {
    json!({
        "contexts": [{"name": "lab", "context": {"cluster": "c", "user": "u"}}],
        "users": [{"name": "u", "user": user}],
    })
}

#[test]
fn the_profile_is_the_one_the_kubeconfig_exec_uses() {
    let by_arg = kubeconfig(json!({"exec": {"command": "aws",
        "args": ["--region", "us-east-1", "eks", "get-token", "--cluster-name", "lab", "--profile", "lab-admin"]}}));
    assert_eq!(
        kube_auth(&[by_arg], "lab"),
        KubeAuth::Aws {
            profile: Some("lab-admin".into())
        }
    );
    let by_env = kubeconfig(json!({"exec": {"command": "/nix/store/x/bin/aws",
        "args": ["eks", "get-token", "--cluster-name", "lab"],
        "env": [{"name": "AWS_PROFILE", "value": "lab-role"}]}}));
    assert_eq!(
        kube_auth(&[by_env], "lab"),
        KubeAuth::Aws {
            profile: Some("lab-role".into())
        }
    );
    assert_eq!(
        kube_auth(&[kubeconfig(json!({"token": "t"}))], "lab"),
        KubeAuth::NoExec
    );
    assert!(matches!(
        kube_auth(
            &[kubeconfig(
                json!({"exec": {"command": "kubelogin", "args": ["get-token"]}})
            )],
            "lab"
        ),
        KubeAuth::OtherExec { .. }
    ));
    assert!(matches!(
        kube_auth(&[kubeconfig(json!({"token": "t"}))], "other"),
        KubeAuth::Unknown { .. }
    ));
}

#[test]
fn a_kubeconfig_without_an_aws_exec_is_clear_and_an_unknown_context_is_blind() {
    let host = |_: Option<&str>| -> Expiry { panic!("no AWS credential to read") };
    let cfg = CredentialPreflight::default();
    let end = Utc::now() + Duration::hours(10);
    let clear = credential::resolve(&cfg, &KubeAuth::NoExec, None, &host);
    assert!(matches!(
        credential::judge(&cfg, clear, end, "the run"),
        Preflight::Clear { .. }
    ));
    let unknown = credential::resolve(
        &cfg,
        &KubeAuth::Unknown {
            reason: "context `x` is in no readable kubeconfig".into(),
        },
        None,
        &host,
    );
    assert!(
        credential::judge(&cfg, unknown, end, "the run")
            .refusal()
            .is_some()
    );
}

#[test]
fn an_aws_exec_without_a_profile_falls_back_to_aws_profile_then_blind() {
    let cfg = CredentialPreflight::default();
    let seen = std::cell::RefCell::new(Vec::new());
    let host = |p: Option<&str>| {
        seen.borrow_mut().push(p.map(str::to_string));
        Expiry::Never {
            profile: p.unwrap_or_default().into(),
            source: "test".into(),
        }
    };
    let _ = credential::resolve(
        &cfg,
        &KubeAuth::Aws { profile: None },
        Some("from-env".into()),
        &host,
    );
    let _ = credential::resolve(&cfg, &KubeAuth::Aws { profile: None }, None, &host);
    assert_eq!(*seen.borrow(), vec![Some("from-env".into()), None]);
    let blind = credential::expiry(
        None,
        &Sources {
            aws_config: Some(AWS_CONFIG),
            sso_cache: &|_| None,
            export: &no_export,
        },
    );
    assert!(matches!(blind, Expiry::Blind { profile: None, .. }));
}

fn refreshable(expires: &str, registration: &str, session: Option<&str>) -> String {
    let mut v = json!({"startUrl": "https://lab.example/session", "accessToken": "x",
        "expiresAt": expires, "refreshToken": "r", "clientId": "c", "clientSecret": "s",
        "registrationExpiresAt": registration});
    if let Some(s) = session {
        v["sessionExpiry"] = json!(s);
    }
    v.to_string()
}

#[test]
fn a_refreshable_token_is_judged_by_the_sso_session_end_not_the_access_token() {
    let cache = |f: &str| {
        (f == SESSION_FILE).then(|| {
            refreshable(
                "2026-12-20T03:00:00Z",
                "2027-03-01T00:00:00Z",
                Some("2026-12-20T10:00:00Z"),
            )
        })
    };
    let e = credential::expiry(Some("lab-admin"), &sources_with(&cache, &no_export));
    match &e {
        Expiry::At {
            expires, source, ..
        } => {
            assert_eq!(at(expires), at("2026-12-20T10:00:00Z"));
            assert!(source.contains("sessionExpiry"), "{source}");
        }
        other => panic!("{other:?}"),
    }
    let hold = credential::judge(
        &CredentialPreflight::default(),
        e.clone(),
        at("2026-12-20T04:30:00Z"),
        "the run",
    );
    assert!(matches!(hold, Preflight::Clear { .. }), "{hold:?}");
    let past = credential::judge(
        &CredentialPreflight::default(),
        e,
        at("2026-12-20T09:50:00Z"),
        "the run",
    );
    assert!(past.refusal().unwrap().contains("sessionExpiry"));
}

#[test]
fn a_refreshable_token_with_no_session_end_reads_the_export_after_a_refresh() {
    let cache = |f: &str| {
        (f == SESSION_FILE)
            .then(|| refreshable("2026-12-20T03:00:00Z", "2027-03-01T00:00:00Z", None))
    };
    let export = |_: &str| Ok(json!({"Expiration": "2026-12-20T08:00:00Z"}).to_string());
    let e = credential::expiry(Some("lab-admin"), &sources_with(&cache, &export));
    match e {
        Expiry::At {
            expires, source, ..
        } => {
            assert_eq!(at(&expires), at("2026-12-20T08:00:00Z"));
            assert!(source.contains("export-credentials"), "{source}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_token_with_no_refresh_or_a_registration_ending_first_keeps_the_short_expiry() {
    let plain = |f: &str| (f == SESSION_FILE).then(|| token("2026-12-20T03:00:00Z"));
    let export = |_: &str| Ok(json!({"Expiration": "2026-12-20T08:00:00Z"}).to_string());
    match credential::expiry(Some("lab-admin"), &sources_with(&plain, &export)) {
        Expiry::At {
            expires, source, ..
        } => {
            assert_eq!(at(&expires), at("2026-12-20T03:00:00Z"));
            assert!(source.contains("access token"), "{source}");
        }
        other => panic!("{other:?}"),
    }
    let short_reg = |f: &str| {
        (f == SESSION_FILE).then(|| {
            refreshable(
                "2026-12-20T03:00:00Z",
                "2026-12-20T04:00:00Z",
                Some("2026-12-20T10:00:00Z"),
            )
        })
    };
    let e = credential::expiry(Some("lab-admin"), &sources_with(&short_reg, &no_export));
    match &e {
        Expiry::At {
            expires, source, ..
        } => {
            assert_eq!(at(expires), at("2026-12-20T04:00:00Z"));
            assert!(source.contains("registrationExpiresAt"), "{source}");
        }
        other => panic!("{other:?}"),
    }
    assert!(
        credential::judge(
            &CredentialPreflight::default(),
            e,
            at("2026-12-20T05:30:00Z"),
            "the run"
        )
        .refusal()
        .is_some()
    );
}
