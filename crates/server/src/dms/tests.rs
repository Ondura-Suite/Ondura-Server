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
    let mut samples = Vec::new();
    let senders = [("stadtwerke", 1), ("versicherung", 2), ("bank", 3), ("finanzamt", 4)];
    let kinds = [("rechnung", 11), ("vertrag", 12), ("info", 13)];
    for (i, (s, c)) in senders.iter().enumerate() {
        for (j, (k, t)) in kinds.iter().enumerate() {
            for n in 0..2 {
                let tags = if *k == "rechnung" { vec![21] } else { vec![] };
                samples.push(learn::Sample { text: letter(s, k, &format!("Vorgang {i}{j}{n} vom Monat {n}")), correspondent: *c, doc_type: *t, tags });
            }
        }
    }
    let m = learn::Model::train(&samples, &[1, 2, 3, 4], &[11, 12, 13], &[21]).unwrap();
    assert!(m.correspondent.accuracy >= 0.9, "{}", m.correspondent.accuracy);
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
    assert!(learn::Model::train(&samples[..2], &[1], &[], &[]).is_none());
}

#[test]
fn rules_find_their_documents() {
    let l = |algorithm: &str, m: &str, insensitive: bool| Label {
        id: 1, owner_id: 1, kind: "tag".into(), name: "x".into(), color: String::new(), matching: m.into(), algorithm: algorithm.into(), insensitive, inbox: false, docs: 0,
    };
    let text = "Rechnung der Stadtwerke München\nKundennummer: 4711";
    assert!(rule_matches(&l("any", "Telekom stadtwerke", true), text));
    assert!(!rule_matches(&l("any", "Telekom stadtwerke", false), text));
    assert!(rule_matches(&l("all", "rechnung \"stadtwerke münchen\"", true), text));
    assert!(!rule_matches(&l("all", "rechnung mahnung", true), text));
    // Whole words only.
    assert!(!rule_matches(&l("any", "stadt", true), text));
    assert!(rule_matches(&l("literal", "Kundennummer: 4711", true), text));
    assert!(rule_matches(&l("regex", r"kundennummer:\s*\d{4}", true), text));
    assert!(rule_matches(&l("fuzzy", "Stadtwerk Munchen", true), text));
    assert!(!rule_matches(&l("fuzzy", "Finanzamt Berlin", true), text));
    assert!(!rule_matches(&l("auto", "Rechnung", true), text));
    assert!(!rule_matches(&l("none", "Rechnung", true), text));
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
    assert_eq!(s.dms_trash_duplicates(owner.id).unwrap(), [copy]);
    assert_eq!(s.dms_archives(owner.id).unwrap()[0].dups, 0);
    s.dms_purge(copy).unwrap();

    // Filed by hand and checked (out of the inbox): learned from.
    for n in 0..3 {
        let id = file_document(&app, owner.id, owner.id, &format!("sw{n}.txt"), "text/plain", format!("Stadtwerke Musterstadt Stromrechnung Abschlag Zähler {n}").as_bytes(), "upload").unwrap();
        s.dms_update(id, &Update { correspondent: Some(sw), doc_type: Some(bill), tags: Some(vec![]), ..Default::default() }).unwrap();
    }
    let m = train(s, owner.id, false).unwrap().unwrap();
    assert_eq!(m.docs, 3);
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
    assert_eq!(s.dms_shared_docs(anna.id).unwrap(), [id]);
    assert_eq!(s.dms_archive_role(anna.id, owner.id).unwrap(), None);
    s.dms_share(owner.id, 0, anna.id, true).unwrap();
    assert_eq!(s.dms_archive_role(anna.id, owner.id).unwrap(), Some(Role::Editor));
    assert!(s.dms_shared_docs(anna.id).unwrap().is_empty());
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
    let model = train(s, owner.id, true).unwrap();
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
