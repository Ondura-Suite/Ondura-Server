//! EWS tests through the HTTP router, using the request shapes of Ondura Mail.

use axum::body::Body;
use axum::http::Request;
use base64::Engine;
use tower::ServiceExt;

use crate::app::{App, Shared};
use crate::xml::Node;

async fn call(app: &Shared, body: &str) -> Node {
    let auth = base64::engine::general_purpose::STANDARD.encode("niklas@example.com:secret");
    let soap = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types" xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><soap:Header><t:RequestServerVersion Version="Exchange2013_SP1"/></soap:Header><soap:Body>{body}</soap:Body></soap:Envelope>"#
    );
    let req = Request::post("/EWS/Exchange.asmx").header("Authorization", format!("Basic {auth}")).header("Content-Type", "text/xml").body(Body::from(soap)).unwrap();
    let resp = crate::http::router(app.clone()).oneshot(req).await.unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();
    assert!(!text.contains("ResponseClass=\"Error\"") || body.contains("expect-error"), "{text}");
    Node::parse(&text).unwrap()
}

fn all<'a>(n: &'a Node, name: &str) -> Vec<&'a Node> {
    let mut v = Vec::new();
    n.find_all(name, &mut v);
    v
}

#[tokio::test]
async fn ondura_mail_requests() {
    let (app, _) = App::test();
    // Account test and well-known folders.
    let doc = call(&app, r#"<m:GetFolder><m:FolderShape><t:BaseShape>IdOnly</t:BaseShape></m:FolderShape><m:FolderIds><t:DistinguishedFolderId Id="msgfolderroot"/><t:DistinguishedFolderId Id="inbox"/><t:DistinguishedFolderId Id="sentitems"/></m:FolderIds></m:GetFolder>"#).await;
    let ids: Vec<String> = all(&doc, "FolderId").iter().map(|f| f.attr("Id").unwrap().to_string()).collect();
    assert_eq!(ids.len(), 3);
    let inbox = ids[1].clone();

    let doc = call(&app, r#"<m:FindFolder Traversal="Deep"><m:FolderShape><t:BaseShape>Default</t:BaseShape><t:AdditionalProperties><t:FieldURI FieldURI="folder:ParentFolderId"/><t:FieldURI FieldURI="folder:FolderClass"/></t:AdditionalProperties></m:FolderShape><m:ParentFolderIds><t:DistinguishedFolderId Id="msgfolderroot"/></m:ParentFolderIds></m:FindFolder>"#).await;
    assert!(all(&doc, "Folder").len() >= 6);
    assert_eq!(all(&doc, "CalendarFolder").len(), 1);
    assert_eq!(all(&doc, "ContactsFolder").len(), 1);

    // Import a message (like import_message), then sync it.
    let mime = base64::engine::general_purpose::STANDARD.encode("From: Max <max@other.org>\r\nTo: niklas@example.com\r\nSubject: Angebot\r\nContent-Type: text/plain\r\n\r\nHallo Niklas");
    call(&app, &format!(r#"<m:CreateItem MessageDisposition="SaveOnly"><m:SavedItemFolderId><t:FolderId Id="{inbox}"/></m:SavedItemFolderId><m:Items><t:Message><t:MimeContent CharacterSet="UTF-8">{mime}</t:MimeContent><t:ExtendedProperty><t:ExtendedFieldURI PropertyTag="3591" PropertyType="Integer"/><t:Value>0</t:Value></t:ExtendedProperty></t:Message></m:Items></m:CreateItem>"#)).await;
    let props = r#"<t:AdditionalProperties><t:FieldURI FieldURI="item:Subject"/><t:FieldURI FieldURI="message:From"/><t:FieldURI FieldURI="message:IsRead"/><t:FieldURI FieldURI="item:Preview"/><t:FieldURI FieldURI="item:Flag"/><t:FieldURI FieldURI="item:Categories"/></t:AdditionalProperties>"#;
    let doc = call(&app, &format!(r#"<m:SyncFolderItems><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>{props}</m:ItemShape><m:SyncFolderId><t:FolderId Id="{inbox}"/></m:SyncFolderId><m:MaxChangesReturned>512</m:MaxChangesReturned></m:SyncFolderItems>"#)).await;
    let create = doc.find("Create").unwrap();
    assert_eq!(create.find("Subject").unwrap().text, "Angebot");
    assert_eq!(create.find("IsRead").unwrap().text, "false");
    assert_eq!(create.find("Preview").unwrap().text, "Hallo Niklas");
    let item_id = create.find("ItemId").unwrap().attr("Id").unwrap().to_string();
    let state = doc.find("SyncState").unwrap().text.clone();

    // Flags, then incremental sync sees an update.
    call(&app, &format!(r#"<m:UpdateItem MessageDisposition="SaveOnly" ConflictResolution="AlwaysOverwrite"><m:ItemChanges><t:ItemChange><t:ItemId Id="{item_id}"/><t:Updates><t:SetItemField><t:FieldURI FieldURI="message:IsRead"/><t:Message><t:IsRead>true</t:IsRead></t:Message></t:SetItemField><t:SetItemField><t:FieldURI FieldURI="item:Flag"/><t:Message><t:Flag><t:FlagStatus>Flagged</t:FlagStatus></t:Flag></t:Message></t:SetItemField></t:Updates></t:ItemChange></m:ItemChanges></m:UpdateItem>"#)).await;
    let doc = call(&app, &format!(r#"<m:SyncFolderItems><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>{props}</m:ItemShape><m:SyncFolderId><t:FolderId Id="{inbox}"/></m:SyncFolderId><m:SyncState>{state}</m:SyncState><m:MaxChangesReturned>512</m:MaxChangesReturned></m:SyncFolderItems>"#)).await;
    let update = doc.find("Update").unwrap();
    assert_eq!(update.find("IsRead").unwrap().text, "true");
    assert_eq!(update.find("FlagStatus").unwrap().text, "Flagged");

    // MIME body.
    let doc = call(&app, &format!(r#"<m:GetItem><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape><t:IncludeMimeContent>true</t:IncludeMimeContent></m:ItemShape><m:ItemIds><t:ItemId Id="{item_id}"/></m:ItemIds></m:GetItem>"#)).await;
    let mime_back = base64::engine::general_purpose::STANDARD.decode(doc.find("MimeContent").unwrap().text.trim()).unwrap();
    assert!(String::from_utf8_lossy(&mime_back).contains("Hallo Niklas"));

    // Search.
    let doc = call(&app, &format!(r#"<m:FindItem Traversal="Shallow"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>{props}<t:FieldURI FieldURI="item:ParentFolderId"/></m:ItemShape><m:IndexedPageItemView MaxEntriesReturned="10" Offset="0" BasePoint="Beginning"/><m:SortOrder><t:FieldOrder Order="Descending"><t:FieldURI FieldURI="item:DateTimeReceived"/></t:FieldOrder></m:SortOrder><m:ParentFolderIds><t:DistinguishedFolderId Id="inbox"/><t:DistinguishedFolderId Id="sentitems"/></m:ParentFolderIds><m:QueryString>Angebot</m:QueryString></m:FindItem>"#)).await;
    assert_eq!(all(&doc, "Message").len(), 1);

    // Weekly series in the calendar, viewed via CalendarView, one occurrence moved.
    let doc = call(&app, r#"<m:CreateItem SendMeetingInvitations="SendToNone"><m:SavedItemFolderId><t:DistinguishedFolderId Id="calendar"/></m:SavedItemFolderId><m:Items><t:CalendarItem><t:Subject>Jour fixe</t:Subject><t:Body BodyType="Text">Agenda</t:Body><t:ReminderIsSet>true</t:ReminderIsSet><t:ReminderMinutesBeforeStart>10</t:ReminderMinutesBeforeStart><t:Start>2026-11-16T08:00:00Z</t:Start><t:End>2026-11-16T09:00:00Z</t:End><t:IsAllDayEvent>false</t:IsAllDayEvent><t:LegacyFreeBusyStatus>Busy</t:LegacyFreeBusyStatus><t:Location>Raum 2</t:Location><t:Recurrence><t:WeeklyRecurrence><t:Interval>1</t:Interval><t:DaysOfWeek>Monday</t:DaysOfWeek></t:WeeklyRecurrence><t:NumberedRecurrence><t:StartDate>2026-11-16</t:StartDate><t:NumberOfOccurrences>4</t:NumberOfOccurrences></t:NumberedRecurrence></t:Recurrence></t:CalendarItem></m:Items></m:CreateItem>"#).await;
    assert!(doc.find("ItemId").is_some());
    let cal = |doc: &Node| all(doc, "CalendarItem").iter().map(|c| (c.find("ItemId").unwrap().attr("Id").unwrap().to_string(), c.find("Start").unwrap().text.clone(), c.find("CalendarItemType").unwrap().text.clone())).collect::<Vec<_>>();
    let view = r#"<m:FindItem Traversal="Shallow"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape><t:AdditionalProperties><t:FieldURI FieldURI="item:Subject"/><t:FieldURI FieldURI="calendar:Start"/><t:FieldURI FieldURI="calendar:End"/><t:FieldURI FieldURI="calendar:CalendarItemType"/><t:FieldURI FieldURI="item:ReminderMinutesBeforeStart"/></t:AdditionalProperties></m:ItemShape><m:CalendarView MaxEntriesReturned="1000" StartDate="2026-11-01T00:00:00Z" EndDate="2026-12-31T00:00:00Z"/><m:ParentFolderIds><t:DistinguishedFolderId Id="calendar"/></m:ParentFolderIds></m:FindItem>"#;
    let doc = call(&app, view).await;
    let occ = cal(&doc);
    assert_eq!(occ.len(), 4);
    assert_eq!(occ[0].2, "Occurrence");
    let second = occ[1].0.clone();
    call(&app, &format!(r#"<m:UpdateItem ConflictResolution="AlwaysOverwrite" SendMeetingInvitationsOrCancellations="SendToNone"><m:ItemChanges><t:ItemChange><t:ItemId Id="{second}"/><t:Updates><t:SetItemField><t:FieldURI FieldURI="calendar:Start"/><t:CalendarItem><t:Start>2026-11-23T13:00:00Z</t:Start></t:CalendarItem></t:SetItemField><t:SetItemField><t:FieldURI FieldURI="calendar:End"/><t:CalendarItem><t:End>2026-11-23T14:00:00Z</t:End></t:CalendarItem></t:SetItemField></t:Updates></t:ItemChange></m:ItemChanges></m:UpdateItem>"#)).await;
    let occ = cal(&call(&app, view).await);
    assert_eq!(occ[1].1, "2026-11-23T13:00:00Z");
    assert_eq!(occ[1].2, "Exception");
    // Delete the third occurrence.
    call(&app, &format!(r#"<m:DeleteItem DeleteType="MoveToDeletedItems" SendMeetingCancellations="SendToNone"><m:ItemIds><t:ItemId Id="{}"/></m:ItemIds></m:DeleteItem>"#, occ[2].0)).await;
    assert_eq!(cal(&call(&app, view).await).len(), 3);
    // Master start via RecurringMasterItemId.
    let doc = call(&app, &format!(r#"<m:GetItem><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape><t:AdditionalProperties><t:FieldURI FieldURI="calendar:Start"/></t:AdditionalProperties></m:ItemShape><m:ItemIds><t:RecurringMasterItemId OccurrenceId="{}"/></m:ItemIds></m:GetItem>"#, occ[0].0)).await;
    assert_eq!(doc.find("Start").unwrap().text, "2026-11-16T08:00:00Z");

    // Contacts like Ondura creates them; read back with AllProperties.
    call(&app, r#"<m:CreateItem><m:SavedItemFolderId><t:DistinguishedFolderId Id="contacts"/></m:SavedItemFolderId><m:Items><t:Contact><t:Body BodyType="Text">Notiz</t:Body><t:FileAs>Max Becker</t:FileAs><t:DisplayName>Max Becker</t:DisplayName><t:GivenName>Max</t:GivenName><t:EmailAddresses><t:Entry Key="EmailAddress1">max@other.org</t:Entry></t:EmailAddresses><t:PhysicalAddresses><t:Entry Key="Business"><t:Street>Hauptstr. 1</t:Street><t:City>Homburg</t:City></t:Entry></t:PhysicalAddresses><t:PhoneNumbers><t:Entry Key="MobilePhone">0170 1</t:Entry></t:PhoneNumbers><t:Birthday>1990-05-01T11:59:00Z</t:Birthday><t:Surname>Becker</t:Surname></t:Contact></m:Items></m:CreateItem>"#).await;
    let doc = call(&app, r#"<m:FindItem Traversal="Shallow"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape></m:ItemShape><m:IndexedPageItemView MaxEntriesReturned="2000" Offset="0" BasePoint="Beginning"/><m:ParentFolderIds><t:DistinguishedFolderId Id="contacts"/></m:ParentFolderIds></m:FindItem>"#).await;
    let cid = doc.find("ItemId").unwrap().attr("Id").unwrap().to_string();
    let doc = call(&app, &format!(r#"<m:GetItem><m:ItemShape><t:BaseShape>AllProperties</t:BaseShape><t:BodyType>Text</t:BodyType></m:ItemShape><m:ItemIds><t:ItemId Id="{cid}"/></m:ItemIds></m:GetItem>"#)).await;
    let c = doc.find("Contact").unwrap();
    assert_eq!(c.find("Surname").unwrap().text, "Becker");
    assert_eq!(c.find("City").unwrap().text, "Homburg");
    assert_eq!(c.child("Body").unwrap().text, "Notiz");
    assert_eq!(c.find("Birthday").unwrap().text, "1990-05-01T11:59:00Z");

    // Out of office round trip.
    call(&app, r#"<m:SetUserOofSettingsRequest><t:Mailbox><t:Address>niklas@example.com</t:Address></t:Mailbox><t:UserOofSettings><t:OofState>Enabled</t:OofState><t:ExternalAudience>All</t:ExternalAudience><t:Duration><t:StartTime>2026-12-20T08:00:00Z</t:StartTime><t:EndTime>2027-01-06T17:00:00Z</t:EndTime></t:Duration><t:InternalReply><t:Message>Urlaub</t:Message></t:InternalReply><t:ExternalReply><t:Message>Away</t:Message></t:ExternalReply></t:UserOofSettings></m:SetUserOofSettingsRequest>"#).await;
    let doc = call(&app, r#"<m:GetUserOofSettingsRequest><t:Mailbox><t:Address>niklas@example.com</t:Address></t:Mailbox></m:GetUserOofSettingsRequest>"#).await;
    assert_eq!(doc.find("OofState").unwrap().text, "Enabled");

    // Free/busy in UTC like Ondura asks.
    let tz = r#"<t:TimeZone><t:Bias>0</t:Bias><t:StandardTime><t:Bias>0</t:Bias><t:Time>00:00:00</t:Time><t:DayOrder>1</t:DayOrder><t:Month>1</t:Month><t:DayOfWeek>Sunday</t:DayOfWeek></t:StandardTime><t:DaylightTime><t:Bias>0</t:Bias><t:Time>00:00:00</t:Time><t:DayOrder>1</t:DayOrder><t:Month>1</t:Month><t:DayOfWeek>Sunday</t:DayOfWeek></t:DaylightTime></t:TimeZone>"#;
    let doc = call(&app, &format!(r#"<m:GetUserAvailabilityRequest>{tz}<m:MailboxDataArray><t:MailboxData><t:Email><t:Address>niklas@example.com</t:Address></t:Email><t:AttendeeType>Required</t:AttendeeType><t:ExcludeConflicts>false</t:ExcludeConflicts></t:MailboxData></m:MailboxDataArray><t:FreeBusyViewOptions><t:TimeWindow><t:StartTime>2026-11-16T00:00:00</t:StartTime><t:EndTime>2026-11-17T00:00:00</t:EndTime></t:TimeWindow><t:MergedFreeBusyIntervalInMinutes>30</t:MergedFreeBusyIntervalInMinutes><t:RequestedView>Detailed</t:RequestedView></t:FreeBusyViewOptions></m:GetUserAvailabilityRequest>"#)).await;
    let ev = doc.find("CalendarEvent").unwrap();
    assert_eq!(ev.text_of("StartTime"), Some("2026-11-16T08:00:00"));

    // Directory.
    let doc = call(&app, r#"<m:ResolveNames ReturnFullContactData="true" SearchScope="ActiveDirectoryContacts"><m:UnresolvedEntry>nik</m:UnresolvedEntry></m:ResolveNames>"#).await;
    assert_eq!(doc.find("Resolution").unwrap().find("EmailAddress").unwrap().text, "niklas@example.com");
    // Distribution lists resolve too, as lists.
    app.store.add_group("vertrieb@example.com", "Vertrieb", "list", "org", 0, 0).unwrap();
    let doc = call(&app, r#"<m:ResolveNames ReturnFullContactData="false"><m:UnresolvedEntry>vertr</m:UnresolvedEntry></m:ResolveNames>"#).await;
    let mb = doc.find("Resolution").unwrap().find("Mailbox").unwrap();
    assert_eq!((mb.text_of("EmailAddress"), mb.text_of("MailboxType")), (Some("vertrieb@example.com"), Some("PublicDL")));

    // Streaming subscription exists.
    let doc = call(&app, &format!(r#"<m:Subscribe><m:StreamingSubscriptionRequest><t:FolderIds><t:FolderId Id="{inbox}"/></t:FolderIds><t:EventTypes><t:EventType>NewMailEvent</t:EventType></t:EventTypes></m:StreamingSubscriptionRequest></m:Subscribe>"#)).await;
    assert!(!doc.find("SubscriptionId").unwrap().text.is_empty());
}

#[tokio::test]
async fn get_inbox_rules_lists_stored_rules() {
    use crate::store::{RuleAction, RuleCondition};
    let (app, user) = App::test();
    let archive = app.store.ensure_folder(user.id, "archive").unwrap();
    app.store
        .save_rule(
            user.id,
            None,
            "boss to archive",
            true,
            true,
            true,
            &[RuleCondition { field: "from".into(), value: "boss@corp".into() }],
            &[RuleAction { kind: "move".into(), folder: Some(archive.id), category: None }, RuleAction { kind: "markRead".into(), folder: None, category: None }],
        )
        .unwrap();
    let doc = call(&app, r#"<m:GetInboxRules><m:MailboxSmtpAddress>niklas@example.com</m:MailboxSmtpAddress></m:GetInboxRules>"#).await;
    let rules = all(&doc, "Rule");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].text_of("DisplayName"), Some("boss to archive"));
    assert_eq!(rules[0].text_of("IsEnabled"), Some("true"));
    assert_eq!(all(&doc, "ContainsSenderStrings").len(), 1);
    assert_eq!(all(&doc, "MoveToFolder").len(), 1);
    assert_eq!(all(&doc, "MarkAsRead").len(), 1);
    assert_eq!(all(&doc, "StopProcessingRules").len(), 1);
}

#[tokio::test]
async fn category_master_list_round_trip() {
    use base64::Engine;
    let (app, user) = App::test();
    // A webmail category shows up in the master list with its Outlook colour index.
    app.store.create_category(user.id, "Work", "green").unwrap();
    let doc = call(&app, r#"<m:GetUserConfiguration><m:UserConfigurationName Name="CategoryList"><t:DistinguishedFolderId Id="calendar"/></m:UserConfigurationName><m:UserConfigurationProperties>All</m:UserConfigurationProperties></m:GetUserConfiguration>"#).await;
    let data = doc.find("XmlData").unwrap().text.clone();
    let xml = String::from_utf8(base64::engine::general_purpose::STANDARD.decode(data.trim()).unwrap()).unwrap();
    assert!(xml.contains(r#"name="Work""#), "{xml}");
    assert!(xml.contains(r#"color="4""#), "{xml}");

    // A category created in Outlook is merged into the registry.
    let newxml = r#"<?xml version="1.0"?><categories xmlns="CategoryList.xsd"><category name="Urgent" color="0" guid="{11111111-1111-1111-1111-111111111111}"/></categories>"#;
    let b64 = base64::engine::general_purpose::STANDARD.encode(newxml.as_bytes());
    call(&app, &format!(r#"<m:UpdateUserConfiguration><m:UserConfiguration><t:UserConfigurationName Name="CategoryList"><t:DistinguishedFolderId Id="calendar"/></t:UserConfigurationName><t:XmlData>{b64}</t:XmlData></m:UserConfiguration></m:UpdateUserConfiguration>"#)).await;
    let cats = app.store.categories(user.id).unwrap();
    assert!(cats.iter().any(|(_, n, c)| n == "Urgent" && c == "red"), "{cats:?}");
}

#[tokio::test]
async fn update_inbox_rules_create_and_delete() {
    let (app, user) = App::test();
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    // Create a rule through EWS.
    call(&app, &format!(r#"<m:UpdateInboxRules><m:MailboxSmtpAddress>niklas@example.com</m:MailboxSmtpAddress><m:Operations><t:CreateRuleOperation><t:Rule><t:DisplayName>Newsletter</t:DisplayName><t:Priority>1</t:Priority><t:IsEnabled>true</t:IsEnabled><t:Conditions><t:ContainsSenderStrings><t:String>news@shop.example</t:String></t:ContainsSenderStrings></t:Conditions><t:Actions><t:MoveToFolder><t:FolderId Id="F.{}"/></t:MoveToFolder><t:MarkAsRead>true</t:MarkAsRead><t:StopProcessingRules>true</t:StopProcessingRules></t:Actions></t:Rule></t:CreateRuleOperation></m:Operations></m:UpdateInboxRules>"#, inbox.id)).await;
    let rules = app.store.rules(user.id).unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "Newsletter");
    assert!(rules[0].stop);
    assert_eq!(rules[0].conditions[0].field, "from");
    assert!(rules[0].actions.iter().any(|a| a.kind == "move" && a.folder == Some(inbox.id)));
    assert!(rules[0].actions.iter().any(|a| a.kind == "markRead"));
    // Delete it through EWS.
    let id = rules[0].id;
    call(&app, &format!(r#"<m:UpdateInboxRules><m:Operations><t:DeleteRuleOperation><t:RuleId>{id}</t:RuleId></t:DeleteRuleOperation></m:Operations></m:UpdateInboxRules>"#)).await;
    assert!(app.store.rules(user.id).unwrap().is_empty());
}

#[tokio::test]
async fn room_lists_by_building() {
    let (app, _u) = App::test();
    let saar = app.store.create_user("saar@example.com", "Raum Saar", "pw", "room").unwrap();
    app.store.create_user("blies@example.com", "Raum Blies", "pw", "room").unwrap();
    app.store.set_room_info(saar.id, &crate::rooms::RoomInfo { building: "Haus Süd".into(), ..Default::default() }).unwrap();
    let doc = call(&app, "<m:GetRoomLists/>").await;
    let lists: Vec<String> = all(&doc, "EmailAddress").iter().map(|n| n.text.clone()).collect();
    assert_eq!(lists, ["rooms-haus-sued@example.com", "rooms@example.com"]);
    let names = |doc: &Node| all(doc, "Name").iter().map(|n| n.text.clone()).collect::<Vec<_>>();
    let doc = call(&app, "<m:GetRooms><m:RoomList><t:EmailAddress>rooms-haus-sued@example.com</t:EmailAddress></m:RoomList></m:GetRooms>").await;
    assert_eq!(names(&doc), ["Raum Saar"]);
    let doc = call(&app, "<m:GetRooms><m:RoomList><t:EmailAddress>rooms@example.com</t:EmailAddress></m:RoomList></m:GetRooms>").await;
    assert_eq!(names(&doc).len(), 2);
}

#[tokio::test]
async fn shared_notebooks_as_notes_folders() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let nb = app.store.create_notebook(anna.id, "Projekt Nord", 0).unwrap();
    app.store.set_notebook_member(nb, user.id, true).unwrap();
    app.store.add_notebook_page(nb, "Planung", "Kickoff", "Agenda", anna.id).unwrap();
    // The first request makes the folder; it holds the page as a note.
    let doc = call(&app, r#"<m:FindFolder Traversal="Deep"><m:FolderShape><t:BaseShape>Default</t:BaseShape></m:FolderShape><m:ParentFolderIds><t:DistinguishedFolderId Id="msgfolderroot"/></m:ParentFolderIds></m:FindFolder>"#).await;
    let folder = all(&doc, "Folder").into_iter().find(|f| f.find("DisplayName").is_some_and(|d| d.text == "Projekt Nord")).expect("notebook folder");
    let id = folder.find("FolderId").unwrap().attr("Id").unwrap().to_string();
    let doc = call(&app, &format!(r#"<m:FindItem Traversal="Shallow"><m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape><m:ParentFolderIds><t:FolderId Id="{id}"/></m:ParentFolderIds></m:FindItem>"#)).await;
    assert!(all(&doc, "Subject").iter().any(|s| s.text == "Kickoff"));
}

#[tokio::test]
async fn site_calendars_as_calendar_folders() {
    let (app, user) = App::test();
    let site = app.store.create_site(user.id, "Messe", "").unwrap();
    let body = serde_json::json!({ "site": site, "title": "Aufbau", "start": 2_000_000_000, "end": 2_000_003_600 }).to_string();
    crate::webmail::site_api::save_event(&app, &user, &axum::body::Bytes::from(body)).await.unwrap();
    let doc = call(&app, r#"<m:FindFolder Traversal="Deep"><m:FolderShape><t:BaseShape>Default</t:BaseShape></m:FolderShape><m:ParentFolderIds><t:DistinguishedFolderId Id="msgfolderroot"/></m:ParentFolderIds></m:FindFolder>"#).await;
    let folder = all(&doc, "CalendarFolder").into_iter().find(|f| f.find("DisplayName").is_some_and(|d| d.text == "Messe")).expect("site calendar folder");
    let id = folder.find("FolderId").unwrap().attr("Id").unwrap().to_string();
    let doc = call(&app, &format!(r#"<m:FindItem Traversal="Shallow"><m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape><m:ParentFolderIds><t:FolderId Id="{id}"/></m:ParentFolderIds></m:FindItem>"#)).await;
    assert!(all(&doc, "Subject").iter().any(|s| s.text == "Aufbau"));
}

#[tokio::test]
async fn focused_inbox_over_ews() {
    let (app, user) = App::test();
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let news = app.store.insert_mail(crate::store::NewMail { user_id: user.id, folder_id: inbox.id, mime: b"From: news@shop.example\r\nSubject: Angebote\r\n\r\nx", flags: 0, received: 1, writer: "t" }).unwrap();
    let boss = app.store.insert_mail(crate::store::NewMail { user_id: user.id, folder_id: inbox.id, mime: b"From: chef@example.com\r\nSubject: Termin\r\n\r\nx", flags: 0, received: 2, writer: "t" }).unwrap();
    app.store.set_other(news, true).unwrap();
    let find = |value: &str| {
        format!(
            r#"<m:FindItem Traversal="Shallow"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape><t:AdditionalProperties><t:FieldURI FieldURI="item:Subject"/><t:FieldURI FieldURI="item:InferenceClassification"/></t:AdditionalProperties></m:ItemShape><m:Restriction><t:IsEqualTo><t:FieldURI FieldURI="item:InferenceClassification"/><t:FieldURIOrConstant><t:Constant Value="{value}"/></t:FieldURIOrConstant></t:IsEqualTo></m:Restriction><m:ParentFolderIds><t:DistinguishedFolderId Id="inbox"/></m:ParentFolderIds></m:FindItem>"#
        )
    };
    let doc = call(&app, &find("Other")).await;
    let subjects: Vec<String> = all(&doc, "Subject").iter().map(|s| s.text.clone()).collect();
    assert_eq!(subjects, vec!["Angebote".to_string()]);
    assert_eq!(all(&doc, "InferenceClassification")[0].text, "Other");
    // Outlook moves the boss's mail to Other and the newsletter back.
    for (id, to) in [(boss, "Other"), (news, "Focused")] {
        call(&app, &format!(r#"<m:UpdateItem ConflictResolution="AlwaysOverwrite" MessageDisposition="SaveOnly"><m:ItemChanges><t:ItemChange><t:ItemId Id="I.{id}"/><t:Updates><t:SetItemField><t:FieldURI FieldURI="item:InferenceClassification"/><t:Message><t:InferenceClassification>{to}</t:InferenceClassification></t:Message></t:SetItemField></t:Updates></t:ItemChange></m:ItemChanges></m:UpdateItem>"#)).await;
    }
    assert!(app.store.is_other(boss).unwrap());
    assert!(!app.store.is_other(news).unwrap());
    let doc = call(&app, &find("Focused")).await;
    let subjects: Vec<String> = all(&doc, "Subject").iter().map(|s| s.text.clone()).collect();
    assert_eq!(subjects, vec!["Angebote".to_string()]);
}

// ------------------------------------------------ limits, order and rights

fn role(app: &Shared, name: &str) -> i64 {
    let user = app.store.user_by_email("niklas@example.com").unwrap().unwrap();
    app.store.ensure_folder(user.id, name).unwrap().id
}

fn mail(app: &Shared, folder: i64, subject: &str, body: &str) -> i64 {
    let user_id = app.store.folder(folder).unwrap().unwrap().user_id;
    let mime = format!("From: Max <max@other.org>\r\nTo: niklas@example.com\r\nSubject: {subject}\r\n\r\n{body}");
    app.store.insert_mail(crate::store::NewMail { user_id, folder_id: folder, mime: mime.as_bytes(), flags: 0, received: 1_800_000_000, writer: "smtp" }).unwrap()
}

/// The codes of the answers, one for each thing asked for.
fn codes(doc: &Node) -> Vec<String> {
    all(doc, "ResponseCode").iter().map(|c| c.text.clone()).collect()
}

fn sync_body(folder: i64, state: &str, most: usize) -> String {
    format!(
        r#"<m:SyncFolderItems><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape></m:ItemShape><m:SyncFolderId><t:FolderId Id="F.{folder}"/></m:SyncFolderId><m:SyncState>{state}</m:SyncState><m:MaxChangesReturned>{most}</m:MaxChangesReturned></m:SyncFolderItems><!-- expect-error -->"#
    )
}

/// What a sync tells, and whether that was all of it.
fn told(doc: &Node) -> (Vec<(String, String)>, String, bool) {
    let changes = doc.find("Changes").unwrap().children.iter().map(|c| (c.name.clone(), c.find("ItemId").unwrap().attr("Id").unwrap().to_string())).collect();
    (changes, doc.find("SyncState").unwrap().text.clone(), doc.find("IncludesLastItemInRange").unwrap().text == "true")
}

/// A program that fetches a folder piece by piece hears of everything once,
/// also of what is changed meanwhile.
#[tokio::test]
async fn sync_in_portions() {
    let (app, user) = App::test();
    let inbox = role(&app, "inbox");
    let ids: Vec<i64> = (0..10).map(|i| mail(&app, inbox, &format!("Nr. {i}"), "x")).collect();
    let id = |i: usize| format!("I.{}", ids[i]);
    let (changes, state, whole) = told(&call(&app, &sync_body(inbox, "", 4)).await);
    assert_eq!(changes, (0..4).map(|i| ("Create".to_string(), id(i))).collect::<Vec<_>>());
    assert!(!whole);
    // One it has, one it doesn't have yet.
    for i in [0, 8] {
        app.store.update_flags(ids[i], crate::model::flags::READ, 0, None, "web").unwrap();
    }
    app.store.delete_item(ids[1], "web").unwrap();
    app.store.delete_item(ids[9], "web").unwrap();
    let (mut heard, mut state) = (Vec::new(), state);
    for round in 0.. {
        assert!(round < 10);
        let (changes, next, whole) = told(&call(&app, &sync_body(inbox, &state, 4)).await);
        heard.extend(changes);
        state = next;
        if whole {
            break;
        }
    }
    heard.retain(|(_, i)| *i != id(9));
    let mut expected = vec![("Update".to_string(), id(0)), ("Delete".to_string(), id(1))];
    expected.extend((4..9).map(|i| ("Create".to_string(), id(i))));
    assert_eq!(heard, expected);
    // Long after it came.
    app.store.update_flags(ids[2], crate::model::flags::FLAGGED, 0, None, "web").unwrap();
    let (changes, after, whole) = told(&call(&app, &sync_body(inbox, &state, 512)).await);
    assert_eq!((changes, whole), (vec![("Update".to_string(), id(2))], true));
    // The form of earlier versions, which had one number for both.
    let current = app.store.current_modseq(user.id).unwrap();
    assert_eq!(told(&call(&app, &sync_body(inbox, &format!("S{inbox}:{current}"), 512)).await), (Vec::new(), after, true));
    // Of another folder, newer than the server, no state at all.
    for state in [format!("S{}:{current}", inbox + 1), format!("S{inbox}:{}:{current}", current + 1), format!("S{inbox}:-1"), "x".into()] {
        assert_eq!(codes(&call(&app, &sync_body(inbox, &state, 512)).await), ["ErrorInvalidSyncStateData"], "{state}");
    }
    // It wouldn't hear of deletions that are no longer remembered.
    for i in 0..60 {
        let gone = mail(&app, inbox, &format!("Kurz da {i}"), "x");
        app.store.delete_item(gone, "web").unwrap();
    }
    app.store.prune(60).unwrap();
    assert_eq!(codes(&call(&app, &sync_body(inbox, &state, 512)).await), ["ErrorInvalidSyncStateData"]);
    assert_eq!(told(&call(&app, &sync_body(inbox, "", 512)).await).0.len(), 8);
}

/// Numbers, dates and words are sorted by one rule, so that there is an
/// order at all, and the pages of a list make up the list.
#[tokio::test]
async fn lists_are_sorted_and_paged() {
    let (app, _) = App::test();
    let inbox = role(&app, "inbox");
    let subjects = ["10", "9", "1a", "2026-12-23T10:00:00Z", "b", "A", "-1", "2026-12-23", "zz", "0x10", "1e3", "Ä", "10:00", "c", "7", "8.5", "NaN", "inf", "2025", "1b", "02", "2", "x1", "d"];
    for s in subjects {
        mail(&app, inbox, s, "x");
    }
    let find = |order: &str, offset: usize, most: usize| {
        format!(
            r#"<m:FindItem Traversal="Shallow"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape><t:AdditionalProperties><t:FieldURI FieldURI="item:Subject"/></t:AdditionalProperties></m:ItemShape><m:IndexedPageItemView MaxEntriesReturned="{most}" Offset="{offset}" BasePoint="Beginning"/><m:SortOrder><t:FieldOrder Order="{order}"><t:FieldURI FieldURI="item:Subject"/></t:FieldOrder></m:SortOrder><m:ParentFolderIds><t:FolderId Id="F.{inbox}"/></m:ParentFolderIds></m:FindItem>"#
        )
    };
    let shown = |doc: &Node| all(doc, "Subject").iter().map(|s| s.text.clone()).collect::<Vec<_>>();
    let mut expected: Vec<String> = subjects.map(str::to_string).to_vec();
    expected.sort_by_key(|s| s.to_lowercase());
    let mut pages = Vec::new();
    loop {
        let doc = call(&app, &find("Ascending", pages.len(), 5)).await;
        let root = doc.find("RootFolder").unwrap();
        pages.extend(shown(&doc));
        assert_eq!((root.attr("TotalItemsInView"), root.attr("IndexedPagingOffset")), (Some("24"), Some(pages.len().to_string().as_str())));
        if root.attr("IncludesLastItemInRange") == Some("true") {
            break;
        }
    }
    assert_eq!(pages, expected);
    expected.reverse();
    assert_eq!(shown(&call(&app, &find("Descending", 0, 100)).await), expected);
}

/// What a request may ask for has limits, and it says when it goes past them.
#[tokio::test]
async fn requests_have_limits() {
    let (app, user) = App::test();
    let inbox = role(&app, "inbox");
    mail(&app, inbox, "Angebot 17", "x");
    let find = |tests: usize, text: &str| {
        let one = format!(r#"<t:Contains ContainmentMode="Substring" ContainmentComparison="IgnoreCase"><t:FieldURI FieldURI="item:Subject"/><t:Constant Value="{text}"/></t:Contains>"#);
        format!(
            r#"<m:FindItem Traversal="Shallow"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape></m:ItemShape><m:Restriction><t:Or>{}</t:Or></m:Restriction><m:ParentFolderIds><t:FolderId Id="F.{inbox}"/></m:ParentFolderIds></m:FindItem><!-- expect-error -->"#,
            one.repeat(tests)
        )
    };
    let doc = call(&app, &find(200, "ANGEBOT")).await;
    assert_eq!((codes(&doc), all(&doc, "Message").len()), (vec!["NoError".to_string()], 1));
    for (tests, text) in [(300, "a".to_string()), (1, "a".repeat(2_000))] {
        assert_eq!(codes(&call(&app, &find(tests, &text)).await), ["ErrorRestrictionTooComplex"]);
    }
    // Items by the thousand.
    let get = |n: usize| format!(r#"<m:GetItem><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape></m:ItemShape><m:ItemIds>{}</m:ItemIds></m:GetItem><!-- expect-error -->"#, r#"<t:ItemId Id="I.0"/>"#.repeat(n));
    assert_eq!(codes(&call(&app, &get(5_001)).await), ["ErrorInvalidRequest"]);
    assert_eq!(codes(&call(&app, &get(2)).await), ["ErrorItemNotFound"; 2]);
    // Rules.
    let rule = |words: usize| {
        format!(
            r#"<m:UpdateInboxRules><m:Operations><t:CreateRuleOperation><t:Rule><t:DisplayName>Viele</t:DisplayName><t:IsEnabled>true</t:IsEnabled><t:Conditions><t:ContainsSubjectStrings>{}</t:ContainsSubjectStrings></t:Conditions><t:Actions><t:MarkAsRead>true</t:MarkAsRead></t:Actions></t:Rule></t:CreateRuleOperation></m:Operations></m:UpdateInboxRules><!-- expect-error -->"#,
            "<t:String>Rechnung</t:String>".repeat(words)
        )
    };
    assert_eq!(codes(&call(&app, &rule(101)).await), ["ErrorRulesOverQuota"]);
    assert!(app.store.rules(user.id).unwrap().is_empty());
    assert_eq!(codes(&call(&app, &rule(100)).await), ["NoError"]);
    assert_eq!(app.store.rules(user.id).unwrap().len(), 1);
}

/// Large messages by the dozen come in several answers.
#[tokio::test]
async fn answers_have_an_end() {
    let (app, _) = App::test();
    let inbox = role(&app, "inbox");
    let text = "Zeile\r\n".repeat(6_000);
    let ids: Vec<i64> = (0..12).map(|i| mail(&app, inbox, &format!("Nr. {i}"), &text)).collect();
    let mut left = ids.clone();
    let mut rounds = 0;
    while !left.is_empty() {
        rounds += 1;
        let names: String = left.iter().map(|i| format!(r#"<t:ItemId Id="I.{i}"/>"#)).collect();
        let doc = call(&app, &format!(r#"<m:GetItem><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape><t:IncludeMimeContent>true</t:IncludeMimeContent></m:ItemShape><m:ItemIds>{names}</m:ItemIds></m:GetItem><!-- expect-error -->"#)).await;
        let codes = codes(&doc);
        assert_eq!(codes.len(), left.len());
        let come = codes.iter().take_while(|c| *c == "NoError").count();
        assert!((1..6).contains(&come), "{come}");
        assert!(codes[come..].iter().all(|c| c == "ErrorServerBusy"));
        assert_eq!(all(&doc, "MimeContent").len(), come);
        left.drain(..come);
    }
    assert!(rounds > 2);
    // The same with a sync, which says that there is more, and with a list.
    let shape = r#"<m:ItemShape><t:BaseShape>IdOnly</t:BaseShape><t:AdditionalProperties><t:FieldURI FieldURI="item:Body"/></t:AdditionalProperties></m:ItemShape>"#;
    let (mut state, mut heard) = (String::new(), 0);
    for round in 0.. {
        assert!(round < 12);
        let (changes, next, whole) = told(&call(&app, &sync_body(inbox, &state, 512).replace("<m:ItemShape><t:BaseShape>IdOnly</t:BaseShape></m:ItemShape>", shape)).await);
        heard += changes.len();
        state = next;
        if whole {
            assert!(round > 1);
            break;
        }
    }
    assert_eq!(heard, ids.len());
    let mut listed = 0;
    for round in 0.. {
        assert!(round < 12);
        let doc = call(&app, &format!(r#"<m:FindItem Traversal="Shallow">{shape}<m:IndexedPageItemView MaxEntriesReturned="100" Offset="{listed}" BasePoint="Beginning"/><m:ParentFolderIds><t:FolderId Id="F.{inbox}"/></m:ParentFolderIds></m:FindItem>"#)).await;
        listed += all(&doc, "Message").len();
        let root = doc.find("RootFolder").unwrap();
        assert_eq!(root.attr("IndexedPagingOffset"), Some(listed.to_string().as_str()));
        if root.attr("IncludesLastItemInRange") == Some("true") {
            assert!(round > 1);
            break;
        }
    }
    assert_eq!(listed, ids.len());
}

/// A meeting as it is in a calendar, with an attendee elsewhere.
fn meeting(app: &Shared, organizer: &str, days: Option<u32>) -> i64 {
    use crate::model::{Attendee, Event, Frequency, Person, Recurrence};
    let person = |email: &str| Person { name: String::new(), email: email.into() };
    let user = app.store.user_by_email("niklas@example.com").unwrap().unwrap();
    let e = Event {
        uid: uuid::Uuid::new_v4().to_string(),
        subject: "Planung".into(),
        start: 1_800_000_000,
        end: 1_800_003_600,
        tz: "Europe/Berlin".into(),
        organizer: Some(person(organizer)),
        attendees: ["niklas@example.com", "gast@other.org"].map(|a| Attendee { person: person(a), ..Default::default() }).to_vec(),
        recurrence: days.map(|n| Recurrence { freq: Frequency::Daily, interval: 1, days: 0, day_of_month: 0, week_of_month: 0, month: 0, until: None, count: Some(n), first_day_of_week: 0 }),
        ..Default::default()
    };
    app.store.insert_pim(user.id, role(app, "calendar"), crate::model::ItemKind::Event, &serde_json::to_string(&e).unwrap(), Some(&e.uid), "web").unwrap()
}

/// Who was invited can't call a meeting off for the others, and one date of
/// a series is one date.
#[tokio::test]
async fn only_the_organizer_cancels() {
    let (app, _) = App::test();
    let cancel = |id: &str| format!(r#"<m:CreateItem MessageDisposition="SendAndSaveCopy"><m:Items><t:CancelCalendarItem><t:ReferenceItemId Id="{id}"/></t:CancelCalendarItem></m:Items></m:CreateItem><!-- expect-error -->"#);
    let delete = |id: &str| format!(r#"<m:DeleteItem DeleteType="MoveToDeletedItems" SendMeetingCancellations="SendToAllAndSaveCopy"><m:ItemIds><t:ItemId Id="{id}"/></m:ItemIds></m:DeleteItem>"#);
    let sent = || app.store.queue().unwrap().len();
    let theirs = meeting(&app, "chefin@other.org", None);
    assert_eq!(codes(&call(&app, &cancel(&format!("I.{theirs}"))).await), ["ErrorCalendarIsNotOrganizer"]);
    assert!(app.store.item(theirs).unwrap().is_some());
    call(&app, &delete(&format!("I.{theirs}"))).await;
    assert!(app.store.item(theirs).unwrap().is_none());
    assert_eq!(sent(), 0);
    // One's own.
    let series = meeting(&app, "niklas@example.com", Some(5));
    let dates = |app: &Shared| app.store.item(series).unwrap().and_then(|i| i.event()).map(|e| e.occurrences(0, i64::from(u32::MAX)).len());
    assert_eq!(dates(&app), Some(5));
    let day = |n: i64| format!("O.{series}.{}", 1_800_000_000 + n * 86_400);
    assert_eq!(codes(&call(&app, &cancel(&day(1))).await), ["NoError"]);
    assert_eq!((dates(&app), sent()), (Some(4), 1));
    call(&app, &delete(&day(2))).await;
    assert_eq!((dates(&app), sent()), (Some(3), 2));
    let last = app.store.queue().unwrap().pop().unwrap();
    let ics = crate::mime::parse_meta(&last.mime).calendar.unwrap();
    assert!(ics.contains("METHOD:CANCEL") && ics.contains("RECURRENCE-ID;TZID=Europe/Berlin:20270117T090000"), "{ics}");
    assert!(crate::mime::bodies(&last.mime).0.unwrap().contains("When: Sun 17.01.2027 09:00"));
    assert_eq!(codes(&call(&app, &cancel(&format!("I.{series}"))).await), ["NoError"]);
    assert_eq!((dates(&app), sent()), (None, 3));
}

/// A calendar view has each date of a series in its place, and as many as
/// were asked for.
#[tokio::test]
async fn a_calendar_view_in_order() {
    let (app, _) = App::test();
    let series = meeting(&app, "niklas@example.com", Some(4));
    let one = meeting(&app, "niklas@example.com", None);
    let view = |most: usize| {
        format!(
            r#"<m:FindItem Traversal="Shallow"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape><t:AdditionalProperties><t:FieldURI FieldURI="calendar:Start"/></t:AdditionalProperties></m:ItemShape><m:CalendarView MaxEntriesReturned="{most}" StartDate="2027-01-01T00:00:00Z" EndDate="2027-02-28T00:00:00Z"/><m:ParentFolderIds><t:DistinguishedFolderId Id="calendar"/></m:ParentFolderIds></m:FindItem>"#
        )
    };
    let shown = |doc: &Node| all(doc, "ItemId").iter().map(|i| i.attr("Id").unwrap().to_string()).collect::<Vec<_>>();
    let mut expected = vec![format!("O.{series}.1800000000"), format!("I.{one}")];
    expected.extend((1..4).map(|n| format!("O.{series}.{}", 1_800_000_000 + n * 86_400)));
    let doc = call(&app, &view(100)).await;
    assert_eq!((shown(&doc), doc.find("RootFolder").unwrap().attr("IncludesLastItemInRange")), (expected.clone(), Some("true")));
    let doc = call(&app, &view(3)).await;
    assert_eq!((shown(&doc), doc.find("RootFolder").unwrap().attr("IncludesLastItemInRange")), (expected[..3].to_vec(), Some("false")));
}

/// A message is checked however it gets into the mailbox: at once, or
/// piece by piece as a draft.
#[tokio::test]
async fn drafts_are_checked_like_messages() {
    let (app, _) = App::test();
    let drafts = role(&app, "drafts");
    let user = app.store.user_by_email("niklas@example.com").unwrap().unwrap();
    let draft = app.store.insert_mail(crate::store::NewMail { user_id: user.id, folder_id: drafts, mime: b"From: niklas@example.com\r\nSubject: Entwurf\r\n\r\nx", flags: crate::model::flags::DRAFT, received: 1, writer: "t" }).unwrap();
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    let mime = b64("From: niklas@example.com\r\nSubject: Neu\r\n\r\ny");
    let ways = [
        format!(r#"<m:CreateItem MessageDisposition="SaveOnly"><m:Items><t:Message><t:MimeContent>{mime}</t:MimeContent></t:Message></m:Items></m:CreateItem>"#),
        format!(r#"<m:CreateItem MessageDisposition="SaveOnly"><m:Items><t:ReplyToItem><t:ReferenceItemId Id="I.{draft}"/><t:NewBodyContent BodyType="Text">Danke</t:NewBodyContent></t:ReplyToItem></m:Items></m:CreateItem>"#),
        format!(r#"<m:UpdateItem MessageDisposition="SaveOnly" ConflictResolution="AlwaysOverwrite"><m:ItemChanges><t:ItemChange><t:ItemId Id="I.{draft}"/><t:Updates><t:SetItemField><t:FieldURI FieldURI="item:Subject"/><t:Message><t:Subject>Anders</t:Subject></t:Message></t:SetItemField></t:Updates></t:ItemChange></m:ItemChanges></m:UpdateItem>"#),
        format!(r#"<m:CreateAttachment><m:ParentItemId Id="I.{draft}"/><m:Attachments><t:FileAttachment><t:Name>a.txt</t:Name><t:Content>{}</t:Content></t:FileAttachment></m:Attachments></m:CreateAttachment>"#, b64("Text")),
    ];
    // While the scanner can't be reached, and nothing may pass without it.
    let scanner = |enabled: bool| {
        let settings = crate::antivirus::AntivirusSettings { enabled, address: "/nowhere/clamd.ctl".into(), fail_closed: true, ..Default::default() };
        app.update_settings(&crate::app::SettingsOverrides { antivirus: Some(settings), ..Default::default() }).unwrap();
    };
    let before = app.store.current_modseq(user.id).unwrap();
    scanner(true);
    for way in &ways {
        assert_eq!(codes(&call(&app, &format!("{way}<!-- expect-error -->")).await), ["ErrorVirusDetected"], "{way}");
    }
    assert_eq!(app.store.current_modseq(user.id).unwrap(), before);
    scanner(false);
    for way in &ways {
        call(&app, way).await;
    }
    let raw = app.store.mime(draft).unwrap().unwrap();
    let raw = String::from_utf8_lossy(&raw);
    assert!(raw.contains("Subject: Anders") && raw.contains("a.txt"), "{raw}");
}

async fn stream(app: &Shared, ids: &[&str]) -> std::pin::Pin<Box<dyn futures::Stream<Item = String>>> {
    use futures::StreamExt;
    let auth = base64::engine::general_purpose::STANDARD.encode("niklas@example.com:secret");
    let ids: String = ids.iter().map(|i| format!("<t:SubscriptionId>{i}</t:SubscriptionId>")).collect();
    let soap = format!(
        r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/" xmlns:t="{}" xmlns:m="{}"><soap:Body><m:GetStreamingEvents><m:SubscriptionIds>{ids}</m:SubscriptionIds><m:ConnectionTimeout>5</m:ConnectionTimeout></m:GetStreamingEvents></soap:Body></soap:Envelope>"#,
        super::NS_T, super::NS_M
    );
    let req = Request::post("/EWS/Exchange.asmx").header("Authorization", format!("Basic {auth}")).header("Content-Type", "text/xml").body(Body::from(soap)).unwrap();
    let resp = crate::http::router(app.clone()).oneshot(req).await.unwrap();
    Box::pin(resp.into_body().into_data_stream().map(|piece| String::from_utf8_lossy(&piece.unwrap()).to_string()))
}

async fn next(from: &mut std::pin::Pin<Box<dyn futures::Stream<Item = String>>>) -> Option<String> {
    tokio::time::timeout(std::time::Duration::from_secs(20), futures::StreamExt::next(from)).await.expect("an answer")
}

/// Notifications tell what happened since the subscription, and end when the
/// mailbox may no longer be opened or the password isn't the right one any
/// more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notifications() {
    let (app, user) = App::test();
    let team = app.store.create_user("team@example.com", "Team", "pw", "shared").unwrap();
    app.store.grant(team.id, user.id, true, false).unwrap();
    let (own, shared) = (role(&app, "inbox"), app.store.ensure_folder(team.id, "inbox").unwrap().id);
    let subscribe = |folder: i64| format!(r#"<m:Subscribe><m:StreamingSubscriptionRequest><t:FolderIds><t:FolderId Id="F.{folder}"/></t:FolderIds><t:EventTypes><t:EventType>NewMailEvent</t:EventType></t:EventTypes></m:StreamingSubscriptionRequest></m:Subscribe>"#);
    let id = |doc: Node| doc.find("SubscriptionId").unwrap().text.clone();
    let (mine, theirs) = (id(call(&app, &subscribe(own)).await), id(call(&app, &subscribe(shared)).await));
    let events = |id: &str| format!(r#"<m:GetEvents><m:SubscriptionId>{id}</m:SubscriptionId><m:Watermark>W0</m:Watermark></m:GetEvents><!-- expect-error -->"#);
    let folders = |doc: &Node| all(doc, "FolderId").iter().map(|f| f.attr("Id").unwrap().to_string()).collect::<Vec<_>>();
    // Before anybody listens.
    mail(&app, shared, "Früh", "x");
    let doc = call(&app, &events(&theirs)).await;
    assert_eq!(folders(&doc), [format!("F.{shared}")]);
    assert_eq!(folders(&call(&app, &events(&theirs)).await), Vec::<String>::new());
    mail(&app, shared, "Dazwischen", "x");
    let mut news = stream(&app, &[&theirs, &mine]).await;
    assert!(next(&mut news).await.unwrap().contains("<m:ConnectionStatus>OK</m:ConnectionStatus>"));
    let told = next(&mut news).await.unwrap();
    assert!(told.contains(&format!("F.{shared}")) && !told.contains(&format!("F.{own}")), "{told}");
    mail(&app, own, "Für mich", "x");
    let told = next(&mut news).await.unwrap();
    assert!(told.contains(&format!("F.{own}")) && !told.contains(&format!("F.{shared}")), "{told}");
    // Access to the shared mailbox is taken back.
    app.store.grant(team.id, user.id, false, false).unwrap();
    assert!(next(&mut news).await.unwrap().contains("<m:ConnectionStatus>Closed</m:ConnectionStatus>"));
    assert_eq!(next(&mut news).await, None);
    assert_eq!(codes(&call(&app, &events(&theirs)).await), ["ErrorSubscriptionNotFound"]);
    assert!(next(&mut stream(&app, &[&theirs]).await).await.unwrap().contains("ErrorInvalidSubscription"));
    // Of several it goes on with those that are left.
    let mut news = stream(&app, &[&theirs, &mine]).await;
    assert!(next(&mut news).await.unwrap().contains("<m:ConnectionStatus>OK</m:ConnectionStatus>"));
    app.store.set_password(user.id, "another").unwrap();
    assert!(next(&mut news).await.unwrap().contains("<m:ConnectionStatus>Closed</m:ConnectionStatus>"));
}

#[test]
fn errors_keep_the_inside_to_themselves() {
    let e = super::EwsError::from(anyhow::anyhow!("no such table: items"));
    assert_eq!(e.code, "ErrorInternalServerError");
    assert!(!super::message("GetItem", Err(e)).contains("items"));
}
