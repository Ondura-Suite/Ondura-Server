//! End-to-end ActiveSync tests through the HTTP router.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use ondura_wbxml::Element;
use tower::ServiceExt;

use crate::app::{App, Shared};
use crate::store::{NewMail, now};

struct Device {
    app: Shared,
    id: &'static str,
    policy: String,
}

impl Device {
    async fn call(&self, cmd: &str, body: Option<Element>) -> (StatusCode, Option<Element>) {
        let auth = base64::engine::general_purpose::STANDARD.encode("niklas@example.com:secret");
        let req = Request::post(format!("/Microsoft-Server-ActiveSync?Cmd={cmd}&User=niklas%40example.com&DeviceId={}&DeviceType=iPhone", self.id))
            .header("Authorization", format!("Basic {auth}"))
            .header("MS-ASProtocolVersion", "14.1")
            .header("X-MS-PolicyKey", self.policy.clone())
            .header("Content-Type", "application/vnd.ms-sync.wbxml")
            .body(body.map(|b| Body::from(b.encode())).unwrap_or_else(Body::empty))
            .unwrap();
        let resp = crate::http::router(self.app.clone()).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, if bytes.is_empty() { None } else { Element::decode(&bytes).ok() })
    }

    async fn provision(&mut self) {
        let req = || Element::new("Provision:Provision").with(Element::new("Provision:Policies").with(Element::new("Provision:Policy").with_text("Provision:PolicyType", "MS-EAS-Provisioning-WBXML")));
        let (_, r) = self.call("Provision", Some(req())).await;
        let temp = r.unwrap().path("Policies/Policy").unwrap().text_of("PolicyKey").unwrap();
        let ack = Element::new("Provision:Provision").with(
            Element::new("Provision:Policies").with(
                Element::new("Provision:Policy")
                    .with_text("Provision:PolicyType", "MS-EAS-Provisioning-WBXML")
                    .with_text("Provision:PolicyKey", temp)
                    .with_text("Provision:Status", "1"),
            ),
        );
        let (_, r) = self.call("Provision", Some(ack)).await;
        self.policy = r.unwrap().path("Policies/Policy").unwrap().text_of("PolicyKey").unwrap();
    }
}

fn sync_req(key: &str, collection: &str, commands: Option<Element>) -> Element {
    let mut c = Element::new("AirSync:Collection").with_text("AirSync:SyncKey", key).with_text("AirSync:CollectionId", collection);
    if key != "0" {
        c.push(Element::new("AirSync:GetChanges"));
        c.push_text("AirSync:WindowSize", "2");
        c.push(Element::new("AirSync:Options").with(Element::new("AirSyncBase:BodyPreference").with_text("AirSyncBase:Type", "2").with_text("AirSyncBase:TruncationSize", "20000")));
    }
    if let Some(cmds) = commands {
        c.push(cmds);
    }
    Element::new("AirSync:Sync").with(Element::new("AirSync:Collections").with(c))
}

/// Outlook for iOS and Android starts each session with FolderSync 0 and goes
/// on with the sync keys it has: those stay valid.
#[tokio::test]
async fn folder_sync_zero_keeps_collection_keys() {
    let (app, _user) = App::test();
    let mut dev = Device { app: app.clone(), id: "outlook1", policy: "0".into() };
    dev.provision().await;
    let fs0 = || Element::new("FolderHierarchy:FolderSync").with_text("FolderHierarchy:SyncKey", "0");
    let (_, r) = dev.call("FolderSync", Some(fs0())).await;
    let r = r.unwrap();
    let calendar = r.child("FolderHierarchy:Changes").unwrap().children_named("FolderHierarchy:Add").find(|a| a.text_of("Type").as_deref() == Some("8")).and_then(|a| a.text_of("ServerId")).unwrap();
    let (_, r) = dev.call("Sync", Some(sync_req("0", &calendar, None))).await;
    let key = r.unwrap().path("Collections/Collection").unwrap().text_of("SyncKey").unwrap();
    // A new session: the folder list from the start, then the calendar with its key.
    let (_, _) = dev.call("FolderSync", Some(fs0())).await;
    let add = Element::new("AirSync:Commands").with(
        Element::new("AirSync:Add").with_text("AirSync:ClientId", "c1").with(
            Element::new("AirSync:ApplicationData")
                .with_text("Calendar:Subject", "From the phone")
                .with_text("Calendar:StartTime", "20261205T090000Z")
                .with_text("Calendar:EndTime", "20261205T100000Z")
                .with_text("Calendar:UID", "phone-1"),
        ),
    );
    let (_, r) = dev.call("Sync", Some(sync_req(&key, &calendar, Some(add)))).await;
    let col = r.unwrap().path("Collections/Collection").unwrap().clone();
    assert_eq!(col.text_of("Status").as_deref(), Some("1"));
    assert_eq!(col.path("Responses/Add").and_then(|a| a.text_of("Status")).as_deref(), Some("1"));
}

#[tokio::test]
async fn device_flow() {
    let (app, user) = App::test();
    let mut dev = Device { app: app.clone(), id: "dev1", policy: "0".into() };

    // Unprovisioned devices get status 142.
    let (_, r) = dev.call("FolderSync", Some(Element::new("FolderHierarchy:FolderSync").with_text("FolderHierarchy:SyncKey", "0"))).await;
    assert_eq!(r.unwrap().text_of("Status").as_deref(), Some("142"));
    dev.provision().await;

    let (status, r) = dev.call("FolderSync", Some(Element::new("FolderHierarchy:FolderSync").with_text("FolderHierarchy:SyncKey", "0"))).await;
    assert_eq!(status, StatusCode::OK);
    let r = r.unwrap();
    assert_eq!(r.text_of("Status").as_deref(), Some("1"));
    let changes = r.child("FolderHierarchy:Changes").unwrap();
    let inbox = changes
        .children_named("FolderHierarchy:Add")
        .find(|a| a.text_of("Type").as_deref() == Some("2"))
        .and_then(|a| a.text_of("ServerId"))
        .unwrap();
    let calendar = changes.children_named("FolderHierarchy:Add").find(|a| a.text_of("Type").as_deref() == Some("8")).and_then(|a| a.text_of("ServerId")).unwrap();
    let hierarchy_key = r.text_of("SyncKey").unwrap();

    // Three mails in the inbox.
    for i in 0..3 {
        let raw = format!("From: Max <max@other.org>\r\nTo: niklas@example.com\r\nSubject: Mail {i}\r\nContent-Type: text/html\r\n\r\n<p>Hallo {i}</p>");
        app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.parse().unwrap(), mime: raw.as_bytes(), flags: 0, received: now(), writer: "smtp" }).unwrap();
    }
    let (_, r) = dev.call("Sync", Some(sync_req("0", &inbox, None))).await;
    let key = r.unwrap().path("Collections/Collection").unwrap().text_of("SyncKey").unwrap();
    assert_eq!(key, "1");

    // Window of 2: two adds and MoreAvailable, then the rest.
    let (_, r) = dev.call("Sync", Some(sync_req(&key, &inbox, None))).await;
    let col = r.unwrap().path("Collections/Collection").unwrap().clone();
    assert!(col.has("MoreAvailable"));
    assert_eq!(col.child("AirSync:Commands").unwrap().children_named("AirSync:Add").count(), 2);
    let first = col.path("Commands/Add").unwrap();
    assert!(first.find("Data").unwrap().content().contains("<p>Hallo"));
    let key = col.text_of("SyncKey").unwrap();
    let (_, r) = dev.call("Sync", Some(sync_req(&key, &inbox, None))).await;
    let col = r.unwrap().path("Collections/Collection").unwrap().clone();
    assert!(!col.has("MoreAvailable"));
    let adds: Vec<_> = col.child("AirSync:Commands").unwrap().children_named("AirSync:Add").collect();
    assert_eq!(adds.len(), 1);
    let sid = adds[0].text_of("ServerId").unwrap();
    let key = col.text_of("SyncKey").unwrap();

    // Mark read from the device: not echoed, stored.
    let change = Element::new("AirSync:Commands").with(
        Element::new("AirSync:Change").with_text("AirSync:ServerId", sid.clone()).with(Element::new("AirSync:ApplicationData").with_text("Email:Read", "1")),
    );
    let (_, r) = dev.call("Sync", Some(sync_req(&key, &inbox, Some(change)))).await;
    let col = r.unwrap().path("Collections/Collection").unwrap().clone();
    assert!(col.child("AirSync:Commands").is_none());
    let key = col.text_of("SyncKey").unwrap();
    assert!(app.store.item(super::item_id(&sid).unwrap()).unwrap().unwrap().is_read());

    // Nothing new: empty response.
    let (status, r) = dev.call("Sync", Some(sync_req(&key, &inbox, None))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(r.is_none());

    // Ping sees a new mail.
    let app2 = app.clone();
    let inbox_id: i64 = inbox.parse().unwrap();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        app2.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox_id, mime: b"Subject: neu\r\n\r\nx", flags: 0, received: now(), writer: "smtp" }).unwrap();
    });
    let ping = Element::new("Ping:Ping")
        .with_text("Ping:HeartbeatInterval", "60")
        .with(Element::new("Ping:Folders").with(Element::new("Ping:Folder").with_text("Ping:Id", inbox.clone()).with_text("Ping:Class", "Email")));
    let (_, r) = dev.call("Ping", Some(ping)).await;
    let r = r.unwrap();
    assert_eq!(r.text_of("Status").as_deref(), Some("2"));

    // Calendar: create an event from the device.
    let (_, r) = dev.call("Sync", Some(sync_req("0", &calendar, None))).await;
    let ckey = r.unwrap().path("Collections/Collection").unwrap().text_of("SyncKey").unwrap();
    let add = Element::new("AirSync:Commands").with(
        Element::new("AirSync:Add").with_text("AirSync:ClientId", "c1").with(
            Element::new("AirSync:ApplicationData")
                .with_text("Calendar:TimeZone", crate::tzinfo::eas_blob(chrono_tz::Europe::Berlin))
                .with_text("Calendar:AllDayEvent", "0")
                .with_text("Calendar:StartTime", "20261130T080000Z")
                .with_text("Calendar:EndTime", "20261130T090000Z")
                .with_text("Calendar:Subject", "Zahnarzt")
                .with_text("Calendar:BusyStatus", "2")
                .with_text("Calendar:Reminder", "30"),
        ),
    );
    let (_, r) = dev.call("Sync", Some(sync_req(&ckey, &calendar, Some(add)))).await;
    let col = r.unwrap().path("Collections/Collection").unwrap().clone();
    let resp = col.path("Responses/Add").unwrap();
    assert_eq!(resp.text_of("Status").as_deref(), Some("1"));
    let event_id = super::item_id(&resp.text_of("ServerId").unwrap()).unwrap();
    let e = app.store.item(event_id).unwrap().unwrap().event().unwrap();
    assert_eq!(e.tz, "Europe/Berlin");
    assert_eq!(e.reminder, Some(30));

    // A second device sees the event.
    let mut dev2 = Device { app: app.clone(), id: "dev2", policy: "0".into() };
    dev2.provision().await;
    let (_, _) = dev2.call("FolderSync", Some(Element::new("FolderHierarchy:FolderSync").with_text("FolderHierarchy:SyncKey", "0"))).await;
    let (_, r) = dev2.call("Sync", Some(sync_req("0", &calendar, None))).await;
    let k = r.unwrap().path("Collections/Collection").unwrap().text_of("SyncKey").unwrap();
    let (_, r) = dev2.call("Sync", Some(sync_req(&k, &calendar, None))).await;
    let r = r.unwrap();
    let add = r.path("Collections/Collection/Commands/Add").unwrap();
    assert_eq!(add.find("Calendar:Subject").unwrap().content(), "Zahnarzt");

    // Folder created on the device does not come back with the next FolderSync.
    let create = Element::new("FolderHierarchy:FolderCreate")
        .with_text("FolderHierarchy:SyncKey", hierarchy_key)
        .with_text("FolderHierarchy:ParentId", "0")
        .with_text("FolderHierarchy:DisplayName", "Projekte")
        .with_text("FolderHierarchy:Type", "12");
    let (_, r) = dev.call("FolderCreate", Some(create)).await;
    let r = r.unwrap();
    assert_eq!(r.text_of("Status").as_deref(), Some("1"));
    let (_, r) = dev.call("FolderSync", Some(Element::new("FolderHierarchy:FolderSync").with_text("FolderHierarchy:SyncKey", r.text_of("SyncKey").unwrap()))).await;
    assert_eq!(r.unwrap().path("Changes/Count").unwrap().content(), "0");

    // SendMail with a copy in Sent Items.
    let send = Element::new("ComposeMail:SendMail")
        .with_text("ComposeMail:ClientId", "m1")
        .with_empty("ComposeMail:SaveInSentItems")
        .with(Element::new("ComposeMail:MIME").opaque(b"From: niklas@example.com\r\nTo: someone@other.org\r\nSubject: Hi\r\n\r\nHallo".to_vec()));
    let (status, r) = dev.call("SendMail", Some(send)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(r.is_none());
    assert_eq!(app.store.queue().unwrap().len(), 1);

    // Settings: user information.
    let (_, r) = dev.call("Settings", Some(Element::new("Settings:Settings").with(Element::new("Settings:UserInformation").with(Element::new("Settings:Get"))))).await;
    assert_eq!(r.unwrap().find("PrimarySmtpAddress").unwrap().content(), "niklas@example.com");

    // OPTIONS advertises the versions.
    let auth = base64::engine::general_purpose::STANDARD.encode("niklas@example.com:secret");
    let req = Request::options("/Microsoft-Server-ActiveSync").header("Authorization", format!("Basic {auth}")).body(Body::empty()).unwrap();
    let resp = crate::http::router(app.clone()).oneshot(req).await.unwrap();
    assert!(resp.headers().get("MS-ASProtocolVersions").unwrap().to_str().unwrap().contains("14.1"));
}

/// A phone that fetches a folder in portions gets every message in it, also
/// those that were read or flagged long after they had come.
#[tokio::test]
async fn portions_leave_nothing_out() {
    let (app, user) = App::test();
    let mut dev = Device { app: app.clone(), id: "dev1", policy: "0".into() };
    dev.provision().await;
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap().id;
    let mut ids = Vec::new();
    for i in 0..5 {
        let raw = format!("From: Max <max@other.org>\r\nTo: niklas@example.com\r\nSubject: Mail {i}\r\n\r\nHallo {i}");
        ids.push(app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox, mime: raw.as_bytes(), flags: 0, received: now(), writer: "smtp" }).unwrap());
    }
    // The first one was read after all had come.
    app.store.update_flags(ids[0], crate::model::flags::READ, 0, None, "web").unwrap();
    let inbox = inbox.to_string();
    let (_, r) = dev.call("Sync", Some(sync_req("0", &inbox, None))).await;
    let mut key = r.unwrap().path("Collections/Collection").unwrap().text_of("SyncKey").unwrap();
    let mut told = Vec::new();
    loop {
        let (_, r) = dev.call("Sync", Some(sync_req(&key, &inbox, None))).await;
        let Some(r) = r else { break };
        let col = r.path("Collections/Collection").unwrap().clone();
        key = col.text_of("SyncKey").unwrap();
        for c in col.child("AirSync:Commands").iter().flat_map(|c| c.elements()) {
            told.push(format!("{} {}", c.tag, super::item_id(&c.text_of("ServerId").unwrap()).unwrap()));
        }
        if !col.has("MoreAvailable") {
            break;
        }
    }
    told.sort();
    let mut all: Vec<String> = ids.iter().map(|i| format!("Add {i}")).collect();
    all.sort();
    assert_eq!(told, all);
}

impl Device {
    async fn new(app: &Shared, id: &'static str) -> Device {
        let mut dev = Device { app: app.clone(), id, policy: "0".into() };
        dev.provision().await;
        dev
    }

    /// The answer's status, or that of its only part.
    async fn status(&self, cmd: &str, body: Element) -> String {
        let (code, r) = self.call(cmd, Some(body)).await;
        r.map_or_else(|| code.as_u16().to_string(), |r| r.text_of("Status").unwrap_or_default())
    }

    async fn collection(&self, body: Element) -> Element {
        self.call("Sync", Some(body)).await.1.unwrap().path("Collections/Collection").unwrap().clone()
    }

    async fn first_key(&self, folder: &str) -> String {
        self.collection(sync_req("0", folder, None)).await.text_of("SyncKey").unwrap()
    }
}

fn mail(app: &Shared, folder: i64, subject: &str, size: usize, received: i64) -> i64 {
    let user_id = app.store.folder(folder).unwrap().unwrap().user_id;
    let raw = format!("From: Max <max@other.org>\r\nTo: niklas@example.com\r\nSubject: {subject}\r\n\r\n{}", "Hallo. ".repeat(size / 7));
    app.store.insert_mail(NewMail { user_id, folder_id: folder, mime: raw.as_bytes(), flags: 0, received, writer: "smtp" }).unwrap()
}

fn role(app: &Shared, role: &str) -> i64 {
    let user = app.store.user_by_email("niklas@example.com").unwrap().unwrap();
    app.store.ensure_folder(user.id, role).unwrap().id
}

fn told(collection: &Element) -> Vec<(&'static str, i64)> {
    collection.child("AirSync:Commands").iter().flat_map(|c| c.elements()).map(|c| (c.tag, super::item_id(&c.text_of("ServerId").unwrap()).unwrap())).collect()
}

fn ping_req(folder: &str) -> Element {
    Element::new("Ping:Ping").with_text("Ping:HeartbeatInterval", "60").with(Element::new("Ping:Folders").with(Element::new("Ping:Folder").with_text("Ping:Id", folder).with_text("Ping:Class", "Email")))
}

/// Whether `n` requests still wait for news a while after they began to.
async fn wait<T>(app: &Shared, n: usize, requests: impl std::future::Future<Output = T>) -> bool {
    let settled = async {
        while app.store.listeners() < n {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    };
    tokio::select! { _ = requests => false, _ = settled => true }
}

/// One answer holds so much, also when a phone asks for more or for the same
/// folder again and again.
#[tokio::test]
async fn answers_have_an_end() {
    let (app, _) = App::test();
    let dev = Device::new(&app, "dev1").await;
    let inbox = role(&app, "inbox");
    let ids: Vec<i64> = (0..6).map(|i| mail(&app, inbox, &format!("Mail {i}"), 40_000, now())).collect();
    let inbox = inbox.to_string();
    let mut key = dev.first_key(&inbox).await;
    let mut all = Vec::new();
    loop {
        let one = Element::new("AirSync:Collection")
            .with_text("AirSync:SyncKey", key.clone())
            .with_text("AirSync:CollectionId", inbox.clone())
            .with_text("AirSync:WindowSize", "512")
            .with(Element::new("AirSync:Options").with(Element::new("AirSyncBase:BodyPreference").with_text("AirSyncBase:Type", "1")));
        let many = (0..50).fold(Element::new("AirSync:Collections"), |all, _| all.with(one.clone()));
        let (_, r) = dev.call("Sync", Some(Element::new("AirSync:Sync").with(many))).await;
        let r = r.unwrap();
        assert!(r.encode().len() < 200_000);
        let cols: Vec<&Element> = r.child("AirSync:Collections").unwrap().elements().collect();
        assert_eq!(cols.len(), 1);
        key = cols[0].text_of("SyncKey").unwrap();
        all.extend(told(cols[0]));
        if !cols[0].has("MoreAvailable") {
            break;
        }
    }
    assert_eq!(all, ids.iter().map(|i| ("Add", *i)).collect::<Vec<_>>());
}

/// A phone that hasn't heard yet that a message was moved elsewhere doesn't
/// change or delete it there.
#[tokio::test]
async fn a_moved_message_is_left_alone() {
    let (app, user) = App::test();
    let dev = Device::new(&app, "dev1").await;
    let inbox = role(&app, "inbox");
    let kept = app.store.create_folder(user.id, None, "Projekt", crate::model::FolderClass::Mail, "web").unwrap().id;
    let id = mail(&app, inbox, "Vertrag", 100, now());
    let key = dev.first_key(&inbox.to_string()).await;
    let col = dev.collection(sync_req(&key, &inbox.to_string(), None)).await;
    assert_eq!(told(&col), [("Add", id)]);
    app.store.move_item(id, kept, "web").unwrap();
    let sid = super::server_id(inbox, id);
    let commands = Element::new("AirSync:Commands")
        .with(Element::new("AirSync:Change").with_text("AirSync:ServerId", sid.clone()).with(Element::new("AirSync:ApplicationData").with_text("Email:Read", "1")))
        .with(Element::new("AirSync:Fetch").with_text("AirSync:ServerId", sid.clone()))
        .with(Element::new("AirSync:Delete").with_text("AirSync:ServerId", sid));
    let col = dev.collection(sync_req(&col.text_of("SyncKey").unwrap(), &inbox.to_string(), Some(commands))).await;
    let answers: Vec<(&str, Option<String>)> = col.child("AirSync:Responses").unwrap().elements().map(|r| (r.tag, r.text_of("Status"))).collect();
    assert_eq!(answers, [("Change", Some("8".into())), ("Fetch", Some("8".into()))]);
    assert_eq!(told(&col), [("Delete", id)]);
    let item = app.store.item(id).unwrap().unwrap();
    assert_eq!((item.folder_id, item.flags), (kept, 0));
}

/// A phone that an administrator wants wiped gets nothing but that order,
/// and nothing at all once it says it has done it.
#[tokio::test]
async fn a_wiped_phone_stays_out() {
    let (app, user) = App::test();
    let dev = Device::new(&app, "dev1").await;
    let inbox = role(&app, "inbox").to_string();
    let key = dev.first_key(&inbox).await;
    let wiped = || Element::new("Provision:Provision").with(Element::new("Provision:RemoteWipe").with_text("Provision:Status", "1"));
    // It says so by itself: nobody asked.
    dev.status("Provision", wiped()).await;
    assert_eq!(app.store.device(user.id, "dev1").unwrap().unwrap().wipe, 0);
    app.store.set_wipe(user.id, "dev1", 1).unwrap();
    assert_eq!(dev.status("Ping", ping_req(&inbox)).await, "142");
    assert_eq!(dev.status("Sync", sync_req(&key, &inbox, None)).await, "142");
    let (_, r) = dev.call("GetAttachment&AttachmentName=1:0", None).await;
    assert_eq!(r.unwrap().text_of("Status").as_deref(), Some("142"));
    let (_, r) = dev.call("Provision", Some(Element::new("Provision:Provision"))).await;
    assert!(r.unwrap().has("RemoteWipe"));
    // Not by the account itself: it would be a new device then, that may sync.
    let remove = || {
        let session = app.store.create_session_from(user.id, 60, &crate::store::SessionOrigin { kind: "web".into(), ..Default::default() }).unwrap();
        let req = Request::post("/mail/api/security/device/remove").header("Cookie", format!("ondura_webmail={session}")).header("X-Ondura-Mail", "1").body(Body::from(r#"{"deviceId":"dev1"}"#)).unwrap();
        async { crate::http::router(app.clone()).oneshot(req).await.unwrap().status() }
    };
    assert_eq!(remove().await, StatusCode::FORBIDDEN);
    assert_eq!(dev.status("Provision", wiped()).await, "1");
    assert_eq!(app.store.device(user.id, "dev1").unwrap().unwrap().wipe, 2);
    for (cmd, body) in [("Provision", Element::new("Provision:Provision")), ("Sync", sync_req(&key, &inbox, None)), ("Ping", ping_req(&inbox))] {
        assert_eq!(dev.call(cmd, Some(body)).await.0, StatusCode::FORBIDDEN, "{cmd}");
    }
    assert_eq!(remove().await, StatusCode::FORBIDDEN);
    app.store.remove_device(user.id, "dev1").unwrap();
    Device::new(&app, "dev1").await;
    assert_eq!(remove().await, StatusCode::OK);
}

/// A phone that waits for news ends doing so when it may not have them any
/// more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_ends_with_the_right_to_it() {
    let (app, user) = App::test();
    let inbox = role(&app, "inbox").to_string();
    let block = |id: &str| app.store.set_blocked(user.id, id, true).unwrap();
    let wipe = |id: &str| app.store.set_wipe(user.id, id, 1).unwrap();
    let password = |_: &str| app.store.set_password(user.id, "another").unwrap();
    for (id, end) in [("dev1", &block as &dyn Fn(&str)), ("dev2", &wipe), ("dev3", &password)] {
        let dev = Device::new(&app, id).await;
        let key = dev.first_key(&inbox).await;
        let mut sync = sync_req(&key, &inbox, None);
        sync.push_text("AirSync:HeartbeatInterval", "60");
        let mut both = Box::pin(async { tokio::join!(dev.call("Ping", Some(ping_req(&inbox))), dev.call("Sync", Some(sync))) });
        assert!(wait(&app, 2, &mut both).await, "{id}");
        end(id);
        let (ping, sync) = tokio::time::timeout(std::time::Duration::from_secs(10), both).await.expect(id);
        assert_eq!(ping.1.unwrap().text_of("Status").as_deref(), Some("1"));
        assert!(sync.1.is_none());
    }
}

/// Mail the phone doesn't want (older than its filter) is news for it once,
/// not every time it asks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_filter_leaves_out_is_news_once() {
    let (app, _) = App::test();
    let dev = Device::new(&app, "dev1").await;
    let inbox = role(&app, "inbox");
    let name = inbox.to_string();
    let request = |key: &str| {
        let filter = Element::new("AirSync:Options").with_text("AirSync:FilterType", "1");
        Element::new("AirSync:Sync").with(Element::new("AirSync:Collections").with(Element::new("AirSync:Collection").with_text("AirSync:SyncKey", key).with_text("AirSync:CollectionId", name.clone()).with(filter)))
    };
    let key = dev.first_key(&name).await;
    mail(&app, inbox, "Alt", 100, now() - 5 * 86_400);
    assert_eq!(dev.status("Ping", ping_req(&name)).await, "2");
    assert!(dev.call("Sync", Some(request(&key))).await.1.is_none());
    assert!(wait(&app, 1, dev.call("Ping", Some(ping_req(&name)))).await);
    // The key it has still goes, and what it does want comes.
    let new = mail(&app, inbox, "Neu", 100, now());
    let col = dev.collection(request(&key)).await;
    assert_eq!(told(&col), [("Add", new)]);
}

/// A phone that only sends its own changes hears of the others later.
#[tokio::test]
async fn news_not_asked_for_come_later() {
    let (app, _) = App::test();
    let dev = Device::new(&app, "dev1").await;
    let inbox = role(&app, "inbox");
    let name = inbox.to_string();
    let key = dev.first_key(&name).await;
    let id = mail(&app, inbox, "Neu", 100, now());
    let own = Element::new("AirSync:Commands").with(Element::new("AirSync:Fetch").with_text("AirSync:ServerId", super::server_id(inbox, id)));
    let quiet = Element::new("AirSync:Collection").with_text("AirSync:SyncKey", key).with_text("AirSync:CollectionId", name.clone()).with_text("AirSync:GetChanges", "0").with(own);
    let col = dev.collection(Element::new("AirSync:Sync").with(Element::new("AirSync:Collections").with(quiet))).await;
    assert!(told(&col).is_empty());
    let col = dev.collection(sync_req(&col.text_of("SyncKey").unwrap(), &name, None)).await;
    assert_eq!(told(&col), [("Add", id)]);
}

/// Every command takes so many things at once, as the protocol has it.
#[tokio::test]
async fn requests_have_limits() {
    let (app, _) = App::test();
    let dev = Device::new(&app, "dev1").await;
    let inbox = role(&app, "inbox").to_string();
    let many = |parent: Element, n: usize, child: Element| (0..n).fold(parent, |p, _| p.with(child.clone()));
    let collection = || Element::new("AirSync:Collection").with_text("AirSync:SyncKey", "1").with_text("AirSync:CollectionId", inbox.clone());
    let sync = |cols: Element| Element::new("AirSync:Sync").with(cols);
    assert_eq!(dev.status("Sync", sync(many(Element::new("AirSync:Collections"), 1001, collection()))).await, "15");
    let commands = many(Element::new("AirSync:Commands"), 1001, Element::new("AirSync:Fetch").with_text("AirSync:ServerId", "1:1"));
    assert_eq!(dev.status("Sync", sync(Element::new("AirSync:Collections").with(collection().with(commands)))).await, "4");
    let folders = many(Element::new("Ping:Folders"), 1001, Element::new("Ping:Folder").with_text("Ping:Id", inbox.clone()));
    assert_eq!(dev.status("Ping", Element::new("Ping:Ping").with_text("Ping:HeartbeatInterval", "60").with(folders)).await, "6");
    let estimate = many(Element::new("GetItemEstimate:Collections"), 1001, Element::new("GetItemEstimate:Collection"));
    assert_eq!(dev.status("GetItemEstimate", Element::new("GetItemEstimate:GetItemEstimate").with(estimate)).await, "103");
    for (cmd, root, child, most, status) in [
        ("MoveItems", "Move:Moves", "Move:Move", 1000, "103"),
        ("ItemOperations", "ItemOperations:ItemOperations", "ItemOperations:Fetch", 100, "11"),
        ("MeetingResponse", "MeetingResponse:MeetingResponse", "MeetingResponse:Request", 100, "103"),
        ("ResolveRecipients", "ResolveRecipients:ResolveRecipients", "ResolveRecipients:To", 101, "5"),
    ] {
        assert_eq!(dev.status(cmd, many(Element::new(root), most + 1, Element::new(child))).await, status, "{cmd}");
        assert_ne!(dev.status(cmd, many(Element::new(root), most, Element::new(child))).await, status, "{cmd}");
    }
    // A device names itself, with so many characters.
    let long: &'static str = Box::leak("x".repeat(101).into_boxed_str());
    let dev = Device { app: app.clone(), id: long, policy: "0".into() };
    assert_eq!(dev.call("Provision", Some(Element::new("Provision:Provision"))).await.0, StatusCode::BAD_REQUEST);
}

/// Attachments and messages fetched one by one.
#[tokio::test]
async fn fetches_share_the_room_for_an_answer() {
    let (app, user) = App::test();
    let dev = Device::new(&app, "dev1").await;
    let inbox = role(&app, "inbox");
    let data = base64::engine::general_purpose::STANDARD.encode(vec![7u8; 80_000]);
    let raw = format!("From: a@b.de\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\n\r\nHallo\r\n--x\r\nContent-Type: image/png\r\nContent-Disposition: attachment; filename=a.png\r\nContent-Transfer-Encoding: base64\r\n\r\n{data}\r\n--x--\r\n");
    let id = app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox, mime: raw.as_bytes(), flags: 0, received: now(), writer: "smtp" }).unwrap();
    let file = |index: &str| Element::new("ItemOperations:Fetch").with_text("AirSyncBase:FileReference", format!("{inbox}:{id}:{index}"));
    let message = |id: i64| Element::new("ItemOperations:Fetch").with_text("AirSync:ServerId", format!("{inbox}:{id}"));
    let statuses = async |ops: Vec<Element>| {
        let (_, r) = dev.call("ItemOperations", Some(ops.into_iter().fold(Element::new("ItemOperations:ItemOperations"), |r, o| r.with(o)))).await;
        r.unwrap().child("ItemOperations:Response").unwrap().elements().map(|f| f.text_of("Status").unwrap()).collect::<Vec<_>>()
    };
    assert_eq!(statuses(vec![file("9"), message(id + 50), file("0"), file("0"), message(id)]).await, ["15", "6", "1", "11", "11"]);
    assert_eq!(statuses(vec![message(id), file("0")]).await, ["1", "1"]);
    // Somebody else's isn't there.
    let anna = app.store.create_user("anna@example.com", "Anna", "secret", "user").unwrap();
    let hers = mail(&app, app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap().id, "Geheim", 100, now());
    assert_eq!(statuses(vec![message(hers)]).await, ["6"]);
}

/// Searches give the results in ranges, and only messages.
#[tokio::test]
async fn search_in_ranges() {
    let (app, user) = App::test();
    let dev = Device::new(&app, "dev1").await;
    let inbox = role(&app, "inbox");
    let ids: Vec<i64> = (0..3).map(|i| mail(&app, inbox, &format!("Angebot {i}"), 100, now() + i)).collect();
    app.store.insert_pim(user.id, role(&app, "notes"), crate::model::ItemKind::Note, r#"{"subject":"Angebot"}"#, None, "web").unwrap();
    let search = async |range: &str, text: &str| {
        let query = Element::new("Search:Query").with(Element::new("Search:And").with_text("Search:FreeText", text));
        let store = Element::new("Search:Store").with_text("Search:Name", "Mailbox").with(query).with(Element::new("Search:Options").with_text("Search:Range", range));
        let r = dev.call("Search", Some(Element::new("Search:Search").with(store))).await.1.unwrap();
        let s = r.path("Response/Store").unwrap();
        let found: Vec<i64> = s.children_named("Search:Result").filter_map(|r| super::item_id(&r.text_of("LongId")?)).collect();
        (found, s.text_of("Range"), s.text_of("Total").unwrap())
    };
    assert_eq!(search("0-1", "Angebot").await, (vec![ids[2], ids[1]], Some("0-1".into()), "3".into()));
    assert_eq!(search("2-99", "Angebot").await, (vec![ids[0]], Some("2-2".into()), "3".into()));
    assert_eq!(search("0-18446744073709551615", "Angebot").await.0.len(), 3);
    assert_eq!(search("7-9", "Angebot").await, (vec![], None, "3".into()));
    assert_eq!(search("9-7", "Rechnung").await, (vec![], None, "0".into()));
}

/// The server says what it thinks of a certificate, not that all are good.
/// While the database can't answer, a phone hears that it should come back,
/// not that something is gone or empty.
#[tokio::test]
async fn a_phone_comes_back_when_the_database_is_away() {
    let (app, _user) = App::test();
    let dev = Device::new(&app, "away1").await;
    let inbox = role(&app, "inbox");
    let id = mail(&app, inbox, "Da", 100, now());
    let folder = inbox.to_string();
    let key = dev.first_key(&folder).await;
    let item = |id: i64| Element::new("ItemOperations:Fetch").with_text("ItemOperations:Store", "Mailbox").with_text("AirSync:CollectionId", &folder).with_text("AirSync:ServerId", format!("{inbox}:{id}"));
    let requests = || {
        [
            ("Sync", sync_req(&key, &folder, None)),
            ("FolderSync", Element::new("FolderHierarchy:FolderSync").with_text("FolderHierarchy:SyncKey", "0")),
            ("GetItemEstimate", Element::new("GetItemEstimate:GetItemEstimate").with(Element::new("GetItemEstimate:Collections").with(Element::new("GetItemEstimate:Collection").with_text("AirSync:SyncKey", &key).with_text("GetItemEstimate:CollectionId", &folder)))),
            ("ItemOperations", Element::new("ItemOperations:ItemOperations").with(item(id))),
        ]
    };
    for (table, commands) in [("folders", vec!["Sync", "FolderSync", "GetItemEstimate", "ItemOperations"]), ("items", vec!["Sync", "ItemOperations"])] {
        for (cmd, body) in requests().into_iter().filter(|(c, _)| commands.contains(c)) {
            let away = app.store.take_away(table);
            let (status, answer) = dev.call(cmd, Some(body)).await;
            drop(away);
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{table} {cmd}: {answer:?}");
        }
    }
    let c = dev.collection(sync_req(&key, &folder, None)).await;
    assert_eq!(told(&c), [("Add", id)]);
}

/// A message that is gone can't be forwarded: going out without it, it would
/// say nothing.
#[tokio::test]
async fn what_is_gone_is_not_forwarded() {
    let (app, _user) = App::test();
    let dev = Device::new(&app, "forward1").await;
    let inbox = role(&app, "inbox");
    let id = mail(&app, inbox, "Weiter", 100, now());
    let forward = |id: i64| {
        let text = "From: niklas@example.com\r\nTo: max@other.org\r\nSubject: Fwd: Weiter\r\nMessage-ID: <f@x>\r\n\r\nzur Info";
        Element::new("ComposeMail:SmartForward")
            .with_text("ComposeMail:ClientId", "c1")
            .with(Element::new("ComposeMail:SaveInSentItems"))
            .with(Element::new("ComposeMail:Source").with_text("ComposeMail:FolderId", inbox.to_string()).with_text("ComposeMail:ItemId", format!("{inbox}:{id}")))
            .with(Element::new("ComposeMail:MIME").opaque(text.as_bytes().to_vec()))
    };
    let sent = role(&app, "sentitems");
    let (status, answer) = dev.call("SmartForward", Some(forward(id + 1000))).await;
    assert_eq!((status, answer.unwrap().text_of("Status").as_deref()), (StatusCode::OK, Some("150")));
    assert!(app.store.items(sent, 0, 10).unwrap().is_empty());
    let (status, answer) = dev.call("SmartForward", Some(forward(id))).await;
    assert_eq!((status, answer.is_none()), (StatusCode::OK, true));
    assert_eq!(app.store.items(sent, 0, 10).unwrap().len(), 1);
}

#[tokio::test]
async fn certificates_are_checked() {
    use crate::smime::{Cert, Trust, crl::Crl, testdata};
    let (app, _) = App::test();
    let dev = Device::new(&app, "dev1").await;
    let check = async |certs: &[&Cert], chain: &[&Cert], strict: bool| {
        let list = |name: &str, certs: &[&Cert]| certs.iter().fold(Element::new(name), |l, c| l.with_text("ValidateCert:Certificate", base64::engine::general_purpose::STANDARD.encode(&c.der)));
        let mut req = Element::new("ValidateCert:ValidateCert").with(list("ValidateCert:CertificateChain", chain)).with(list("ValidateCert:Certificates", certs));
        if strict {
            req.push_text("ValidateCert:CheckCRL", "1");
        }
        let r = dev.call("ValidateCert", Some(req)).await.1.unwrap();
        assert_eq!(r.text_of("Status").as_deref(), Some(if certs.is_empty() || certs.len() > 100 { "2" } else { "1" }));
        r.children_named("ValidateCert:Certificate").map(|c| c.text_of("Status").unwrap()).collect::<Vec<_>>()
    };
    let root = testdata::draft("Wurzel", "Wurzel").ca(None).sign();
    let between = testdata::draft("Zwischenstelle", "Wurzel").ca(None).sign();
    let max = testdata::draft("Max", "Zwischenstelle").mail(&["max@other.org"]).sign();
    let old = {
        let mut d = testdata::draft("Max", "Zwischenstelle").mail(&["max@other.org"]);
        d.until = now() - 86_400;
        d.sign()
    };
    let server = testdata::draft("www", "Zwischenstelle").purpose("1.3.6.1.5.5.7.3.1").sign();
    // An ordinary certificate can't issue others.
    let forged = testdata::draft("Chef", "Max").mail(&["chef@example.com"]).sign();
    let all = [&max, &old, &server, &forged];
    assert_eq!(check(&all, &[&between, &max], false).await, ["4", "7", "6", "4"]);
    app.store.add_smime_roots(&root.der).unwrap();
    assert_eq!(check(&all, &[&between, &max], false).await, ["1", "7", "6", "4"]);
    assert_eq!(check(&[&max, &root], &[], false).await, ["4", "1"]);
    // Whether it was revoked can't be known: it names no list.
    assert_eq!(check(&[&max], &[&between], true).await, ["16"]);
    assert!(check(&[], &[], false).await.is_empty());
    assert!(check(&vec![&max; 101], &[], false).await.is_empty());
    let broken = Element::new("ValidateCert:ValidateCert").with(Element::new("ValidateCert:Certificates").with_text("ValidateCert:Certificate", "AAAA"));
    assert_eq!(dev.call("ValidateCert", Some(broken)).await.1.unwrap().path("Certificate/Status").unwrap().content(), "10");

    // One with a list, which isn't there yet, is, and names it.
    app.store.add_smime_roots(&testdata::root_der()).unwrap();
    let int = Cert::parse(&testdata::intermediate_der()).unwrap();
    let roots = app.store.smime_root_certs();
    let signed = crate::smime::unwrap(testdata::REVOKABLE_SIGNED.replace('\n', "\r\n").as_bytes(), &Vec::new, &Trust::roots(&roots));
    let rev = signed.sender.unwrap().cert;
    assert_eq!(check(&[&rev], &[&int], false).await, ["1"]);
    assert_eq!(check(&[&rev], &[&int], true).await, ["16"]);
    let url = rev.crl_urls[0].clone();
    for (list, answer) in [(testdata::crl_good(), "1"), (testdata::crl_revoked(), "13")] {
        app.store.want_smime_crls(std::slice::from_ref(&url)).unwrap();
        app.store.save_smime_crl(&url, &list, &Crl::parse(&list).unwrap()).unwrap();
        assert_eq!(check(&[&rev], &[&int], true).await, [answer]);
    }
}
