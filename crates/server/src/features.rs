//! Features (apps) an administrator can switch on and off for the whole
//! organisation: Files, Sites, Meet, Tasks, Notes, Forms, Bookings and the
//! document archive. Mail
//! with its calendar and contacts is the core of the server and always on.
//!
//! A feature can depend on others: Sites keep their documents in the file
//! store and need Files. A feature is only *active* when it is switched on
//! and every feature it needs is active too, so switching Files off also
//! takes Sites (and the plans in Tasks, which live in the file store) off
//! the air until Files is on again; Sites itself stays switched on. Turning
//! a feature on while something it needs is off is refused.
//!
//! The defaults come from `[features]` in the configuration file (Files
//! also from the older `[cloud] enabled`); the Admin Center's switches are
//! kept in the runtime settings (`meta` key `server_settings`, field
//! `features`) and take precedence. Nothing is deleted when a feature goes
//! off: its data stays and is back when it is switched on again.
//!
//! What "off" means: the web app hides the app (its tile, its entries in
//! other apps), every API under the feature answers 403 with
//! `{"error": …, "feature": id}` (see [`feature_of`]), and its background
//! work (digests, copies for mail apps) pauses. The Ondura apps learn the
//! active features from `/.well-known/ondura-server` and `/api/v1/me`.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::app::App;

/// A feature and the features it needs.
pub struct Def {
    pub id: &'static str,
    pub requires: &'static [&'static str],
}

/// All features, in the order the Admin Center shows them.
pub const FEATURES: &[Def] = &[
    Def { id: "files", requires: &[] },
    Def { id: "sites", requires: &["files"] },
    Def { id: "meet", requires: &[] },
    Def { id: "tasks", requires: &[] },
    Def { id: "notes", requires: &[] },
    Def { id: "forms", requires: &[] },
    Def { id: "bookings", requires: &[] },
    Def { id: "dms", requires: &[] },
];

pub fn def(id: &str) -> Option<&'static Def> {
    FEATURES.iter().find(|d| d.id == id)
}

/// The value from the configuration file.
fn from_config(app: &App, id: &str) -> bool {
    let f = &app.cfg.features;
    match id {
        "files" => f.files.unwrap_or(app.cfg.cloud.enabled),
        "sites" => f.sites,
        "meet" => f.meet,
        "tasks" => f.tasks,
        "notes" => f.notes,
        "forms" => f.forms,
        "bookings" => f.bookings,
        "dms" => f.dms,
        _ => false,
    }
}

/// Whether a feature is switched on: the Admin Center's choice, else the
/// configuration file's.
pub fn switched_on(app: &App, id: &str) -> bool {
    app.feature_overrides().get(id).copied().unwrap_or_else(|| from_config(app, id))
}

/// Whether a feature is active: switched on, and everything it needs is
/// active too.
pub fn on(app: &App, id: &str) -> bool {
    let Some(d) = def(id) else { return false };
    switched_on(app, id) && d.requires.iter().all(|r| on(app, r))
}

/// Shared plans in Tasks are kept in the file store.
pub fn plans_on(app: &App) -> bool {
    on(app, "tasks") && on(app, "files")
}

/// The active features by id, for the web app and the Ondura apps.
pub fn active_json(app: &App) -> Value {
    let mut m = serde_json::Map::new();
    for d in FEATURES {
        m.insert(d.id.to_string(), json!(on(app, d.id)));
    }
    Value::Object(m)
}

/// The features with their state, for the Admin Center.
pub fn status_json(app: &App) -> Value {
    let overrides = app.feature_overrides();
    let list: Vec<Value> = FEATURES
        .iter()
        .map(|d| {
            let waiting: Vec<&str> = d.requires.iter().copied().filter(|r| !on(app, r)).collect();
            json!({
                "id": d.id,
                "enabled": switched_on(app, d.id),
                "active": on(app, d.id),
                "requires": d.requires,
                // Needed features that are off: why a switched-on feature isn't active.
                "waitingFor": waiting,
                // Features that need this one.
                "neededBy": FEATURES.iter().filter(|x| x.requires.contains(&d.id)).map(|x| x.id).collect::<Vec<_>>(),
                "fromConfig": !overrides.contains_key(d.id),
                "configDefault": from_config(app, d.id),
            })
        })
        .collect();
    json!({ "features": list })
}

/// Switches features on or off for an administrator. `changes` maps ids to
/// the wanted state; ids left out keep theirs. Refuses unknown ids and
/// turning a feature on while a feature it needs stays off.
pub fn set(app: &App, changes: &BTreeMap<String, bool>) -> Result<()> {
    for id in changes.keys() {
        if def(id).is_none() {
            bail!("Unknown feature {id:?}.");
        }
    }
    let mut wanted = app.feature_overrides();
    for (id, v) in changes {
        wanted.insert(id.clone(), *v);
    }
    let state = |id: &str| wanted.get(id).copied().unwrap_or_else(|| from_config(app, id));
    fn active(id: &str, state: &dyn Fn(&str) -> bool) -> bool {
        def(id).is_some_and(|d| state(id) && d.requires.iter().all(|r| active(r, state)))
    }
    for (id, v) in changes {
        let d = def(id).expect("checked above");
        if *v && let Some(r) = d.requires.iter().find(|r| !active(r, &state)) {
            bail!("{} needs {}: switch {} on first.", name(id), name(r), name(r));
        }
    }
    app.set_feature_overrides(wanted)
}

/// Goes back to the configuration file's values for all features.
pub fn reset(app: &App) -> Result<()> {
    app.set_feature_overrides(BTreeMap::new())
}

fn name(id: &str) -> &'static str {
    match id {
        "files" => "Files",
        "sites" => "Sites",
        "meet" => "Meet",
        "tasks" => "Tasks",
        "notes" => "Notes",
        "forms" => "Forms",
        "bookings" => "Bookings",
        "dms" => "Archive",
        _ => "This feature",
    }
}

/// Which feature an API path (lower case) belongs to. Pages of the web app
/// are not listed: they serve the app, which shows the start page in place
/// of a feature that is off.
pub fn feature_of(path: &str) -> Option<&'static str> {
    // The Nextcloud-compatible file sync and the Nextcloud Notes API.
    // Discovery, sign-in and OCS serve both and check for themselves (see
    // `nextcloud::handle`).
    if path.starts_with("/remote.php") || (path.starts_with("/ocs/") && path.contains("/apps/files_sharing/")) {
        return Some("files");
    }
    if path.starts_with("/index.php/apps/notes/") {
        return Some("notes");
    }
    let (rest, webmail) = match path.strip_prefix("/mail/api") {
        Some(r) => (r, true),
        None => (path.strip_prefix("/api/v1")?, false),
    };
    let mut segs = rest.trim_start_matches('/').split('/');
    let first = segs.next().unwrap_or("");
    let second = segs.next().unwrap_or("");
    Some(match first {
        // Shared libraries are the document libraries of Sites.
        "cloud" if second == "library" => "sites",
        "cloud" => "files",
        "site" | "sites" | "page-template" | "page-templates" if webmail => "sites",
        "meet" | "call" | "chat" | "chats" => "meet",
        "plan" | "plans" | "task" | "tasks" if webmail => "tasks",
        "note" | "notes" | "notebook" | "notebooks" if webmail => "notes",
        "form" | "forms" if webmail => "forms",
        "book" | "bookings" if webmail => "bookings",
        "dms" if webmail => "dms",
        _ => return None,
    })
}

/// Answer for a request to a feature that is off.
pub fn off_response(id: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        axum::http::StatusCode::FORBIDDEN,
        axum::Json(json!({ "error": format!("{} is turned off by the administrator.", name(id)), "feature": id })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_belong_to_their_feature() {
        assert_eq!(feature_of("/mail/api/cloud/items"), Some("files"));
        assert_eq!(feature_of("/mail/api/cloud/library"), Some("sites"));
        assert_eq!(feature_of("/mail/api/cloud/library/rename"), Some("sites"));
        assert_eq!(feature_of("/api/v1/cloud/drives"), Some("files"));
        assert_eq!(feature_of("/remote.php/dav/files/x"), Some("files"));
        assert_eq!(feature_of("/index.php/apps/notes/api/v1/notes"), Some("notes"));
        assert_eq!(feature_of("/status.php"), None);
        assert_eq!(feature_of("/ocs/v2.php/cloud/capabilities"), None);
        assert_eq!(feature_of("/ocs/v2.php/apps/files_sharing/api/v1/shares"), Some("files"));
        assert_eq!(feature_of("/mail/api/site/page"), Some("sites"));
        assert_eq!(feature_of("/mail/api/sites"), Some("sites"));
        assert_eq!(feature_of("/mail/api/chat/send"), Some("meet"));
        assert_eq!(feature_of("/api/v1/meet/webinars"), Some("meet"));
        assert_eq!(feature_of("/api/v1/chats"), Some("meet"));
        assert_eq!(feature_of("/mail/api/plan/board"), Some("tasks"));
        assert_eq!(feature_of("/mail/api/notebooks"), Some("notes"));
        assert_eq!(feature_of("/mail/api/form/abc"), Some("forms"));
        assert_eq!(feature_of("/mail/api/book/abc"), Some("bookings"));
        assert_eq!(feature_of("/mail/api/dms/docs"), Some("dms"));
        assert_eq!(feature_of("/mail/api/messages"), None);
        assert_eq!(feature_of("/mail/api/calendar"), None);
        assert_eq!(feature_of("/mail/api/settings"), None);
        assert_eq!(feature_of("/api/v1/sync"), None);
        assert_eq!(feature_of("/files/12"), None);
    }

    #[tokio::test]
    async fn sites_need_files() {
        let (app, _u) = App::test();
        assert!(on(&app, "files") && on(&app, "sites"));
        // Files off: Sites stays switched on but isn't active.
        set(&app, &BTreeMap::from([("files".to_string(), false)])).unwrap();
        assert!(!on(&app, "files"));
        assert!(switched_on(&app, "sites") && !on(&app, "sites"));
        assert!(!plans_on(&app));
        // Sites can't be switched on without Files …
        set(&app, &BTreeMap::from([("sites".to_string(), false)])).unwrap();
        assert!(set(&app, &BTreeMap::from([("sites".to_string(), true)])).is_err());
        // … but together with it.
        set(&app, &BTreeMap::from([("files".to_string(), true), ("sites".to_string(), true)])).unwrap();
        assert!(on(&app, "sites"));
        assert!(set(&app, &BTreeMap::from([("nope".to_string(), true)])).is_err());
        // The choice survives a restart.
        set(&app, &BTreeMap::from([("meet".to_string(), false)])).unwrap();
        *app.settings.write().unwrap() = Default::default();
        app.load_settings().unwrap();
        assert!(!on(&app, "meet"));
        let v = status_json(&app);
        assert_eq!(v["features"].as_array().unwrap().len(), FEATURES.len());
        reset(&app).unwrap();
        assert!(on(&app, "meet"));
    }
}
