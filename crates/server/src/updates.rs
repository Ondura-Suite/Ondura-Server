//! Which versions of Ondura Server and of the desktop apps are published on
//! GitHub. The server asks when an administrator presses *Check for updates*
//! on the overview, and for the apps' versions when an update is pushed to
//! devices. Nothing is installed from here.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};

use crate::clients::{newer, valid_version};

const SERVER: &str = "Ondura-Suite/Ondura-Server";
const APPS: &str = "Ondura-Suite/Ondura-Core";
/// How long the list of app versions is good enough for the push dialog.
const KEEP_FOR: i64 = 3600;
/// Presses closer together than this get the same answer: GitHub allows
/// an address only so many questions an hour.
const PAUSE: i64 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Release {
    version: String,
    /// Unix time, 0: GitHub doesn't say.
    published: i64,
}

/// What GitHub last said about a repository, newest version first.
#[derive(Debug, Clone)]
struct Known {
    checked: i64,
    releases: Vec<Release>,
}

impl Known {
    const NOTHING: Known = Known { checked: 0, releases: Vec::new() };

    fn age(&self) -> i64 {
        crate::store::now() - self.checked
    }

    fn json(&self, repo: &str) -> Value {
        let newest = self.releases.first();
        json!({
            "checked": self.checked,
            "latest": newest.map(|r| &r.version),
            "published": newest.map_or(0, |r| r.published),
            "url": newest.map(|r| format!("https://github.com/{repo}/releases/tag/v{}", r.version)),
        })
    }
}

static SERVER_KNOWN: Mutex<Known> = Mutex::new(Known::NOTHING);
static APPS_KNOWN: Mutex<Known> = Mutex::new(Known::NOTHING);

fn known(of: &Mutex<Known>) -> Known {
    of.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Asks GitHub for the releases of `repo` and keeps them. What was known
/// stays when it doesn't answer.
async fn ask(repo: &str, into: &Mutex<Known>) -> bool {
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=30");
    let releases = match tokio::time::timeout(Duration::from_secs(10), crate::fetch::get_bytes(&url, 4 << 20, "application/vnd.github+json")).await {
        Ok(Ok(body)) => parse(&body),
        Ok(Err(e)) => {
            tracing::info!("listing the releases of {repo} failed: {e:#}");
            return false;
        }
        Err(_) => {
            tracing::info!("listing the releases of {repo} failed: no answer in time");
            return false;
        }
    };
    if releases.is_empty() {
        tracing::info!("listing the releases of {repo} failed: no release in the answer");
        return false;
    }
    *into.lock().unwrap_or_else(|e| e.into_inner()) = Known { checked: crate::store::now(), releases };
    true
}

fn parse(body: &[u8]) -> Vec<Release> {
    let v: Value = serde_json::from_slice(body).unwrap_or_default();
    let mut out: Vec<Release> = v
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["draft"] != true && r["prerelease"] != true)
        .filter_map(|r| {
            let version = r["tag_name"].as_str()?.trim_start_matches('v').to_string();
            let published = r["published_at"].as_str().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map_or(0, |t| t.timestamp());
            valid_version(&version).then_some(Release { version, published })
        })
        .collect();
    out.sort_by(|a, b| newer(&b.version, &a.version).cmp(&newer(&a.version, &b.version)));
    out.dedup_by(|a, b| a.version == b.version);
    out
}

/// What is known without asking GitHub.
pub fn state() -> Value {
    let server = known(&SERVER_KNOWN);
    let mut v = json!({ "server": server.json(SERVER), "apps": known(&APPS_KNOWN).json(APPS) });
    v["available"] = json!(server.releases.first().is_some_and(|r| newer(&r.version, env!("CARGO_PKG_VERSION"))));
    v
}

/// Asks GitHub now. `failed` in the answer: it didn't answer for one of the
/// two, whose older state stays.
pub async fn check() -> Value {
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _turn = ONE_AT_A_TIME.lock().await;
    let look = async |repo, of| known(of).age() < PAUSE || ask(repo, of).await;
    let (server, apps) = tokio::join!(look(SERVER, &SERVER_KNOWN), look(APPS, &APPS_KNOWN));
    let mut v = state();
    v["failed"] = json!(!(server && apps));
    v
}

/// Versions of the desktop apps, newest first, for the admin's choice. Empty
/// when GitHub can't be reached.
pub async fn app_versions() -> Vec<String> {
    if known(&APPS_KNOWN).age() >= KEEP_FOR && !ask(APPS, &APPS_KNOWN).await {
        return Vec::new();
    }
    known(&APPS_KNOWN).releases.into_iter().map(|r| r.version).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_are_read_from_github() {
        let body = br#"[{"tag_name":"v1.1.9","draft":false,"prerelease":false,"published_at":"2026-12-20T08:05:19Z"},{"tag_name":"v1.1.107","draft":false,"prerelease":false,"published_at":"2026-12-24T09:04:30Z"},{"tag_name":"v1.2.0-rc1","prerelease":true},{"tag_name":"v1.1.108","draft":true},{"tag_name":"nightly"}]"#;
        let list = parse(body);
        assert_eq!(list.iter().map(|r| r.version.as_str()).collect::<Vec<_>>(), ["1.1.107", "1.1.9"]);
        assert_eq!(list[0].published, 1_798_103_070);
        assert!(parse(b"<html>").is_empty() && parse(br#"{"message":"rate limit"}"#).is_empty());

        let v = Known { checked: 5, releases: list }.json(SERVER);
        assert_eq!(v["latest"], "1.1.107");
        assert_eq!(v["url"], "https://github.com/Ondura-Suite/Ondura-Server/releases/tag/v1.1.107");
        assert_eq!(Known::NOTHING.json(APPS)["latest"], Value::Null);
    }
}
