pub mod codec;
#[cfg(test)]
mod doubling;
pub mod footprint;
pub mod open_files;
pub mod output;
pub mod permissions;
pub mod provider;
pub mod rules;
pub mod sandbox;
pub mod sse;
pub mod store;
pub mod tools;
pub mod translate;

/// `ms` since the epoch as UTC `YYYY-MM-DDTHH:MM:SSZ`.
pub fn utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

pub type Result<T> = std::result::Result<T, Error>;

/// A stable machine code plus optional human detail. Codes never contain
/// URLs, credentials, or prompt text; detail may carry a provider message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub code: String,
    pub detail: Option<String>,
    /// Facts a program acts on, sent beside `detail` in a response, so a
    /// client need not parse the detail or ask again.
    pub facts: Option<Box<serde_json::Map<String, serde_json::Value>>>,
}
impl Error {
    pub fn new(code: &str) -> Self {
        Self {
            code: code.into(),
            detail: None,
            facts: None,
        }
    }
    pub fn with(code: &str, detail: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            detail: Some(detail.into()),
            facts: None,
        }
    }
    /// This error with `facts`, an object whose fields join the response.
    pub fn facts(mut self, facts: serde_json::Value) -> Self {
        if let serde_json::Value::Object(facts) = facts {
            self.facts = Some(Box::new(facts));
        }
        self
    }
    /// The error an object reports, as a refusal or an outcome flattens it:
    /// `error` and `detail`, with every other field but `id` as a fact.
    pub fn reported(value: &serde_json::Value) -> Option<Self> {
        let code = value.get("error")?.as_str()?;
        let mut facts = value.as_object()?.clone();
        let detail = facts
            .remove("detail")
            .and_then(|d| d.as_str().map(str::to_owned));
        for key in ["id", "error"] {
            facts.remove(key);
        }
        Some(Self {
            code: code.into(),
            detail,
            facts: (!facts.is_empty()).then(|| Box::new(facts)),
        })
    }
}
impl From<agent_client::Error> for Error {
    fn from(error: agent_client::Error) -> Self {
        Self {
            code: error.code,
            detail: error.detail,
            facts: error.facts,
        }
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.detail {
            Some(detail) => write!(f, "{}: {detail}", self.code),
            None => f.write_str(&self.code),
        }
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    /// With the system's own words, which say what failed ("No such file
    /// or directory"); a bare code leaves a person nothing to go on.
    fn from(error: std::io::Error) -> Self {
        Self::with("io_error", error.to_string())
    }
}
impl From<serde_json::Error> for Error {
    /// With serde's own words, which say where and what broke; they can
    /// quote a value, so they are cut short.
    fn from(error: serde_json::Error) -> Self {
        const SAID: usize = 300;
        let said = error.to_string();
        let cut = said.floor_char_boundary(SAID);
        match said.len() > SAID {
            true => Self::with("invalid_json", format!("{}…", &said[..cut])),
            false => Self::with("invalid_json", said),
        }
    }
}
pub fn fail<T>(code: &str) -> Result<T> {
    Err(Error::new(code))
}
pub fn fail_with<T>(code: &str, detail: impl Into<String>) -> Result<T> {
    Err(Error::with(code, detail))
}

// The tests' own home: the sandbox keeps its lock files under `~/.agent`.
#[cfg(test)]
agent_client::test_home!();
