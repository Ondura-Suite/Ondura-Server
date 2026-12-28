//! What a sync app relies on. It makes the device look like what it is told,
//! so it must never be told that something is gone, new or complete when it
//! isn't.

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use base64::Engine;

use super::handle;
use crate::app::{App, Shared};
use crate::cloud::Role;
use crate::store::User;
use crate::webmail::drive_api::file_path;

/// A server with files on the disk, which go with it.
struct Server {
    app: Shared,
    owner: User,
    dir: std::path::PathBuf,
}

impl Server {
    fn new() -> Server {
        let dir = std::env::temp_dir().join(format!("ondura-nc-{}", uuid::Uuid::new_v4()));
        let (app, owner) = App::test_in(dir.clone());
        Server { app, owner, dir }
    }

    fn person(&self, name: &str) -> User {
        self.app.store.create_user(&format!("{}@example.com", name.to_lowercase()), name, "pw", "user").unwrap()
    }

    fn library(&self, name: &str, members: &[(&User, Role)]) -> i64 {
        let lib = self.app.store.create_library(self.owner.id, name).unwrap();
        for (who, role) in members {
            self.app.store.set_drive_member(lib, who.id, *role).unwrap();
        }
        lib
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The app of one account.
struct Device<'a> {
    app: &'a Shared,
    account: String,
    auth: HeaderMap,
}

struct Told {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Told {
    fn tag(&self) -> String {
        self.headers["ETag"].to_str().unwrap().to_string()
    }

    /// The addresses in a list with their tags.
    fn entries(&self) -> Vec<(String, String)> {
        assert_eq!(self.status, StatusCode::MULTI_STATUS, "{}", self.body);
        let between = |text: &str, tag: &str| text.split_once(&format!("<{tag}>")).and_then(|(_, r)| r.split_once(&format!("</{tag}>"))).map(|(v, _)| v.replace("&quot;", "\"")).unwrap_or_default();
        self.body.split("<d:response>").skip(1).map(|r| (between(r, "d:href"), between(r, "d:getetag"))).collect()
    }

    /// The names in the listed folder.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.entries().into_iter().skip(1).map(|(href, _)| super::pct_decode(href.trim_end_matches('/').rsplit('/').next().unwrap())).collect();
        names.sort();
        names
    }
}

impl<'a> Device<'a> {
    fn of(server: &'a Server, user: &User) -> Device<'a> {
        let store = &server.app.store;
        let mut st = store.settings(user.id).unwrap();
        st.nextcloud = true;
        store.set_settings(user.id, &st).unwrap();
        let secret = store.create_app_password(user.id, "Laptop").unwrap();
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("{}:{secret}", user.email));
        let mut auth = HeaderMap::new();
        auth.insert("Authorization", HeaderValue::from_str(&format!("Basic {basic}")).unwrap());
        Device { app: &server.app, account: user.email.clone(), auth }
    }

    fn address(&self, path: &str) -> String {
        format!("/remote.php/dav/files/{}/{}", self.account, super::pct_encode_path(path))
    }

    fn upload(&self, path: &str) -> String {
        format!("/remote.php/dav/uploads/{}/{path}", self.account)
    }

    async fn send(&self, method: &str, address: &str, headers: &[(&'static str, &str)], body: &str) -> Told {
        let mut all = self.auth.clone();
        for (name, value) in headers {
            all.insert(*name, HeaderValue::from_str(value).unwrap());
        }
        let r = handle(self.app.clone(), Method::from_bytes(method.as_bytes()).unwrap(), address, "", &all, Bytes::copy_from_slice(body.as_bytes())).await;
        let (parts, body) = r.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        Told { status: parts.status, headers: parts.headers, body: String::from_utf8_lossy(&body).into_owned() }
    }

    async fn list(&self, path: &str) -> Told {
        self.send("PROPFIND", &self.address(path), &[("Depth", "1")], "").await
    }

    /// The tag of the folder itself, as the desktop app asks for it all the
    /// time.
    async fn tag(&self, path: &str) -> String {
        self.send("PROPFIND", &self.address(path), &[("Depth", "0")], "").await.entries().remove(0).1
    }

    async fn put(&self, path: &str, contents: &str) -> StatusCode {
        self.send("PUT", &self.address(path), &[], contents).await.status
    }

    async fn get(&self, path: &str) -> Told {
        self.send("GET", &self.address(path), &[], "").await
    }

    async fn go(&self, method: &str, from: &str, to: &str) -> StatusCode {
        self.send(method, &self.address(from), &[("Destination", &self.address(to))], "").await.status
    }
}

const CREATED: StatusCode = StatusCode::CREATED;
const REPLACED: StatusCode = StatusCode::NO_CONTENT;
const NOT_THERE: StatusCode = StatusCode::NOT_FOUND;
const LATER: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

#[tokio::test]
async fn what_someone_else_stored_is_not_replaced_unseen() {
    let server = Server::new();
    let bob = server.person("Bob");
    server.library("Team", &[(&bob, Role::Editor)]);
    let (mine, his) = (Device::of(&server, &server.owner), Device::of(&server, &bob));
    let plan = "Ondura Sites/Team/plan.txt";
    assert_eq!(mine.put(plan, "one").await, CREATED);
    let known = his.get(plan).await.tag();
    assert_eq!(mine.put(plan, "two").await, REPLACED);

    let put = async |headers: &[(&'static str, &str)], contents: &str| his.send("PUT", &his.address(plan), headers, contents).await;
    assert_eq!(put(&[("If-Match", &known)], "his").await.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(put(&[("If-None-Match", "*")], "his").await.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(his.get(plan).await.body, "two");
    // With what is there now it goes, also when a proxy marked the tag.
    let now = his.get(plan).await.tag();
    let marked = format!("W/{}-gzip\"", now.trim_end_matches('"'));
    let r = put(&[("If-Match", &marked)], "his").await;
    assert_eq!(r.status, REPLACED);
    // The answer has the tag that the next list shows.
    let listed = his.list("Ondura Sites/Team").await.entries();
    assert_eq!(listed.iter().find(|(href, _)| href.ends_with("plan.txt")).unwrap().1, r.tag());

    // A file that isn't there can't be the known one, and is a new one.
    let new = his.address("Ondura Sites/Team/new.txt");
    assert_eq!(his.send("PUT", &new, &[("If-Match", &known)], "x").await.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(his.send("PUT", &new, &[("If-None-Match", "*")], "x").await.status, CREATED);

    // The same for a file in pieces. The desktop app names the tag this way.
    let to = format!("https://mail.example.com{}", his.address(plan));
    assert_eq!(his.send("MKCOL", &his.upload("77"), &[], "").await.status, CREATED);
    assert_eq!(his.send("PUT", &his.upload("77/00001"), &[], "in pieces").await.status, CREATED);
    let finish = async |tag: &str| his.send("MOVE", &his.upload("77/.file"), &[("Destination", &to), ("OC-Total-Length", "9"), ("If", &format!("<{to}> ([{tag}])"))], "").await.status;
    assert_eq!(finish(&known).await, StatusCode::PRECONDITION_FAILED);
    assert_eq!(his.get(plan).await.body, "his");
    // Nothing has to be sent again.
    assert_eq!(finish(&his.get(plan).await.tag()).await, REPLACED);
    assert_eq!(his.get(plan).await.body, "in pieces");
}

#[tokio::test]
async fn a_download_goes_on_with_the_same_version_only() {
    let server = Server::new();
    let his = Device::of(&server, &server.owner);
    let film = "film.mp4";
    assert_eq!(his.put(film, "0123456789").await, CREATED);
    let known = his.get(film).await.tag();
    let ask = async |method: &str, headers: &[(&'static str, &str)]| his.send(method, &his.address(film), headers, "").await;

    let rest = [("Range", "bytes=4-"), ("If-Range", known.as_str())];
    let r = ask("GET", &rest).await;
    assert_eq!((r.status, r.body.as_str()), (StatusCode::PARTIAL_CONTENT, "456789"));
    // What the client has isn't sent again, also when a proxy marked the tag.
    let marked = format!("\"5-1\", W/{}-gzip\"", known.trim_end_matches('"'));
    for (method, tags) in [("GET", known.as_str()), ("HEAD", &known), ("GET", &marked), ("GET", "*")] {
        let r = ask(method, &[("If-None-Match", tags)]).await;
        assert_eq!((r.status, r.body.as_str(), r.tag()), (StatusCode::NOT_MODIFIED, "", known.clone()), "{method} {tags}");
        assert_eq!(r.headers.get("Content-Length").map(|v| v.to_str().unwrap()), (method == "HEAD").then_some("10"));
    }

    // Changed meanwhile, with an earlier date: all of the new version comes.
    assert_eq!(his.send("PUT", &his.address(film), &[("X-OC-Mtime", "1500000000")], "abcdefghij").await.status, REPLACED);
    let date = "Mon, 28 Dec 2026 10:00:00 GMT";
    for headers in [&rest[..], &[("Range", "bytes=4-"), ("If-Range", date)], &[("If-None-Match", &known)], &[("If-Modified-Since", date)]] {
        let r = ask("GET", headers).await;
        assert_eq!((r.status, r.body.as_str()), (StatusCode::OK, "abcdefghij"), "{headers:?}");
        assert_ne!(r.tag(), known);
    }
}

#[tokio::test]
async fn an_upload_in_pieces_is_complete_or_no_file() {
    let server = Server::new();
    let mine = Device::of(&server, &server.owner);
    let piece = async |name: &str, contents: &str| mine.send("PUT", &mine.upload(&format!("a1b2/{name}")), &[], contents).await.status;
    let finish = async |size: &str| mine.send("MOVE", &mine.upload("a1b2/.file"), &[("Destination", &mine.address("film.txt")), ("OC-Total-Length", size)], "").await.status;
    assert_eq!(mine.send("MKCOL", &mine.upload("a1b2"), &[], "").await.status, CREATED);
    // Not in the order they come in, and not in that of the alphabet.
    for (name, contents) in [("10", "three."), ("1", "one, "), ("9", "wrong")] {
        assert_eq!(piece(name, contents).await, CREATED);
    }
    // One is missing, or cut short.
    assert_eq!(finish("17").await, StatusCode::BAD_REQUEST);
    assert_eq!(mine.get("film.txt").await.status, NOT_THERE);
    // An app that goes on sees what is there, and takes back a piece.
    let there = mine.send("PROPFIND", &mine.upload("a1b2"), &[("Depth", "1")], "").await;
    assert_eq!(there.names(), ["1", "10", "9"]);
    assert_eq!(mine.send("DELETE", &mine.upload("a1b2/9"), &[], "").await.status, REPLACED);
    assert_eq!(piece("2", "two, ").await, CREATED);
    assert_eq!(finish("16").await, CREATED);
    assert_eq!(mine.get("film.txt").await.body, "one, two, three.");
    // It is one file, and the pieces are gone.
    assert_eq!(finish("16").await, NOT_THERE);
    assert_eq!(mine.get("film.txt").await.body, "one, two, three.");
    // Nothing at all is no file either, unless it is meant to be empty.
    assert_eq!(mine.send("MKCOL", &mine.upload("a1b2"), &[], "").await.status, CREATED);
    let empty = async |headers: &[(&'static str, &str)]| mine.send("MOVE", &mine.upload("a1b2/.file"), headers, "").await.status;
    let to = mine.address("empty.txt");
    assert_eq!(empty(&[("Destination", &to)]).await, StatusCode::BAD_REQUEST);
    assert_eq!(empty(&[("Destination", &to), ("OC-Total-Length", "0")]).await, CREATED);
}

#[tokio::test]
async fn what_waits_for_approval_is_closed_to_readers() {
    let server = Server::new();
    let (bob, vic) = (server.person("Bob"), server.person("Vic"));
    let lib = server.library("Team", &[(&bob, Role::Editor), (&vic, Role::Viewer)]);
    let store = &server.app.store;
    store.set_requires_approval(lib, true).unwrap();
    let (his, hers) = (Device::of(&server, &bob), Device::of(&server, &vic));
    // Put there, moved there, copied there, alone and in a folder.
    assert_eq!(his.put("Ondura Sites/Team/put.txt", "1").await, CREATED);
    for path in ["moved.txt", "copied.txt", "Folder/inside.txt"] {
        assert_eq!(his.put(path, "2").await, CREATED);
    }
    assert_eq!(his.go("MOVE", "moved.txt", "Ondura Sites/Team/moved.txt").await, CREATED);
    assert_eq!(his.go("COPY", "copied.txt", "Ondura Sites/Team/copied.txt").await, CREATED);
    assert_eq!(his.go("MOVE", "Folder", "Ondura Sites/Team/Folder").await, CREATED);
    let all = ["Folder", "copied.txt", "moved.txt", "put.txt"];
    assert_eq!(his.list("Ondura Sites/Team").await.names(), all);
    assert_eq!(hers.list("Ondura Sites/Team").await.names(), ["Folder"]);
    assert!(hers.list("Ondura Sites/Team/Folder").await.names().is_empty());
    for path in ["put.txt", "moved.txt", "copied.txt", "Folder/inside.txt"] {
        let path = format!("Ondura Sites/Team/{path}");
        assert_eq!(hers.get(&path).await.status, NOT_THERE, "{path}");
        assert_eq!(hers.send("HEAD", &hers.address(&path), &[], "").await.status, NOT_THERE);
        assert_eq!(hers.go("COPY", &path, "mine.txt").await, NOT_THERE);
    }
    // Neither does a copy of the folder take them along.
    assert_eq!(hers.go("COPY", "Ondura Sites/Team/Folder", "Mine").await, CREATED);
    assert!(hers.list("Mine").await.names().is_empty());
    // Once an owner agreed they are news.
    let (home, folder) = (hers.tag("").await, hers.tag("Ondura Sites/Team/Folder").await);
    let inside = store.resolve_path(lib, "Folder/inside.txt").unwrap().unwrap().id;
    store.review_file(inside, server.owner.id, true, "").unwrap();
    assert_ne!(hers.tag("").await, home);
    assert_ne!(hers.tag("Ondura Sites/Team/Folder").await, folder);
    assert_eq!(hers.get("Ondura Sites/Team/Folder/inside.txt").await.body, "2");
    // What the owner puts there needs nobody.
    let mine = Device::of(&server, &server.owner);
    assert_eq!(mine.put("Ondura Sites/Team/mine.txt", "3").await, CREATED);
    assert_eq!(hers.list("Ondura Sites/Team").await.names(), ["Folder", "mine.txt"]);
}

#[tokio::test]
async fn a_move_that_fails_changes_nothing() {
    let server = Server::new();
    let (store, me) = (&server.app.store, server.owner.id);
    let mine = Device::of(&server, &server.owner);
    let drive = store.ensure_personal_drive(me).unwrap();
    // As many folders in each other as there can be.
    let mut deep = None;
    for _ in 0..crate::cloud::MAX_DEPTH {
        deep = Some(store.create_drive_folder(drive, deep, "d", me).unwrap());
    }
    let target = vec!["d"; crate::cloud::MAX_DEPTH].join("/");
    let before = store.resolve_path(drive, &target).unwrap().unwrap().id;
    assert_eq!(mine.put("New/Inside/a.txt", "a").await, CREATED);
    for method in ["MOVE", "COPY"] {
        assert_eq!(mine.go(method, "New", &target).await, StatusCode::BAD_REQUEST, "{method}");
        assert_eq!(store.resolve_path(drive, &target).unwrap().unwrap().id, before);
        assert_eq!(mine.get("New/Inside/a.txt").await.body, "a");
        assert!(store.trashed_items(drive).unwrap().is_empty());
    }
    // A copy of which a part can't be read is none.
    assert_eq!(mine.put("New/b.txt", "b").await, CREATED);
    assert_eq!(mine.put("Old/kept.txt", "kept").await, CREATED);
    let lost = store.resolve_path(drive, "New/Inside/a.txt").unwrap().unwrap().id;
    std::fs::remove_file(file_path(&server.app, drive, lost)).unwrap();
    assert_eq!(mine.go("COPY", "New", "Old").await, LATER);
    assert_eq!(mine.list("Old").await.names(), ["kept.txt"]);
    assert!(store.trashed_items(drive).unwrap().is_empty());
    // And a file whose contents are missing isn't an empty one.
    assert_eq!(mine.get("New/Inside/a.txt").await.status, LATER);
}

#[tokio::test]
async fn a_list_that_cannot_be_read_is_not_an_empty_one() {
    let server = Server::new();
    let vic = server.person("Vic");
    let lib = server.library("Team", &[(&vic, Role::Viewer)]);
    server.app.store.set_requires_approval(lib, true).unwrap();
    let (mine, hers) = (Device::of(&server, &server.owner), Device::of(&server, &vic));
    assert_eq!(mine.put("Ondura Sites/Team/Plan/a.txt", "a").await, CREATED);
    assert_eq!(hers.put("own.txt", "b").await, CREATED);
    let search = format!(
        r#"<d:searchrequest xmlns:d="DAV:"><d:basicsearch><d:from><d:scope><d:href>/files/{}</d:href></d:scope></d:from><d:where><d:like><d:prop><d:displayname/></d:prop><d:literal>%</d:literal></d:like></d:where></d:basicsearch></d:searchrequest>"#,
        vic.email
    );
    let favorites = r#"<oc:filter-files xmlns:oc="http://owncloud.org/ns"><oc:filter-rules><oc:favorite>1</oc:favorite></oc:filter-rules></oc:filter-files>"#;
    for table in ["drive_items", "drive_restricted", "drive_approvals"] {
        server.app.store.db().execute_batch(&format!("ALTER TABLE {table} RENAME TO away")).unwrap();
        // The sums of the drive are kept, but not longer than nothing changes.
        crate::drive_changes::bump(lib);
        let mut told = vec![hers.list("").await, hers.list("Ondura Sites").await, hers.list("Ondura Sites/Team").await, hers.get("Ondura Sites/Team/Plan/a.txt").await];
        told.push(hers.send("SEARCH", "/remote.php/dav/", &[], &search).await);
        if table == "drive_items" {
            told.push(hers.send("REPORT", &hers.address(""), &[], favorites).await);
            told.push(hers.send("PROPFIND", &format!("/remote.php/dav/trashbin/{}/trash", vic.email), &[("Depth", "1")], "").await);
            told.push(hers.send("PUT", &hers.address("own.txt"), &[], "c").await);
            told.push(hers.send("DELETE", &hers.address("own.txt"), &[], "").await);
        }
        server.app.store.db().execute_batch(&format!("ALTER TABLE away RENAME TO {table}")).unwrap();
        for (i, t) in told.iter().enumerate() {
            assert_eq!(t.status, LATER, "{table}, question {i}: {}", t.body);
            assert!(!t.body.contains("drive_") && t.headers.contains_key("Retry-After"), "{}", t.body);
        }
    }
    assert_eq!(hers.list("Ondura Sites/Team").await.names(), ["Plan"]);
    assert_eq!(hers.get("own.txt").await.body, "b");
}

#[tokio::test]
async fn the_tag_of_the_home_tells_every_change_the_account_can_see() {
    let server = Server::new();
    let vic = server.person("Vic");
    let lib = server.library("Team", &[(&vic, Role::Viewer)]);
    let (mine, hers) = (Device::of(&server, &server.owner), Device::of(&server, &vic));
    for path in ["Ondura Sites/Team/A/B/deep.txt", "Ondura Sites/Team/Closed/secret.txt"] {
        assert_eq!(mine.put(path, "1").await, CREATED);
    }
    let store = &server.app.store;
    let closed = store.resolve_path(lib, "Closed").unwrap().unwrap().id;
    store.set_restricted(closed, true).unwrap();
    store.remove_item_acl(closed, vic.id).unwrap();
    let mut last = hers.tag("").await;
    let mut news = async || {
        let now = hers.tag("").await;
        // Asking twice brings nothing new.
        assert_eq!(hers.tag("").await, now);
        std::mem::replace(&mut last, now.clone()) != now
    };
    // Another date than the device's own doesn't hide it.
    let old = [("X-OC-Mtime", "1000000")];
    assert_eq!(mine.send("PUT", &mine.address("Ondura Sites/Team/A/B/deep.txt"), &old, "2").await.status, REPLACED);
    assert!(news().await);
    assert_eq!(mine.send("PUT", &mine.address("Ondura Sites/Team/A/B/deep.txt"), &old, "3").await.status, REPLACED);
    assert!(news().await);
    // What is closed to her isn't told.
    assert_eq!(mine.put("Ondura Sites/Team/Closed/secret.txt", "22").await, REPLACED);
    assert!(!news().await);
    store.set_item_acl(closed, vic.id, Role::Viewer).unwrap();
    assert!(news().await);
    assert_eq!(hers.list("Ondura Sites/Team").await.names(), ["A", "Closed"]);
    store.remove_item_acl(closed, vic.id).unwrap();
    assert!(news().await);
    // Another library, another name, and out of it.
    let more = server.library("More", &[(&vic, Role::Viewer)]);
    assert!(news().await);
    store.rename_drive(more, "Even more").unwrap();
    assert!(news().await);
    store.remove_drive_member(more, vic.id).unwrap();
    assert!(news().await);
    assert_eq!(hers.list("Ondura Sites").await.names(), ["Team"]);
}

#[tokio::test]
async fn only_what_can_be_reached_is_listed() {
    let server = Server::new();
    let (store, me) = (&server.app.store, server.owner.id);
    let mine = Device::of(&server, &server.owner);
    let drive = store.ensure_personal_drive(me).unwrap();
    // Two of one name, as the web app can make them: the older one counts.
    let one = store.create_drive_folder(drive, None, "Same", me).unwrap();
    store.create_drive_file(drive, Some(one), "in-the-older.txt", 1, "text/plain", me).unwrap();
    let two = store.create_drive_folder(drive, None, "Other", me).unwrap();
    store.db().execute("UPDATE drive_items SET name = 'Same' WHERE id = ?1", [two]).unwrap();
    // An online document has no contents a file could have.
    store.create_drive_doc(drive, None, "Online", me).unwrap();
    assert_eq!(mine.list("").await.names(), ["Same"]);
    assert_eq!(mine.list("Same").await.names(), ["in-the-older.txt"]);
    assert_eq!(mine.get("Online").await.status, NOT_THERE);
    assert_eq!(mine.put("a.txt", "a").await, CREATED);
    assert_eq!(mine.go("MOVE", "a.txt", "Online").await, StatusCode::FORBIDDEN);
    assert_eq!(mine.put("Online", "a").await, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(mine.put("Same", "a").await, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(mine.send("MKCOL", &mine.address("Same"), &[], "").await.status, StatusCode::METHOD_NOT_ALLOWED);
    // Something in a file isn't anywhere.
    assert_eq!(mine.put("a.txt/b.txt", "b").await, StatusCode::CONFLICT);
}

#[tokio::test]
async fn the_recycle_bin_of_the_apps_has_the_rules_of_the_web_app() {
    let server = Server::new();
    let (bob, vic) = (server.person("Bob"), server.person("Vic"));
    let lib = server.library("Team", &[(&bob, Role::Editor), (&vic, Role::Viewer)]);
    let store = &server.app.store;
    let (his, hers) = (Device::of(&server, &bob), Device::of(&server, &vic));
    for path in ["Ondura Sites/Team/a.txt", "Ondura Sites/Team/b.txt"] {
        assert_eq!(his.put(path, "1").await, CREATED);
    }
    let id = |name: &str| store.resolve_path(lib, name).unwrap().unwrap().id;
    let (a, b) = (id("a.txt"), id("b.txt"));
    let entry = |d: &Device, name: &str| format!("/remote.php/dav/trashbin/{}/trash/{name}", d.account);
    // What isn't in it can't be deleted for good from there.
    assert_eq!(his.send("DELETE", &entry(&his, &format!("b.txt.d{b}")), &[], "").await.status, NOT_THERE);
    assert_eq!(his.send("DELETE", &his.address("Ondura Sites/Team/a.txt"), &[], "").await.status, REPLACED);
    // Whoever may only read the library neither sees nor touches it.
    let bin = |d: &Device| format!("/remote.php/dav/trashbin/{}/trash", d.account);
    assert!(hers.send("PROPFIND", &bin(&hers), &[("Depth", "1")], "").await.names().is_empty());
    let deleted = format!("a.txt.d{a}");
    let restore = |d: &Device| format!("/remote.php/dav/trashbin/{}/restore/a.txt", d.account);
    assert_eq!(hers.send("MOVE", &entry(&hers, &deleted), &[("Destination", &restore(&hers))], "").await.status, NOT_THERE);
    assert_eq!(hers.send("DELETE", &entry(&hers, &deleted), &[], "").await.status, NOT_THERE);
    assert_eq!(his.send("PROPFIND", &bin(&his), &[("Depth", "1")], "").await.names(), std::slice::from_ref(&deleted));
    // Its name was taken meanwhile: it comes back beside the new one.
    assert_eq!(his.put("Ondura Sites/Team/a.txt", "new").await, CREATED);
    assert_eq!(his.send("MOVE", &entry(&his, &deleted), &[("Destination", &restore(&his))], "").await.status, CREATED);
    assert_eq!(his.list("Ondura Sites/Team").await.names(), ["a (2).txt", "a.txt", "b.txt"]);
    assert_eq!(his.get("Ondura Sites/Team/a.txt").await.body, "new");
    assert_eq!(his.get("Ondura Sites/Team/a (2).txt").await.body, "1");
}

#[tokio::test]
async fn profile_folders_are_marked_and_stay() {
    let server = Server::new();
    let store = &server.app.store;
    let mine = Device::of(&server, &server.owner);
    for folder in ["Desktop", "Photos"] {
        assert_eq!(mine.send("MKCOL", &mine.address(folder), &[], "").await.status, CREATED);
    }
    assert_eq!(mine.put("Desktop/a.txt", "a").await, CREATED);
    let entry = async |list: &str, name: &str| {
        let list = mine.list(list).await.body;
        list.split("<d:response>").find(|r| r.contains(&format!("<d:displayname>{name}</d:displayname>"))).unwrap().to_string()
    };
    let desktop = store.ensure_personal_drive(server.owner.id).and_then(|d| store.way_down(d, None, "Desktop")).unwrap()[0].id;
    let before = mine.tag("").await;
    assert!(entry("", "Desktop").await.contains("<oc:permissions>RGDNVCK<"));

    store.set_profile_folder(desktop, "PC-1", "desktop", true).unwrap();
    // The clients only look again when the folder above has another tag.
    let locked = mine.tag("").await;
    assert_ne!(locked, before);
    let it = entry("", "Desktop").await;
    assert!(it.contains("<oc:permissions>RGCK<") && it.contains(">Profile folder</nc:system-tag>"), "{it}");
    assert_eq!(it.matches("oc:can-assign=\"false\"").count(), 1);
    // The same when it is asked for alone, and nothing of it on the others.
    assert!(entry("Desktop", "Desktop").await.contains("<oc:permissions>RGCK<"));
    for other in [entry("", "Photos").await, entry("Desktop", "a.txt").await] {
        assert!(other.contains("DNV") && !other.contains("system-tag"), "{other}");
    }
    // Another computer, or the next report, is no news.
    store.set_profile_folder(desktop, "PC-2", "desktop", true).unwrap();
    assert_eq!(mine.tag("").await, locked);
    let mut st = store.settings(server.owner.id).unwrap();
    for (language, name) in [("de", "Profilordner"), ("fr", "Dossier de profil")] {
        st.language = Some(language.into());
        store.set_settings(server.owner.id, &st).unwrap();
        assert!(entry("", "Desktop").await.contains(&format!(">{name}</nc:system-tag>")));
    }

    // It stays, also under something that would take its place.
    assert_eq!(mine.send("DELETE", &mine.address("Desktop"), &[], "").await.status, StatusCode::FORBIDDEN);
    assert_eq!(mine.go("MOVE", "Desktop", "Old").await, StatusCode::FORBIDDEN);
    assert_eq!(mine.go("MOVE", "Desktop", "Photos/Desktop").await, StatusCode::FORBIDDEN);
    assert_eq!(mine.go("MOVE", "Photos", "Desktop").await, StatusCode::FORBIDDEN);
    assert_eq!(mine.list("").await.names(), ["Desktop", "Photos"]);
    assert_eq!(mine.get("Desktop/a.txt").await.body, "a");
    // What is inside is changed as usual.
    assert_eq!(mine.put("Desktop/b.txt", "b").await, CREATED);
    assert_eq!(mine.go("MOVE", "Desktop/b.txt", "Desktop/c.txt").await, CREATED);
    assert_eq!(mine.send("DELETE", &mine.address("Desktop/c.txt"), &[], "").await.status, REPLACED);

    // Once the backup ends it is a folder like the others.
    for device in ["PC-1", "PC-2"] {
        store.set_profile_folder(desktop, device, "desktop", false).unwrap();
    }
    let it = entry("", "Desktop").await;
    assert!(it.contains("<oc:permissions>RGDNVCK<") && !it.contains("system-tag"), "{it}");
    assert_ne!(mine.tag("").await, locked);
    assert_eq!(mine.send("DELETE", &mine.address("Desktop"), &[], "").await.status, REPLACED);
}
