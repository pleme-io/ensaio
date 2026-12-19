use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StopWindow {
    pub name: String,
    pub cron: String,
    pub duration: String,
    #[serde(default = "on")]
    pub enabled: bool,
}

fn on() -> bool {
    true
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Crossing {
    pub window: String,
    pub cron: String,
    pub starts: String,
    pub ends: String,
    pub hold_from: String,
    pub hold_until: String,
}

impl std::fmt::Display for Crossing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "refused: the hold {} .. {} crosses stop window `{}` ({}) from {} to {}; end the hold before it or start after it",
            self.hold_from, self.hold_until, self.window, self.cron, self.starts, self.ends
        )
    }
}

pub fn schedule(expr: &str) -> Result<cron::Schedule, String> {
    let body = expr
        .trim()
        .strip_prefix("cron(")
        .and_then(|e| e.strip_suffix(')'))
        .map_or_else(|| expr.trim().to_string(), str::to_string);
    let fields: Vec<&str> = body.split_whitespace().collect();
    let six_or_seven = match fields.len() {
        5 | 6 => format!("0 {}", fields.join(" ")),
        7 => fields.join(" "),
        n => {
            return Err(format!(
                "cron `{expr}`: {n} fields, want 5 (unix), 6 (cron(...)) or 7"
            ));
        }
    };
    cron::Schedule::from_str(&six_or_seven).map_err(|e| format!("cron `{expr}`: {e}"))
}

impl StopWindow {
    pub fn check(&self) -> Result<(), String> {
        if self.name.is_empty() {
            return Err(format!("stop window `{}`: no name", self.cron));
        }
        schedule(&self.cron).map_err(|e| format!("stop window `{}`: {e}", self.name))?;
        self.length()
            .map(|_| ())
            .map_err(|e| format!("stop window `{}`: {e}", self.name))
    }

    fn length(&self) -> Result<chrono::Duration, String> {
        let d = humantime::parse_duration(&self.duration)
            .map_err(|e| format!("duration `{}`: {e}", self.duration))?;
        chrono::Duration::from_std(d).map_err(|e| e.to_string())
    }

    pub fn first_crossing(
        &self,
        from: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Option<Crossing>, String> {
        if !self.enabled || until <= from {
            return Ok(None);
        }
        let sched = schedule(&self.cron)?;
        let len = self.length()?;
        let start = sched
            .after(&(from - len))
            .take_while(|t| *t < until)
            .find(|t| *t + len > from);
        Ok(start.map(|t| Crossing {
            window: self.name.clone(),
            cron: self.cron.clone(),
            starts: super::lease::micro(t),
            ends: super::lease::micro(t + len),
            hold_from: super::lease::micro(from),
            hold_until: super::lease::micro(until),
        }))
    }
}

pub fn crossing(
    windows: &[StopWindow],
    from: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<Option<Crossing>, String> {
    let mut first: Option<(DateTime<Utc>, Crossing)> = None;
    for w in windows {
        if let Some(c) = w.first_crossing(from, until)? {
            let at = DateTime::parse_from_rfc3339(&c.starts)
                .map_err(|e| e.to_string())?
                .with_timezone(&Utc);
            if first.as_ref().is_none_or(|(t, _)| at < *t) {
                first = Some((at, c));
            }
        }
    }
    Ok(first.map(|(_, c)| c))
}
