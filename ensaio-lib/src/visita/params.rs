use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tatara_lisp::{Atom, Sexp, TataraDomain};

use super::spec::VisitaSpec;

pub const PARAMS: &str = "params";
pub const REFERENCE: &str = "param";
pub const BOUND: &str = "bound";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Param {
    pub name: String,
    pub default: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Layer {
    Default,
    Config,
    Flag,
}

impl Layer {
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Default => "spec default",
            Self::Config => "visita config",
            Self::Flag => "--param",
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Bound {
    pub value: String,
    pub from: Layer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamError {
    Read(String),
    NoForm,
    Authored(String),
    Malformed(String),
    Duplicate(String),
    Unknown {
        name: String,
        from: Layer,
        declared: Vec<String>,
    },
    Undeclared {
        name: String,
        declared: Vec<String>,
    },
    BadFlag(String),
    Compile(String),
}

impl std::fmt::Display for ParamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let list = |d: &[String]| {
            if d.is_empty() {
                "none".to_string()
            } else {
                d.join(", ")
            }
        };
        match self {
            Self::Read(e) | Self::Compile(e) => f.write_str(e),
            Self::NoForm => f.write_str("no `(defvisita ...)` form found in source"),
            Self::Authored(k) => write!(
                f,
                ":{k} is written by the loader from :params and the overrides; a spec does not author it"
            ),
            Self::Malformed(why) => write!(f, ":params: {why}"),
            Self::Duplicate(n) => write!(f, ":params: `{n}` is declared twice"),
            Self::Unknown {
                name,
                from,
                declared,
            } => write!(
                f,
                "param `{name}` (from {}) is not declared in :params; declared: {}",
                from.word(),
                list(declared)
            ),
            Self::Undeclared { name, declared } => write!(
                f,
                "(:param {name}) names no declared param; declared: {}",
                list(declared)
            ),
            Self::BadFlag(v) => write!(f, "--param `{v}`: want NAME=VALUE"),
        }
    }
}

impl std::error::Error for ParamError {}

pub fn flag_map(flags: &[String]) -> Result<BTreeMap<String, String>, ParamError> {
    flags
        .iter()
        .map(|kv| {
            kv.split_once('=')
                .filter(|(k, _)| !k.trim().is_empty())
                .map(|(k, v)| (k.trim().to_string(), v.to_string()))
                .ok_or_else(|| ParamError::BadFlag(kv.clone()))
        })
        .collect()
}

fn scalar(s: &Sexp) -> Option<String> {
    match s {
        Sexp::Atom(Atom::Str(v) | Atom::Symbol(v)) => Some(v.clone()),
        Sexp::Atom(Atom::Int(i)) => Some(i.to_string()),
        Sexp::Atom(Atom::Float(x)) => Some(x.to_string()),
        Sexp::Atom(Atom::Bool(b)) => Some(b.to_string()),
        _ => None,
    }
}

fn declared(value: &Sexp) -> Result<Vec<Param>, ParamError> {
    let entries = match value {
        Sexp::Nil => return Ok(Vec::new()),
        Sexp::List(l) => l,
        _ => {
            return Err(ParamError::Malformed(
                "want a list of (:name N :default V)".into(),
            ));
        }
    };
    let mut out: Vec<Param> = Vec::new();
    for e in entries {
        let kv = e
            .as_list()
            .ok_or_else(|| ParamError::Malformed("each param is (:name N :default V)".into()))?;
        let (mut name, mut default) = (None, None);
        for pair in kv.chunks(2) {
            let [k, v] = pair else {
                return Err(ParamError::Malformed("an odd keyword list".into()));
            };
            match k.as_keyword() {
                Some("name") => name = scalar(v),
                Some("default") => default = scalar(v),
                Some(other) => {
                    return Err(ParamError::Malformed(format!(
                        "unknown key :{other}; a param has :name and :default"
                    )));
                }
                None => return Err(ParamError::Malformed("want :name and :default".into())),
            }
        }
        let (Some(name), Some(default)) = (name, default) else {
            return Err(ParamError::Malformed(
                "each param needs :name and a scalar :default".into(),
            ));
        };
        if out.iter().any(|p| p.name == name) {
            return Err(ParamError::Duplicate(name));
        }
        out.push(Param { name, default });
    }
    Ok(out)
}

pub fn bind(
    params: &[Param],
    config: &BTreeMap<String, String>,
    flags: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, Bound>, ParamError> {
    let names: Vec<String> = params.iter().map(|p| p.name.clone()).collect();
    for (layer, m) in [(Layer::Config, config), (Layer::Flag, flags)] {
        if let Some(n) = m.keys().find(|k| !names.contains(k)) {
            return Err(ParamError::Unknown {
                name: n.clone(),
                from: layer,
                declared: names,
            });
        }
    }
    Ok(params
        .iter()
        .map(|p| {
            let b = flags
                .get(&p.name)
                .map(|v| Bound {
                    value: v.clone(),
                    from: Layer::Flag,
                })
                .or_else(|| {
                    config.get(&p.name).map(|v| Bound {
                        value: v.clone(),
                        from: Layer::Config,
                    })
                })
                .unwrap_or_else(|| Bound {
                    value: p.default.clone(),
                    from: Layer::Default,
                });
            (p.name.clone(), b)
        })
        .collect())
}

fn substitute(s: &Sexp, bound: &BTreeMap<String, Bound>) -> Result<Sexp, ParamError> {
    let Sexp::List(items) = s else {
        return Ok(s.clone());
    };
    if items.first().and_then(Sexp::as_keyword) == Some(REFERENCE) {
        let name = match items.as_slice() {
            [_, n] => scalar(n),
            _ => None,
        }
        .ok_or_else(|| ParamError::Malformed("a reference is (:param NAME)".into()))?;
        return bound
            .get(&name)
            .map(|b| Sexp::string(b.value.clone()))
            .ok_or_else(|| ParamError::Undeclared {
                name,
                declared: bound.keys().cloned().collect(),
            });
    }
    items
        .iter()
        .map(|i| substitute(i, bound))
        .collect::<Result<Vec<_>, _>>()
        .map(Sexp::List)
}

fn canonical(params: &[Param]) -> Sexp {
    Sexp::List(
        params
            .iter()
            .map(|p| {
                Sexp::List(vec![
                    Sexp::keyword("name"),
                    Sexp::string(p.name.clone()),
                    Sexp::keyword("default"),
                    Sexp::string(p.default.clone()),
                ])
            })
            .collect(),
    )
}

pub fn load(
    src: &str,
    config: &BTreeMap<String, String>,
    flags: &BTreeMap<String, String>,
) -> Result<VisitaSpec, ParamError> {
    let forms = tatara_lisp::read(src).map_err(|e| ParamError::Read(e.to_string()))?;
    let expanded = tatara_lisp::Expander::new()
        .expand_program(forms)
        .map_err(|e| ParamError::Read(e.to_string()))?;
    let form = expanded
        .iter()
        .rev()
        .filter_map(Sexp::as_list)
        .find(|l| l.first().and_then(Sexp::as_symbol) == Some(VisitaSpec::KEYWORD))
        .ok_or(ParamError::NoForm)?;
    let args = &form[1..];
    let mut params = Vec::new();
    for pair in args.chunks(2) {
        match pair.first().and_then(Sexp::as_keyword) {
            Some(PARAMS) => params = declared(pair.get(1).unwrap_or(&Sexp::Nil))?,
            Some(BOUND) => return Err(ParamError::Authored(BOUND.into())),
            _ => {}
        }
    }
    let bound = bind(&params, config, flags)?;
    let mut out = Vec::with_capacity(args.len());
    for pair in args.chunks(2) {
        let key = pair[0].clone();
        let is_params = key.as_keyword() == Some(PARAMS);
        out.push(key);
        if let Some(v) = pair.get(1) {
            out.push(if is_params {
                canonical(&params)
            } else {
                substitute(v, &bound)?
            });
        }
    }
    let mut spec =
        VisitaSpec::compile_from_args(&out).map_err(|e| ParamError::Compile(e.to_string()))?;
    spec.bound = bound;
    Ok(spec)
}

#[must_use]
pub fn in_force(bound: &BTreeMap<String, Bound>) -> BTreeMap<String, String> {
    bound
        .iter()
        .map(|(k, b)| (k.clone(), b.value.clone()))
        .collect()
}
