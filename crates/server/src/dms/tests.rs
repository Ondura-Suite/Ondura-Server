use super::*;

fn letter(sender: &str, kind: &str, extra: &str) -> String {
    let body = match sender {
        "stadtwerke" => "Stadtwerke Musterstadt GmbH Kundennummer 4711882 Strom Abschlag Zählerstand Verbrauch kWh Netzentgelt",
        "versicherung" => "Allianz Versicherungs-AG Versicherungsschein Beitrag Haftpflicht Police Versicherungsnehmer Schadenfall",
        "bank" => "Sparkasse Musterstadt Kontoauszug IBAN DE12 3456 Buchungstag Saldo Girokonto Überweisung",
        _ => "Finanzamt Musterstadt Steuernummer Einkommensteuer Bescheid Festsetzung Veranlagung",
    };
    let kind_words = match kind {
        "rechnung" => "Rechnung Rechnungsnummer Betrag fällig zahlbar bis Mehrwertsteuer",
        "vertrag" => "Vertrag Vertragsbeginn Laufzeit Kündigung Bedingungen",
        _ => "Mitteilung Information Schreiben",
    };
    format!("{body}\n{kind_words}\n{extra}")
}

#[test]
fn learns_correspondents_types_and_tags() {
    const CHARS: usize = 1000;
    let mut samples = Vec::new();
    let senders = [("stadtwerke", 1), ("versicherung", 2), ("bank", 3), ("finanzamt", 4)];
    let kinds = [("rechnung", 11), ("vertrag", 12), ("info", 13)];
    for (i, (s, c)) in senders.iter().enumerate() {
        for (j, (k, t)) in kinds.iter().enumerate() {
            for n in 0..2 {
                let tags = if *k == "rechnung" { vec![21] } else { vec![] };
                samples.push(learn::Sample { terms: learn::terms(&letter(s, k, &format!("Vorgang {i}{j}{n} vom Monat {n}")), CHARS), correspondent: *c, doc_type: *t, tags });
            }
        }
    }
    let few = samples.drain(..2).collect();
    let auto = learn::Auto { correspondents: [1, 2, 3, 4].into(), types: [11, 12, 13].into(), tags: [21].into() };
    let (m, info) = learn::Model::train(samples, CHARS, &auto).unwrap();
    assert!(info.correspondent.accuracy.unwrap() >= 0.9, "{info:?}");
    let p = m.predict(&letter("versicherung", "rechnung", "Neue Beitragsrechnung"));
    assert_eq!(p.correspondent.map(|p| p.id), Some(2));
    assert_eq!(p.doc_type.map(|p| p.id), Some(11));
    assert_eq!(p.tags.iter().map(|p| p.id).collect::<Vec<_>>(), [21]);
    let p = m.predict(&letter("bank", "vertrag", ""));
    assert_eq!((p.correspondent.map(|p| p.id), p.doc_type.map(|p| p.id)), (Some(3), Some(12)));
    assert!(p.tags.is_empty());
    // Something unlike anything learned stays without labels.
    let p = m.predict("Einladung zum Sommerfest des Kleingartenvereins mit Grillen und Musik");
    assert_eq!(p.correspondent, None);
    // A model survives being stored.
    let back: learn::Model = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
    assert_eq!(back.predict(&letter("stadtwerke", "info", "")).correspondent.map(|p| p.id), Some(1));
    // Too little to learn from.
    assert!(learn::Model::train(few, CHARS, &auto).is_none());
}

#[tokio::test]
async fn archive_files_assigns_and_shares() {
    let (app, owner) = crate::app::App::test();
    let s = &app.store;
    let anna = s.create_user("anna@example.com", "Anna", "pw-pw-pw-1", "user").unwrap();
    let inbox = s.dms_save_label(owner.id, 0, "tag", "Posteingang", "", "", "none", true, true).unwrap();
    let sw = s.dms_save_label(owner.id, 0, "correspondent", "Stadtwerke", "", "", "auto", true, false).unwrap();
    let fa = s.dms_save_label(owner.id, 0, "correspondent", "Finanzamt", "", "Steuernummer", "any", true, false).unwrap();
    let bill = s.dms_save_label(owner.id, 0, "type", "Rechnung", "", "", "auto", true, false).unwrap();
    assert!(s.dms_save_label(owner.id, 0, "type", "rechnung", "", "", "auto", true, false).is_err());
    assert!(s.dms_save_label(owner.id, 0, "tag", "Bad", "", "(", "regex", true, false).is_err());

    // Filing: text read, date found, in the inbox, rule applied.
    let id = file_document(&app, owner.id, owner.id, "bescheid_2024.txt", "text/plain", "Finanzamt Musterstadt, 12.03.2024\nSteuernummer 123/456".as_bytes(), "upload").unwrap();
    let d = s.dms_doc(id).unwrap().unwrap();
    assert_eq!((d.title.as_str(), d.created.as_str(), d.state.as_str(), d.correspondent), ("bescheid 2024", "2024-03-12", "ready", fa));
    assert_eq!(d.tags, [inbox]);
    assert_eq!(d.auto["how"]["correspondent"], "rule");
    // The same file again is filed, marked as a duplicate of the first.
    let copy = file_document(&app, owner.id, owner.id, "copy.txt", "text/plain", "Finanzamt Musterstadt, 12.03.2024\nSteuernummer 123/456".as_bytes(), "upload").unwrap();
    assert_eq!(s.dms_doc(copy).unwrap().unwrap().dup_of, id);
    assert_eq!(s.dms_doc(id).unwrap().unwrap().dup_of, 0);
    let only_dups = Filter { dups: true, limit: 100, ..Default::default() };
    assert_eq!(s.dms_find(owner.id, &only_dups).unwrap().0.iter().map(|d| d.id).collect::<Vec<_>>(), [copy]);
    assert_eq!(s.dms_archives(owner.id).unwrap()[0].dups, 1);
    assert_eq!(s.dms_trash_duplicates(owner.id).unwrap(), 1);
    assert!(s.dms_doc(copy).unwrap().unwrap().deleted > 0);
    assert_eq!(s.dms_archives(owner.id).unwrap()[0].dups, 0);
    s.dms_purge(copy).unwrap();

    // Filed by hand and checked (out of the inbox): learned from.
    for n in 0..3 {
        let id = file_document(&app, owner.id, owner.id, &format!("sw{n}.txt"), "text/plain", format!("Stadtwerke Musterstadt Stromrechnung Abschlag Zähler {n}").as_bytes(), "upload").unwrap();
        s.dms_update(id, &Update { correspondent: Some(sw), doc_type: Some(bill), tags: Some(vec![]), ..Default::default() }).unwrap();
    }
    train(s, owner.id, false).unwrap();
    assert_eq!(model(s, owner.id).unwrap().unwrap().docs, 3);
    let id = file_document(&app, owner.id, owner.id, "neu.txt", "text/plain", "Stadtwerke Musterstadt Stromrechnung Abschlag Dezember".as_bytes(), "upload").unwrap();
    let d = s.dms_doc(id).unwrap().unwrap();
    assert_eq!((d.correspondent, d.doc_type), (sw, bill));
    assert_eq!(d.auto["how"]["correspondent"], "learned");
    assert!(d.tags.contains(&inbox));
    // Checking it counts as a hit.
    s.dms_update(id, &Update { tags: Some(vec![]), ..Default::default() }).unwrap();
    let info = s.dms_model(owner.id).unwrap().unwrap();
    assert_eq!((info.hits, info.misses), (2, 0));

    // Finding.
    let (found, total) = s.dms_find(owner.id, &Filter { query: "stromrechnung dezember".into(), limit: 50, ..Default::default() }).unwrap();
    assert_eq!((found.len(), total), (1, 1));
    let (_, total) = s.dms_find(owner.id, &Filter { correspondent: Some(sw), limit: 50, ..Default::default() }).unwrap();
    assert_eq!(total, 4);
    let (_, total) = s.dms_find(owner.id, &Filter { inbox: true, limit: 50, ..Default::default() }).unwrap();
    assert_eq!(total, 1);

    // Sharing: nothing before, a document alone, then the archive.
    let d = s.dms_doc(id).unwrap().unwrap();
    assert_eq!(s.dms_doc_role(anna.id, &d).unwrap(), None);
    assert!(s.dms_share(owner.id, id, anna.id, false).unwrap());
    assert_eq!(s.dms_doc_role(anna.id, &d).unwrap(), Some(Role::Viewer));
    assert_eq!(s.dms_shared_docs(anna.id, 0, 10).unwrap(), (vec![id], 1));
    assert_eq!(s.dms_archive_role(anna.id, owner.id).unwrap(), None);
    s.dms_share(owner.id, 0, anna.id, true).unwrap();
    assert_eq!(s.dms_archive_role(anna.id, owner.id).unwrap(), Some(Role::Editor));
    assert_eq!(s.dms_shared_docs(anna.id, 0, 10).unwrap(), (vec![], 0));
    assert_eq!(s.dms_archives(anna.id).unwrap().iter().map(|a| (a.owner_id, a.role)).collect::<Vec<_>>(), [(anna.id, "owner"), (owner.id, "editor")]);
    s.dms_unshare(owner.id, 0, anna.id).unwrap();
    assert_eq!(s.dms_archive_role(anna.id, owner.id).unwrap(), None);

    // Recycle bin and deleting for good.
    s.dms_trash(id, true).unwrap();
    let (_, total) = s.dms_find(owner.id, &Filter { trash: true, limit: 50, ..Default::default() }).unwrap();
    assert_eq!(total, 1);
    assert!(file_path(&app, owner.id, id).exists());
    purge(&app, owner.id, id).unwrap();
    assert!(s.dms_doc(id).unwrap().is_none() && !file_path(&app, owner.id, id).exists());

    // A label that goes leaves its documents.
    s.dms_delete_label(sw).unwrap();
    let (_, total) = s.dms_find(owner.id, &Filter { correspondent: Some(0), limit: 50, ..Default::default() }).unwrap();
    assert_eq!(total, 3);
}

#[tokio::test]
async fn starter_set_assigns_from_the_first_document() {
    let (app, owner) = crate::app::App::test();
    let s = &app.store;
    assert!(!s.dms_seeded(owner.id).unwrap());
    defaults::ensure(s, owner.id, "de").unwrap();
    assert!(s.dms_seeded(owner.id).unwrap());
    let labels = s.dms_labels(owner.id).unwrap();
    let id_of = |name: &str| labels.iter().find(|l| l.name == name).map(|l| l.id).unwrap();
    assert!(labels.iter().any(|l| l.inbox && l.name == "Posteingang"));
    // Once only, and adding again keeps what is there.
    let n = labels.len();
    defaults::ensure(s, owner.id, "de").unwrap();
    assert_eq!(defaults::seed(s, owner.id, "en").unwrap(), 0);
    assert_eq!(s.dms_labels(owner.id).unwrap().len(), n);

    // Start words assign before anything is learned; the earliest fitting type wins.
    let id = file_document(&app, owner.id, owner.id, "brief.txt", "text/plain", "Mahnung\nZu unserer Rechnung Nr. 4711 vom 02.01.2024 haben wir keine Zahlung erhalten.\nFinanzamt? Nein. Ihre Stadtwerke, Abschlag Strom".as_bytes(), "upload").unwrap();
    let d = s.dms_doc(id).unwrap().unwrap();
    assert_eq!(d.doc_type, id_of("Mahnung"));
    assert_eq!(d.auto["how"]["type"], "hint");
    assert!(d.tags.contains(&id_of("Energie")) && d.tags.contains(&id_of("Steuer")));
    assert!(!d.tags.contains(&id_of("Wichtig")));
    s.dms_purge(id).unwrap();

    // Once it learns, start words stop: payslips checked with only "Arbeit"
    // don't get "Steuer" or "Gesundheit" because the words occur in them.
    let slip = |n: u32| format!("Entgeltabrechnung {n}/2026 HagerGroup\nLohnsteuer Kirchensteuer Krankenversicherung Pflegeversicherung Bank IBAN Auszahlung Bruttolohn {n}");
    for n in 1..=3 {
        let id = file_document(&app, owner.id, owner.id, &format!("slip{n}.txt"), "text/plain", slip(n).as_bytes(), "upload").unwrap();
        s.dms_update(id, &Update { doc_type: Some(id_of("Lohnabrechnung")), tags: Some(vec![id_of("Arbeit")]), ..Default::default() }).unwrap();
    }
    train(s, owner.id, true).unwrap();
    let model = model(s, owner.id).unwrap();
    let id = file_document(&app, owner.id, owner.id, "slip4.txt", "text/plain", slip(4).as_bytes(), "upload").unwrap();
    classify(s, id, model.as_ref()).unwrap();
    let d = s.dms_doc(id).unwrap().unwrap();
    let inbox_tag = labels.iter().find(|l| l.inbox).unwrap().id;
    assert_eq!(d.tags.iter().filter(|t| **t != inbox_tag).copied().collect::<Vec<_>>(), [id_of("Arbeit")]);
    assert_eq!(d.doc_type, id_of("Lohnabrechnung"));

    // An English archive gets English names.
    let ben = s.create_user("ben@example.com", "Ben", "pw-pw-pw-1", "user").unwrap();
    defaults::ensure(s, ben.id, "en").unwrap();
    assert!(s.dms_labels(ben.id).unwrap().iter().any(|l| l.name == "Invoice" && l.algorithm == "auto" && !l.matching.is_empty()));
}

fn label(s: &Store, owner: i64, kind: &str, name: &str, words: &str) -> i64 {
    s.dms_save_label(owner, 0, kind, name, "", words, if words.is_empty() { "none" } else { "any" }, true, false).unwrap()
}

/// A document without a file, waiting to be read.
fn paper(s: &Store, owner: i64, name: &str) -> i64 {
    s.dms_add(owner, owner, name, "text/plain", 3, name, "upload").unwrap()
}

fn asn(n: i64) -> Update {
    Update { asn: Some(n), ..Default::default() }
}

#[test]
fn an_archive_has_its_limits() {
    let (s, owner) = crate::store::test_store();
    let tags: Vec<i64> = (0..=MAX_TAGS).map(|i| label(&s, owner.id, "tag", &format!("Tag {i}"), "")).collect();
    let id = paper(&s, owner.id, "a.txt");
    let with = |tags: &[i64]| Update { tags: Some(tags.to_vec()), ..Default::default() };

    // Tags: a hundred, whichever way they come.
    let e = s.dms_update(id, &with(&tags)).unwrap_err();
    assert_eq!(e.to_string(), "A document can have at most 100 tags.");
    assert!(s.dms_doc(id).unwrap().unwrap().tags.is_empty());
    assert_eq!(s.dms_update(id, &with(&[tags[..MAX_TAGS].to_vec(), tags[..50].to_vec()].concat())).unwrap().tags.len(), MAX_TAGS);
    s.dms_add_tags(id, &tags).unwrap();
    assert_eq!(s.dms_doc(id).unwrap().unwrap().tags.len(), MAX_TAGS);
    // Only the archive's own, and only tags.
    let anna = s.create_user("anna@example.com", "Anna", "pw-pw-pw-1", "user").unwrap();
    let hers = label(&s, anna.id, "tag", "Annas", "");
    let sender = label(&s, owner.id, "correspondent", "Bank", "");
    let other = paper(&s, owner.id, "b.txt");
    s.dms_add_tags(other, &[hers, sender, tags[0], 999_999]).unwrap();
    assert_eq!(s.dms_doc(other).unwrap().unwrap().tags, [tags[0]]);
    for wrong in [with(&[hers]), with(&[sender]), Update { correspondent: Some(tags[0]), ..Default::default() }, Update { doc_type: Some(sender), ..Default::default() }] {
        assert_eq!(s.dms_update(other, &wrong).unwrap_err().to_string(), "The archive doesn't have this label.");
    }

    // A serial number belongs to one document, also when two ask for it at
    // the same moment.
    for n in 1..=20 {
        let got = std::thread::scope(|t| {
            let (one, two) = (t.spawn(|| s.dms_update(id, &asn(n)).is_ok()), t.spawn(|| s.dms_update(other, &asn(n)).is_ok()));
            (one.join().unwrap(), two.join().unwrap())
        });
        assert_ne!(got.0, got.1, "{n}");
    }
    assert!(s.dms_update(id, &asn(MAX_ASN)).is_ok() && s.dms_update(id, &asn(MAX_ASN + 1)).is_err());

    // Documents: so many in one archive, also at the same moment.
    let of = |owner: i64| s.db_read().query_one("SELECT COUNT(*) FROM dms_docs WHERE owner_id = ?1", [owner], |r| r.get::<_, i64>(0)).unwrap();
    while of(owner.id) < MAX_DOCS - 1 {
        paper(&s, owner.id, "more.txt");
    }
    let added = std::thread::scope(|t| [0; 4].map(|_| t.spawn(|| s.dms_add(owner.id, owner.id, "x", "text/plain", 1, "x", "upload").is_ok())).map(|h| h.join().unwrap()));
    assert_eq!((added.iter().filter(|ok| **ok).count(), of(owner.id)), (1, MAX_DOCS));
    paper(&s, anna.id, "hers.txt");
    // Text: a million characters of it.
    s.dms_set_text(id, &"ä".repeat(MAX_CONTENT + 5), "ready").unwrap();
    assert_eq!(s.dms_content(id).unwrap().chars().count(), MAX_CONTENT);
}

#[test]
fn accounts_take_turns_and_the_bin_keeps_its_time() {
    let (s, owner) = crate::store::test_store();
    let anna = s.create_user("anna@example.com", "Anna", "pw-pw-pw-1", "user").unwrap();
    let many: Vec<i64> = (0..6).map(|i| paper(&s, owner.id, &format!("{i}.txt"))).collect();
    let hers = paper(&s, anna.id, "a.txt");
    s.dms_set_text(many[0], "", "ocr").unwrap();
    // The first of each, those not read at all before scans.
    let turn = |n| s.dms_pending(n).unwrap().into_iter().map(|(id, _, _)| id).collect::<Vec<_>>();
    assert_eq!(turn(2), [many[1], hers]);
    assert_eq!(turn(10), [many[1], hers, many[2], many[3], many[4], many[5], many[0]]);

    // Thrown away twice, a document goes when the first time says.
    s.dms_trash(hers, true).unwrap();
    s.db().execute("UPDATE dms_docs SET deleted = 1000 WHERE id = ?1", [hers]).unwrap();
    s.dms_trash(hers, true).unwrap();
    let since = || s.dms_doc(hers).unwrap().unwrap().deleted;
    assert_eq!(since(), 1000);
    assert_eq!(s.dms_trashed_before(2000).unwrap(), [(anna.id, hers)]);
    s.dms_trash_all(&[hers, many[0]], false).unwrap();
    assert_eq!(since(), 0);
    assert_eq!(turn(1), [many[1]]);
}

/// Assigning never undoes what a person filed meanwhile, also not within
/// the second the document came in.
#[test]
fn a_person_filing_meanwhile_knows_better() {
    let (s, owner) = crate::store::test_store();
    let (bank, power) = (label(&s, owner.id, "correspondent", "Bank", "konto"), label(&s, owner.id, "correspondent", "Stadtwerke", ""));
    let (paid, later) = (label(&s, owner.id, "tag", "Bezahlt", ""), label(&s, owner.id, "tag", "Konto", "konto"));
    // Some that take a while.
    for i in 0..40 {
        s.dms_save_label(owner.id, 0, "tag", &format!("Ähnlich {i}"), "", &format!("Kundennummer {i}{i}{i} Vertragsbeginn"), "fuzzy", true, false).unwrap();
    }
    let text = "Kontoauszug vom Konto 4711 und Kundennummern mit Vertragsende ".repeat(40);
    for round in 0..12 {
        let id = paper(&s, owner.id, &format!("{round}.txt"));
        s.dms_set_text(id, &text, "ready").unwrap();
        std::thread::scope(|t| {
            t.spawn(|| classify(&s, id, None).unwrap());
            std::thread::sleep(Duration::from_millis(round * 2));
            s.dms_update(id, &Update { correspondent: Some(power), tags: Some(vec![paid]), ..Default::default() }).unwrap();
        });
        let d = s.dms_doc(id).unwrap().unwrap();
        assert!(d.correspondent == power && d.tags.contains(&paid), "{round}: {d:?}");
        // Not filed by anybody, the rule does.
        s.dms_update(id, &Update { correspondent: Some(0), tags: Some(vec![]), ..Default::default() }).unwrap();
        classify(&s, id, None).unwrap();
        let d = s.dms_doc(id).unwrap().unwrap();
        assert_eq!((d.correspondent, d.tags), (bank, vec![later]));
    }
}

#[test]
fn learning_rests_and_starts_over() {
    let (s, owner) = crate::store::test_store();
    let power = s.dms_save_label(owner.id, 0, "correspondent", "Stadtwerke", "", "", "auto", true, false).unwrap();
    let file = |n: i32| {
        let id = paper(&s, owner.id, &format!("{n}.txt"));
        s.dms_set_text(id, &letter("stadtwerke", "rechnung", &n.to_string()), "ready").unwrap();
        s.dms_update(id, &Update { correspondent: Some(power), ..Default::default() }).unwrap();
        id
    };
    let _: Vec<i64> = (0..3).map(file).collect();
    assert_eq!(s.dms_stale_archives().unwrap(), [owner.id]);
    train(&s, owner.id, false).unwrap();
    let docs = || s.dms_model(owner.id).unwrap().unwrap().docs;
    assert_eq!(docs(), 3);

    // It took an hour: what comes next waits, unless somebody asks.
    s.db().execute("UPDATE dms_models SET info = '{\"took\":3600000,\"info\":null}' WHERE owner_id = ?1", [owner.id]).unwrap();
    file(3);
    train(&s, owner.id, false).unwrap();
    assert_eq!(docs(), 3);
    train(&s, owner.id, true).unwrap();
    assert_eq!(docs(), 4);

    // A changed label is learned anew.
    let changed = || s.db_read().query_one("SELECT stale FROM dms_models WHERE owner_id = ?1", [owner.id], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(changed(), 0);
    s.dms_save_label(owner.id, power, "correspondent", "Stadtwerke", "", "strom", "any", true, false).unwrap();
    assert_eq!((changed(), s.dms_stale_archives().unwrap()), (1, vec![owner.id]));
    train(&s, owner.id, true).unwrap();
    assert!(model(&s, owner.id).unwrap().unwrap().predict(&letter("stadtwerke", "rechnung", "")).correspondent.is_none());
    s.dms_save_label(owner.id, power, "correspondent", "Stadtwerke", "", "", "auto", true, false).unwrap();

    // What an earlier version learned is of another form.
    s.db().execute("UPDATE dms_models SET hash = 'abc', model = '{\"docs\":3,\"vocab\":{}}', stale = 0 WHERE owner_id = ?1", [owner.id]).unwrap();
    assert_eq!(s.dms_stale_archives().unwrap(), [owner.id]);
    assert_eq!(learning_json(&s, owner.id).unwrap()["active"], false);
    let m = model(&s, owner.id).unwrap().unwrap();
    assert_eq!(m.predict(&letter("stadtwerke", "rechnung", "")).correspondent.map(|p| p.id), Some(power));
    assert_eq!(learning_json(&s, owner.id).unwrap()["active"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn pictures_have_a_preview_while_they_are_there() {
    use crate::webmail::dms_api::thumb;
    let (app, owner) = crate::app::App::test();
    let picture = |alpha: bool| {
        let mut data = std::io::Cursor::new(Vec::new());
        let p = if alpha { image::DynamicImage::new_rgba8(900, 600) } else { image::DynamicImage::new_rgb8(900, 600) };
        p.write_to(&mut data, image::ImageFormat::Png).unwrap();
        data.into_inner()
    };
    let file = |name: &str, data: &[u8]| file_document(&app, owner.id, owner.id, name, "", data, "upload").unwrap();
    let kept = || std::fs::read_dir(dir(&app).join("thumbs")).map_or(0, |d| d.count());
    for (alpha, ct) in [(false, "image/jpeg"), (true, "image/png")] {
        let id = file("Foto.png", &picture(alpha));
        for _ in 0..2 {
            let r = thumb(&app, &owner, &id.to_string()).await;
            assert_eq!((r.status().as_u16(), r.headers()["content-type"].to_str().unwrap()), (200, ct));
            let data = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
            assert_eq!(image::load_from_memory(&data).unwrap().width(), 480);
        }
        assert_eq!(kept(), 1);
        purge(&app, owner.id, id).unwrap();
        assert_eq!(kept(), 0);
    }
    // One that isn't a picture is tried once.
    let id = file("Foto.jpg", b"nothing to see");
    for _ in 0..2 {
        assert_eq!(thumb(&app, &owner, &id.to_string()).await.status().as_u16(), 404);
    }
    assert!(thumb_path(&app, id).with_extension("none").exists());
    // Nor is anybody else shown one.
    let anna = app.store.create_user("anna@example.com", "Anna", "pw-pw-pw-1", "user").unwrap();
    let id = file("Foto.png", &picture(false));
    assert_eq!(thumb(&app, &anna, &id.to_string()).await.status().as_u16(), 404);
}

/// Files and folders of Files, taken into the archive.
#[tokio::test(flavor = "multi_thread")]
async fn folders_come_with_their_names_as_tags() {
    use crate::webmail::{dms_api, drive_api::store_new_file};
    let (app, owner) = crate::app::App::test();
    let s = &app.store;
    let drive = s.ensure_personal_drive(owner.id).unwrap();
    let folder = |parent, name: &str| s.create_drive_folder(drive, parent, name, owner.id).unwrap();
    let put = |parent, name: &str| store_new_file(&app, &owner, drive, Some(parent), name, "text/plain", name.as_bytes()).unwrap();
    let take = |body: Value| crate::blocking(|| dms_api::from_drive(&app, &owner, &axum::body::Bytes::from(body.to_string())));
    let house = folder(None, "Haus");
    let power = folder(Some(house), "Strom");
    put(house, "a.txt");
    put(power, "b.txt");
    s.dms_mark_seeded(owner.id).unwrap();
    let had = label(s, owner.id, "tag", "HAUS", "");

    // A copy: the folder stays.
    let r = take(json!({ "items": [house], "keep": true })).unwrap();
    assert_eq!((r["filed"].as_i64(), r["known"].as_i64(), r["failed"].as_array().unwrap().len()), (Some(2), Some(0), 0));
    let tags = s.dms_label_list(owner.id).unwrap();
    let new = tags.iter().find(|t| t.name == "Strom").unwrap().id;
    let filed = |name: &str| s.dms_find(owner.id, &Filter { query: name.into(), limit: 10, ..Default::default() }).unwrap().0;
    assert_eq!((tags.len(), filed("a.txt")[0].tags.clone(), filed("b.txt")[0].tags.clone()), (2, vec![had], vec![had, new]));
    assert!(s.trashed_at(house).unwrap().is_none());
    // Moved: what is in the archive already is marked, and the folder goes.
    let r = take(json!({ "items": [house] })).unwrap();
    assert_eq!((r["filed"].as_i64(), r["known"].as_i64()), (Some(2), Some(2)));
    assert!(s.trashed_at(house).unwrap().is_some());

    // One file can't be filed (it isn't there): the folder stays where it is.
    let other = folder(None, "Auto");
    let lost = put(other, "c.txt");
    put(other, "d.txt");
    std::fs::remove_file(crate::webmail::drive_api::file_path(&app, drive, lost)).unwrap();
    let r = take(json!({ "items": [other] })).unwrap();
    assert_eq!((r["filed"].as_i64(), r["failed"].clone()), (Some(1), json!(["c.txt"])));
    assert!(s.trashed_at(other).unwrap().is_none());

    // More than one request takes: said before anything is filed.
    let large = folder(None, "Viel");
    for i in 0..48 {
        folder(Some(large), &format!("Leer {i}"));
    }
    let docs = || s.db_read().query_one("SELECT COUNT(*) FROM dms_docs", params![], |r| r.get::<_, i64>(0)).unwrap();
    let before = docs();
    assert_eq!(take(json!({ "items": [other, large] })).unwrap_err(), (axum::http::StatusCode::BAD_REQUEST, "At most 50 files and folders at once.".into()));
    assert_eq!(take(json!({ "items": vec![other; 501] })).unwrap_err().0.as_u16(), 400);
    assert_eq!((docs(), take(json!({ "items": [large] })).unwrap()["filed"].as_i64()), (before, Some(0)));
    assert!(s.trashed_at(large).unwrap().is_some());
}

/// What the web app does with many documents at once.
#[tokio::test(flavor = "multi_thread")]
async fn many_documents_at_once() {
    use crate::webmail::dms_api;
    let (app, owner) = crate::app::App::test();
    let s = &app.store;
    let anna = s.create_user("anna@example.com", "Anna", "pw-pw-pw-1", "user").unwrap();
    let anna = s.user(anna.id).unwrap().unwrap();
    let (tag, inbox) = (label(s, owner.id, "tag", "Rot", ""), s.dms_save_label(owner.id, 0, "tag", "Eingang", "", "", "none", true, true).unwrap());
    let bank = label(s, owner.id, "correspondent", "Bank", "konto");
    let ids: Vec<i64> = (0..4).map(|i| paper(s, owner.id, &format!("{i}.txt"))).collect();
    let hers = paper(s, anna.id, "hers.txt");
    let bulk = |user: &crate::store::User, body: Value| crate::blocking(|| dms_api::bulk(&app, user, &axum::body::Bytes::from(body.to_string()))).map(|v| v["changed"].as_i64().unwrap()).map_err(|(code, _)| code.as_u16());
    let tags = |id: i64| s.dms_doc(id).unwrap().unwrap().tags;

    // What isn't one's own to see is left out, like what is gone.
    assert_eq!(bulk(&owner, json!({ "ids": [ids[0], hers, 999_999, ids[0]], "addTags": [tag] })), Ok(1));
    assert_eq!((tags(ids[0]), tags(hers)), (vec![tag, inbox], vec![]));
    // What one sees but can't change stops all of it.
    s.dms_share(anna.id, 0, owner.id, false).unwrap();
    assert_eq!(bulk(&owner, json!({ "ids": [ids[1], hers], "addTags": [tag] })), Err(403));
    assert_eq!(bulk(&owner, json!({ "ids": [ids[1], hers], "delete": true })), Err(403));
    assert_eq!((tags(ids[1]), s.dms_doc(ids[1]).unwrap().unwrap().deleted), (vec![inbox], 0));
    // A document shared alone: into the bin, but no labels of its archive.
    s.dms_share(owner.id, ids[1], anna.id, true).unwrap();
    assert_eq!(bulk(&anna, json!({ "ids": [ids[1]], "addTags": [tag] })), Err(403));
    assert_eq!(bulk(&anna, json!({ "ids": [ids[1]], "delete": true })), Ok(1));
    assert_eq!((bulk(&anna, json!({ "ids": [ids[1]], "restore": true })), bulk(&anna, json!({ "ids": [ids[1]], "purge": true }))), (Ok(0), Ok(0)));
    assert_eq!(bulk(&owner, json!({ "ids": [ids[0], ids[1]], "purge": true })), Err(403));
    assert_eq!(bulk(&owner, json!({ "ids": [ids[1]], "purge": true })), Ok(1));
    assert!(s.dms_doc(ids[1]).unwrap().is_none());

    // Out of the inbox and back, and assigned again.
    assert_eq!(bulk(&owner, json!({ "ids": ids, "done": true })), Ok(3));
    assert_eq!((tags(ids[0]), tags(ids[2])), (vec![tag], vec![]));
    assert_eq!(bulk(&owner, json!({ "ids": [ids[2]], "inbox": true })), Ok(1));
    s.dms_set_text(ids[2], "Konto 4711", "ready").unwrap();
    assert_eq!((bulk(&owner, json!({ "ids": [ids[2]], "reassign": true })), s.dms_doc(ids[2]).unwrap().unwrap().correspondent, tags(ids[2])), (Ok(1), bank, vec![inbox]));
    assert_eq!(bulk(&owner, json!({ "ids": vec![ids[0]; 51], "done": true })), Err(400));
}
