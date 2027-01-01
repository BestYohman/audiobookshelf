//! What the server needs to know, without anything of Windows in it, so that it can be tested everywhere.
use std::cmp::Ordering;

/// Windows does not take more than this for all variables together
pub const MAX_ENVIRONMENT: usize = 32_767;

/// One NAME=VALUE in each line
pub fn parse_environment(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = vec![];
    for (i, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let number = i + 1;
        let Some((name, value)) = line.split_once('=').map(|(n, v)| (n.trim(), v)).filter(|(n, _)| !n.is_empty()) else {
            return Err(format!("Line {number} of the environment variables needs the form NAME=VALUE."));
        };
        let is_name = name.chars().enumerate().all(|(i, c)| c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()));
        if !is_name {
            return Err(format!("\"{name}\" in line {number} is not a valid name for an environment variable."));
        }
        if out.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
            return Err(format!("The environment variable \"{name}\" in line {number} is there twice."));
        }
        out.push((name.into(), value.into()));
    }
    let size: usize = out.iter().map(|(n, v)| n.encode_utf16().count() + v.encode_utf16().count() + 2).sum();
    let size = size + std::env::vars_os().map(|(n, v)| n.len() + v.len() + 2).sum::<usize>();
    if size > MAX_ENVIRONMENT {
        return Err(format!("All environment variables together have {size} characters. Windows allows {MAX_ENVIRONMENT}."));
    }
    Ok(out)
}

pub fn parse_port(text: &str) -> Option<u16> {
    text.trim().parse().ok().filter(|port| *port > 0)
}

fn numbers(version: &str) -> Option<Vec<u64>> {
    version.trim().trim_start_matches(['v', 'V']).split('.').map(|part| part.parse().ok()).collect()
}

/// A release with a name that is no version is never newer
pub fn is_newer(release: &str, installed: &str) -> bool {
    let (Some(mut a), Some(mut b)) = (numbers(release), numbers(installed)) else { return false };
    let length = a.len().max(b.len());
    a.resize(length, 0);
    b.resize(length, 0);
    a.cmp(&b) == Ordering::Greater
}

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    pub file: String,
    pub url: String,
    pub size: u64,
    pub sha256: Option<String>,
}

/// The newest release that has an installer
pub fn newest_release(answer: &serde_json::Value) -> Option<Release> {
    let is = |v: &serde_json::Value| v.as_bool().unwrap_or(false);
    answer.as_array()?.iter().filter(|r| !is(&r["draft"]) && !is(&r["prerelease"])).find_map(|release| {
        let asset = release["assets"].as_array()?.iter().find(|a| {
            let name = a["name"].as_str().unwrap_or("");
            name.starts_with("AudiobookshelfInstaller") && name.ends_with(".exe") && !name.contains(['/', '\\', ':'])
        })?;
        Some(Release {
            version: release["tag_name"].as_str()?.into(),
            file: asset["name"].as_str()?.into(),
            url: asset["browser_download_url"].as_str().filter(|u| u.starts_with("https://"))?.into(),
            size: asset["size"].as_u64().unwrap_or(0),
            sha256: asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).map(str::to_lowercase),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("v2.40.1", "v2.40.0"));
        assert!(is_newer("v2.40.0", "2.39.1"));
        assert!(is_newer("v3.0", "v2.99.99"));
        assert!(!is_newer("v2.40.0", "v2.40.0"));
        assert!(!is_newer("v2.39.0", "v2.40.0"));
        assert!(!is_newer("v2.40", "v2.40.0"));
        assert!(!is_newer("nightly", "v2.40.0"));
    }

    #[test]
    fn environment() {
        assert_eq!(parse_environment("").unwrap(), vec![]);
        assert_eq!(parse_environment("# a\r\n\r\n A = b=c \r\nB=").unwrap(), vec![("A".into(), " b=c ".into()), ("B".into(), "".into())]);
        assert!(parse_environment("abc").unwrap_err().contains("Line 1"));
        assert!(parse_environment("1A=b").is_err());
        assert!(parse_environment("A=1\na=2").unwrap_err().contains("line 2"));
        assert!(parse_environment(&format!("A={}", "x".repeat(40_000))).is_err());
    }

    #[test]
    fn ports() {
        assert_eq!(parse_port(" 13378 "), Some(13378));
        assert_eq!(parse_port("0"), None);
        assert_eq!(parse_port("70000"), None);
        assert_eq!(parse_port(""), None);
    }

    #[test]
    fn releases() {
        let asset = |name: &str| serde_json::json!({ "name": name, "browser_download_url": format!("https://x/{name}"), "size": 5, "digest": "sha256:AB" });
        let answer = serde_json::json!([
            { "tag_name": "v9.0.0", "draft": true, "assets": [asset("AudiobookshelfInstaller.exe")] },
            { "tag_name": "v8.0.0", "assets": [asset("other.zip")] },
            { "tag_name": "v7.0.0", "prerelease": false, "assets": [asset("other.zip"), asset("AudiobookshelfInstaller.v7.0.0.exe")] },
            { "tag_name": "v6.0.0", "assets": [asset("AudiobookshelfInstaller.v6.0.0.exe")] }
        ]);
        let found = newest_release(&answer).unwrap();
        assert_eq!((found.version.as_str(), found.sha256.as_deref()), ("v7.0.0", Some("ab")));
        assert_eq!(newest_release(&serde_json::json!({ "message": "rate limit" })), None);
    }
}
