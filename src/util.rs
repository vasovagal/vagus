use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::io::{self, Read as _};
use std::num::ParseIntError;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, NaiveDateTime, TimeZone};
use sha2::{Digest, Sha256};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum FingerprintError {
    #[error("resolving current executable for provenance")]
    Locate(#[source] io::Error),
    #[error("opening executable {} for provenance", path.display())]
    Open { path: PathBuf, source: io::Error },
    #[error("hashing executable {}", path.display())]
    Read { path: PathBuf, source: io::Error },
}

#[derive(Debug, Error)]
pub enum DurationError {
    #[error("empty duration ({DURATION_HELP})")]
    Empty,
    #[error("invalid duration {spec:?} ({DURATION_HELP})")]
    Invalid { spec: String },
    #[error("duration too large: {spec:?}")]
    AmountTooLarge { spec: String, source: ParseIntError },
    #[error("duration too large: {spec:?}")]
    TooLarge { spec: String },
}

pub fn ensure<E>(ok: bool, refusal: E) -> Result<(), E> {
    if ok { Ok(()) } else { Err(refusal) }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub fn corpus_fingerprint(files: &HashMap<String, (f64, String)>) -> String {
    let mut rows: Vec<(&String, &String)> =
        files.iter().map(|(path, (_, hash))| (path, hash)).collect();
    rows.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let mut bytes = Vec::new();
    for (path, hash) in rows {
        bytes.extend_from_slice(path.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(hash.as_bytes());
        bytes.push(b'\n');
    }
    sha256_hex(&bytes)
}

// Two unreleased builds can share a version and rank differently.
pub fn executable_fingerprint() -> Result<String, FingerprintError> {
    static HASH: OnceLock<String> = OnceLock::new();
    if let Some(hash) = HASH.get() {
        return Ok(hash.clone());
    }
    let path = std::env::current_exe().map_err(FingerprintError::Locate)?;
    let mut file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(source) => return Err(FingerprintError::Open { path, source }),
    };
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(source) => return Err(FingerprintError::Read { path, source }),
        }
    }
    let digest = hasher.finalize();
    Ok(HASH.get_or_init(|| hex(&digest)).clone())
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

const MINUTE_SECS: i64 = 60;
const HOUR_SECS: i64 = 60 * MINUTE_SECS;
const DAY_SECS: i64 = 24 * HOUR_SECS;
const WEEK_SECS: i64 = 7 * DAY_SECS;
const MONTH_SECS: i64 = 30 * DAY_SECS;
const YEAR_SECS: i64 = 365 * DAY_SECS;
const DURATION_HELP: &str =
    "use NUMBER plus s, min, h, d, w, m, or y (m=30 days, y=365 days), or a bare number of days";

// `m` is a 30-day month; minutes are `min`.
pub fn parse_duration(input: &str) -> Result<i64, DurationError> {
    let spec = input.trim();
    if spec.is_empty() {
        return Err(DurationError::Empty);
    }

    // Split on ASCII digits, so that a malformed operand can't be cut inside a character.
    let unit_start = spec
        .char_indices()
        .find_map(|(index, c)| (!c.is_ascii_digit()).then_some(index))
        .unwrap_or(spec.len());
    let (number, unit) = spec.split_at(unit_start);
    let invalid = || DurationError::Invalid {
        spec: spec.to_owned(),
    };
    if number.is_empty() {
        return Err(invalid());
    }
    let amount: i64 = number
        .parse()
        .map_err(|source| DurationError::AmountTooLarge {
            spec: spec.to_owned(),
            source,
        })?;
    let unit_secs = match unit.to_ascii_lowercase().as_str() {
        "" | "d" => DAY_SECS,
        "s" => 1,
        "min" => MINUTE_SECS,
        "h" => HOUR_SECS,
        "w" => WEEK_SECS,
        "m" => MONTH_SECS,
        "y" => YEAR_SECS,
        _ => return Err(invalid()),
    };
    amount
        .checked_mul(unit_secs)
        .ok_or_else(|| DurationError::TooLarge {
            spec: spec.to_owned(),
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SinceDuration {
    spec: String,
    seconds: i64,
}

impl SinceDuration {
    #[cfg(test)]
    fn seconds(&self) -> i64 {
        self.seconds
    }

    // Saturates: a huge duration means from the beginning.
    pub fn cutoff(&self) -> i64 {
        now_unix().saturating_sub(self.seconds)
    }

    #[cfg(test)]
    fn cutoff_from(&self, now: i64) -> i64 {
        now.saturating_sub(self.seconds)
    }
}

impl FromStr for SinceDuration {
    type Err = DurationError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let spec = input.trim();
        let seconds = parse_duration(spec)?;
        Ok(Self {
            spec: spec.to_owned(),
            seconds,
        })
    }
}

impl Display for SinceDuration {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.spec)
    }
}

// Falls back to the mtime, so that notes without frontmatter still filter by date.
pub fn note_created_at_secs(created: Option<&str>, mtime: f64) -> i64 {
    if let Some(raw) = created
        && let Ok(naive) = NaiveDateTime::parse_from_str(raw.trim(), "%Y-%m-%dT%H:%M")
        && let Some(datetime) = Local.from_local_datetime(&naive).single()
    {
        return datetime.timestamp();
    }
    mtime as i64
}

#[cfg(test)]
mod duration_tests {
    use super::*;

    #[test]
    fn shared_since_units_include_hours_days_months_and_years() {
        assert_eq!(parse_duration("10h").unwrap(), 10 * HOUR_SECS);
        assert_eq!(parse_duration("5d").unwrap(), 5 * DAY_SECS);
        assert_eq!(parse_duration("3m").unwrap(), 3 * MONTH_SECS);
        assert_eq!(parse_duration("1y").unwrap(), YEAR_SECS);

        assert_eq!(parse_duration("90s").unwrap(), 90);
        assert_eq!(parse_duration("30min").unwrap(), 30 * MINUTE_SECS);
        assert_eq!(parse_duration("2w").unwrap(), 2 * WEEK_SECS);
        assert_eq!(parse_duration("7").unwrap(), 7 * DAY_SECS);
        assert_eq!(parse_duration("3D").unwrap(), 3 * DAY_SECS);
        assert_eq!(parse_duration("  5H ").unwrap(), 5 * HOUR_SECS);
    }

    #[test]
    fn shared_since_parser_rejects_malformed_and_overflowing_operands() {
        for invalid in [
            "",
            "abc",
            "10x",
            "1.5d",
            "10 d",
            "-3d",
            "m",
            "10é",
            "999999999999999999999999999999999999999y",
        ] {
            assert!(
                invalid.parse::<SinceDuration>().is_err(),
                "accepted {invalid:?}"
            );
        }
    }

    #[test]
    fn validated_since_duration_preserves_operand_and_saturates_cutoff() {
        let duration: SinceDuration = " 3m ".parse().unwrap();
        assert_eq!(duration.to_string(), "3m");
        assert_eq!(duration.seconds(), 90 * DAY_SECS);
        assert_eq!(duration.cutoff_from(100), -7_775_900);
        assert_eq!(duration.cutoff_from(i64::MIN), i64::MIN);
    }
}

// The id is a SHA-256, so its first 16 digits are uniform, and a deletion can derive the key from
// an id it already holds.
pub fn key_for(chunk_id: &str) -> u64 {
    debug_assert!(
        chunk_id.len() >= 16,
        "chunk id should be >=16 hex chars (sha256), got {chunk_id:?}"
    );
    let prefix = chunk_id.get(..16).unwrap_or(chunk_id);
    u64::from_str_radix(prefix, 16).unwrap_or(0)
}

#[cfg(test)]
pub mod testdir {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "vagus-test-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.0) {
                eprintln!("removing {}: {error}", self.0.display());
            }
        }
    }
}
