//! Lexical mappings only. Neither endpoint has to exist on this computer.
use crate::{
    err,
    filesync::{is_windows_reserved_name, name_conflict_key},
    store::Store,
    Result,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, io::ErrorKind};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Mapping {
    pub mac: String,
    pub windows: String,
}

fn normalize(value: &str, windows: bool) -> Result<String> {
    if value.is_empty() || value.chars().any(char::is_control) || value.len() > 8192 {
        return Err(err("Expected a single absolute path"));
    }
    let raw = if windows {
        value.replace('\\', "/")
    } else {
        value.to_string()
    };
    let rest = if windows && raw.as_bytes()[0].is_ascii_alphabetic() && raw.get(1..3) == Some(":/")
    {
        &raw[3..]
    } else if !windows && raw.starts_with('/') {
        &raw[1..]
    } else {
        return Err(err("Use /Users/… or a Windows drive path"));
    };
    if rest.starts_with('/')
        || rest.contains("//")
        || rest.split('/').any(|s| matches!(s, "." | ".."))
    {
        return Err(err("Ambiguous path components"));
    }
    if windows
        && (rest.contains(['*', '?', ':', '"', '<', '>', '|'])
            || is_windows_reserved_name(rest)
            || rest.split('/').any(|s| s.ends_with([' ', '.'])))
    {
        return Err(err("Unsupported Windows filename"));
    }
    Ok(raw.trim_end_matches('/').to_string())
}

pub fn validate(mappings: &[Mapping]) -> Result<()> {
    if mappings.len() > 64 {
        return Err(err("Up to 64 mappings"));
    }
    let mut mac = HashSet::new();
    let mut windows = HashSet::new();
    for m in mappings {
        if !mac.insert(normalize(&m.mac, false)?)
            || !windows.insert(name_conflict_key(&normalize(&m.windows, true)?))
        {
            return Err(err("Duplicate mapping root"));
        }
    }
    Ok(())
}

pub fn convert(mappings: &[Mapping], input: &str, to: &str) -> Result<String> {
    validate(mappings)?;
    let to_mac = match to {
        "mac" | "macos" => true,
        "windows" => false,
        _ => return Err(err("Use mac or windows")),
    };
    let path = normalize(input, to_mac)?;
    let parts: Vec<_> = path.split('/').collect();
    let mut best = None;
    for m in mappings {
        let (from, dest) = if to_mac {
            (&m.windows, &m.mac)
        } else {
            (&m.mac, &m.windows)
        };
        let root = normalize(from, to_mac)?;
        let prefix: Vec<_> = root.split('/').collect();
        if prefix.len() > parts.len()
            || !prefix.iter().zip(&parts).all(|(a, b)| {
                if to_mac {
                    name_conflict_key(a) == name_conflict_key(b)
                } else {
                    a == b
                }
            })
        {
            continue;
        }
        if best.is_none_or(|(n, _)| prefix.len() > n) {
            best = Some((prefix.len(), dest));
        }
    }
    let (n, target) = best.ok_or_else(|| err("No matching path mapping"))?;
    let mut result = normalize(target, !to_mac)?;
    for part in &parts[n..] {
        if part.contains('\\') {
            return Err(err("Backslash in a Mac filename"));
        }
        result.push('/');
        result.push_str(part);
    }
    if result.is_empty() || (!to_mac && result.len() == 2) {
        result.push('/')
    }
    normalize(&result, !to_mac)?;
    Ok(if to_mac {
        result
    } else {
        result.replace('/', "\\")
    })
}

pub fn load(dir: &std::path::Path) -> Result<Vec<Mapping>> {
    match std::fs::read(dir.join("path-mappings.json")) {
        Ok(bytes) => {
            let maps: Vec<Mapping> = serde_json::from_slice(&bytes)?;
            validate(&maps)?;
            Ok(maps)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}
impl Store {
    pub fn save_mappings(&self, maps: &[Mapping]) -> Result<()> {
        validate(maps)?;
        self.atomic_write_private("path-mappings.json", &serde_json::to_vec_pretty(maps)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn maps() -> Vec<Mapping> {
        vec![
            Mapping {
                mac: "/Users/A/工作 项目".into(),
                windows: r"D:\Work".into(),
            },
            Mapping {
                mac: "/dev".into(),
                windows: r"D:\Work\nested".into(),
            },
        ]
    }
    #[test]
    fn both_directions_and_nested() {
        let m = maps();
        assert_eq!(
            convert(&m, r"d:\WORK\中文 x.txt", "mac").unwrap(),
            "/Users/A/工作 项目/中文 x.txt"
        );
        assert_eq!(
            convert(&m, "/Users/A/工作 项目/a.txt", "windows").unwrap(),
            r"D:\Work\a.txt"
        );
        assert_eq!(
            convert(&m, r"D:\Work\Nested\file", "mac").unwrap(),
            "/dev/file"
        );
        assert_eq!(convert(&m, "/dev/", "windows").unwrap(), r"D:\Work\nested");
    }
    #[test]
    fn reject_partial_and_invalid() {
        for input in [
            r"D:\Workers",
            r"D:\Work\..\x",
            "D:/Work/x\n",
            "D:/Work/CON",
            "relative",
        ] {
            assert!(convert(&maps(), input, "mac").is_err())
        }
        assert!(convert(&maps(), "/dev/abc:xyz", "windows").is_err());
        let mut m = maps();
        m[1].windows = "d:/work/".into();
        assert!(validate(&m).is_err());
    }
    #[test]
    fn roots_and_storage() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().to_owned());
        let m = vec![Mapping {
            mac: "/".into(),
            windows: r"C:\".into(),
        }];
        store.save_mappings(&m).unwrap();
        assert_eq!(load(store.dir()).unwrap(), m);
        assert_eq!(convert(&m, "C:/", "mac").unwrap(), "/");
        assert_eq!(convert(&m, "/abc", "windows").unwrap(), r"C:\abc");
    }
}
