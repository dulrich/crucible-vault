//! The vault sync's state file (plan multi-host-replica WP-4): `key=value` lines the sync script
//! rewrites in the state directory on every tick, read for `cv status`.

use std::collections::BTreeMap;
use std::path::Path;

use cv_protocol::{SyncResult, SyncStatus};

/// The file's name in [`crate::config::Config::state_dir`].
pub const FILE: &str = "vault-sync";

/// The status of the state file at `path`; `None` when there is none. A file that cannot be read
/// or parsed is [`SyncStatus::Unreadable`], never a guess.
#[must_use]
pub fn read(path: &Path) -> Option<SyncStatus> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            return Some(SyncStatus::Unreadable {
                reason: e.to_string(),
            });
        }
    };
    Some(parse(&text).unwrap_or_else(|reason| SyncStatus::Unreadable { reason }))
}

/// Parses the file's text. `result`, `last_run`, `last_success` (empty: never) and `copies` are
/// required; other keys are ignored.
pub fn parse(text: &str) -> Result<SyncStatus, String> {
    let mut keys = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("line {} is not key=value", i + 1));
        };
        if keys.insert(k, v).is_some() {
            return Err(format!("line {} repeats a key", i + 1));
        }
    }
    let get = |k: &str| {
        keys.get(k)
            .copied()
            .ok_or_else(|| format!("{k} is missing"))
    };
    let number = |k: &str, v: &str| {
        // `u64::from_str` accepts a leading `+`.
        v.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| v.parse::<u64>().ok())
            .flatten()
            .ok_or_else(|| format!("{k} is not a number: {v:?}"))
    };
    let result = match get("result")? {
        "ok" => SyncResult::Ok,
        "waiting" => SyncResult::Waiting,
        "busy" => SyncResult::Busy,
        "later" => SyncResult::Later,
        "unreachable" => SyncResult::Unreachable,
        "failed" => SyncResult::Failed,
        v => return Err(format!("unknown result {v:?}")),
    };
    let last_success = match get("last_success")? {
        "" => None,
        v => Some(number("last_success", v)?),
    };
    Ok(SyncStatus::Read {
        result,
        last_run: number("last_run", get("last_run")?)?,
        last_success,
        copies: number("copies", get("copies")?)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE_TEXT: &str =
        "role=replica\nresult=ok\nlast_run=1766430000\nlast_success=1766430000\ncopies=2\n";

    #[test]
    fn the_scripts_file_parses_and_unknown_keys_are_ignored() {
        let want = SyncStatus::Read {
            result: SyncResult::Ok,
            last_run: 1_766_430_000,
            last_success: Some(1_766_430_000),
            copies: 2,
        };
        assert_eq!(parse(FILE_TEXT).unwrap(), want);
        assert_eq!(parse(&format!("{FILE_TEXT}later_key=x\n")).unwrap(), want);
        let never = FILE_TEXT.replace("last_success=1766430000", "last_success=");
        assert!(matches!(
            parse(&never).unwrap(),
            SyncStatus::Read {
                last_success: None,
                ..
            }
        ));
    }

    #[test]
    fn a_damaged_file_is_an_error() {
        for (from, to) in [
            ("result=ok", "result=fine"),
            ("result=ok", "result"),
            ("result=ok\n", ""),
            ("last_success=1766430000\n", ""),
            ("last_run=1766430000", "last_run="),
            ("last_run=1766430000", "last_run=+1"),
            ("copies=2", "copies=-1"),
            ("copies=2", "copies=2 "),
            ("copies=2", "copies=2\ncopies=3"),
        ] {
            let text = FILE_TEXT.replace(from, to);
            assert_ne!(text, FILE_TEXT);
            assert!(parse(&text).is_err(), "{to:?}");
        }
        assert!(parse("").is_err());
    }

    #[test]
    fn no_file_is_absent_and_an_unreadable_one_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        assert_eq!(read(&path), None);
        std::fs::write(&path, b"\xff\xfe").unwrap();
        assert!(matches!(read(&path), Some(SyncStatus::Unreadable { .. })));
        std::fs::write(&path, FILE_TEXT).unwrap();
        assert!(matches!(read(&path), Some(SyncStatus::Read { .. })));
    }
}
