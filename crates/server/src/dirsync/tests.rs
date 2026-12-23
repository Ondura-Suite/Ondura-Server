//! Directory sync against a small stand-in LDAP server (and, with
//! `ONDURA_TEST_LDAP=ldap://host:port`, against a real slapd loaded with
//! `docs`' example people).

use std::io::{Read, Write};
use std::net::TcpListener;

use crate::app::App;
use crate::smime::asn1;

use super::LdapSettings;

type Attrs = Vec<(&'static str, Vec<&'static str>)>;

fn entry(dn: &str, attrs: &Attrs) -> Vec<u8> {
    let list: Vec<Vec<u8>> = attrs.iter().map(|(k, vals)| asn1::seq(&[asn1::octets(k.as_bytes()), asn1::set_of(&vals.iter().map(|v| asn1::octets(v.as_bytes())).collect::<Vec<_>>())])).collect();
    asn1::tlv(0x64, &[asn1::octets(dn.as_bytes()), asn1::seq(&list)].concat())
}

fn result(tag: u8, code: u8) -> Vec<u8> {
    asn1::tlv(tag, &[asn1::tlv(0x0a, &[code]), asn1::octets(b""), asn1::octets(b"")].concat())
}

/// Answers bind and search like a directory with two people and a group.
fn fake_server(people: Vec<(&'static str, Attrs)>, groups: Vec<(&'static str, Attrs)>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let people = people.clone();
            let groups = groups.clone();
            std::thread::spawn(move || {
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let (id, op, used) = match asn1::parse(&buf) {
                        Ok(n) if n.raw.len() <= buf.len() => {
                            let id = n.children[0].small_int().unwrap();
                            let op = n.children[1].clone();
                            (id, (op.tag, op.raw.to_vec()), n.raw.len())
                        }
                        _ => {
                            let Ok(k) = s.read(&mut chunk) else { return };
                            if k == 0 {
                                return;
                            }
                            buf.extend_from_slice(&chunk[..k]);
                            continue;
                        }
                    };
                    buf.drain(..used);
                    let reply = |op: Vec<u8>| asn1::seq(&[asn1::small_uint(id), op]);
                    let mut out = Vec::new();
                    match op.0 {
                        0x60 => {
                            let n = asn1::parse(&op.1).unwrap();
                            let dn = String::from_utf8_lossy(&n.children[1].bytes()).to_string();
                            let pw = String::from_utf8_lossy(&n.children[2].bytes()).to_string();
                            let ok = (dn == "cn=svc,dc=example,dc=com" && pw == "pw") || (dn == "uid=erika,ou=people,dc=example,dc=com" && pw == "geheim1");
                            out.extend(reply(result(0x61, if ok { 0 } else { 49 })));
                        }
                        0x63 => {
                            let n = asn1::parse(&op.1).unwrap();
                            let wanted: Vec<String> = n.children[7].children.iter().map(|a| String::from_utf8_lossy(&a.bytes()).to_string()).collect();
                            let list = if wanted.iter().any(|a| a == "member") || wanted == ["cn"] { &groups } else { &people };
                            for (dn, attrs) in list {
                                out.extend(reply(entry(dn, attrs)));
                            }
                            out.extend(reply(result(0x65, 0)));
                        }
                        _ => return,
                    }
                    if s.write_all(&out).is_err() {
                        return;
                    }
                }
            });
        }
    });
    format!("ldap://127.0.0.1:{port}")
}

fn settings(url: String) -> LdapSettings {
    LdapSettings {
        enabled: true,
        url,
        bind_dn: "cn=svc,dc=example,dc=com".into(),
        bind_password: "pw".into(),
        base_dn: "dc=example,dc=com".into(),
        group_filter: "(objectClass=groupOfNames)".into(),
        sign_in: true,
        disable_missing: true,
        ..Default::default()
    }
}

#[test]
fn sync_accounts_groups_and_sign_in() {
    let erika: Attrs = vec![
        ("mail", vec!["Erika@example.com"]),
        ("displayName", vec!["Erika Mustermann"]),
        ("title", vec!["Leiterin Vertrieb"]),
        ("department", vec!["Vertrieb"]),
        ("telephoneNumber", vec!["+49 681 1"]),
        ("objectGUID", vec!["0123456789abcdef"]),
        ("proxyAddresses", vec!["SMTP:erika@example.com", "smtp:e.mustermann@example.com", "smtp:erika@elsewhere.org"]),
        ("userAccountControl", vec!["512"]),
    ];
    let jan: Attrs = vec![("mail", vec!["jan@example.com"]), ("cn", vec!["Jan Schmidt"]), ("manager", vec!["UID=erika,ou=people,dc=example,dc=com"]), ("entryUUID", vec!["5d1c-77"]), ("userAccountControl", vec!["514"])];
    let ext: Attrs = vec![("mail", vec!["ext@elsewhere.org"]), ("cn", vec!["Extern"])];
    let group: Attrs = vec![("cn", vec!["Vertrieb Team"]), ("member", vec!["uid=erika,ou=people,dc=example,dc=com", "uid=jan,ou=people,dc=example,dc=com", "uid=ext,ou=people,dc=example,dc=com"])];
    let url = fake_server(
        vec![("uid=erika,ou=people,dc=example,dc=com", erika), ("uid=jan,ou=people,dc=example,dc=com", jan), ("uid=ext,ou=people,dc=example,dc=com", ext)],
        vec![("cn=vertrieb,ou=groups,dc=example,dc=com", group)],
    );
    let (app, _) = App::test();
    let mut s = settings(url.clone());
    assert_eq!(super::test(&s).unwrap(), (3, 1));
    s.bind_password = "wrong".into();
    assert!(super::test(&s).unwrap_err().to_string().contains("invalid credentials"));
    app.update_settings(&crate::app::SettingsOverrides { ldap: Some(settings(url)), ..Default::default() }).unwrap();

    let r = super::run(&app);
    assert_eq!(r.error, None);
    assert_eq!((r.entries, r.created, r.skipped, r.groups), (3, 2, 1, 1), "{r:?}");
    let erika = app.store.user_by_email("erika@example.com").unwrap().unwrap();
    assert_eq!(erika.name, "Erika Mustermann");
    assert!(erika.enabled);
    let p = app.store.profile(erika.id).unwrap();
    assert_eq!((p.title.as_str(), p.department.as_str(), p.phone.as_str()), ("Leiterin Vertrieb", "Vertrieb", "+49 681 1"));
    assert_eq!(app.store.resolve_address("e.mustermann@example.com").unwrap().map(|(i, _)| i), Some(erika.id));
    let jan = app.store.user_by_email("jan@example.com").unwrap().unwrap();
    assert!(!jan.enabled, "disabled in AD");
    assert_eq!(app.store.profile(jan.id).unwrap().manager, "erika@example.com");
    let g = app.store.group_by_address("vertrieb-team@example.com").unwrap().unwrap();
    assert_eq!(app.store.group_members(g.id).unwrap().len(), 2);

    // Passwords are checked by the directory, also when the person confirms
    // something with it in the settings. It can't be changed here.
    assert!(matches!(crate::auth::check_own_password(&app.store, &erika, "geheim1"), Ok(true)));
    assert!(matches!(crate::auth::check_own_password(&app.store, &erika, "falsch"), Ok(false)));
    assert!(super::has_password(&app.store, erika.id));
    let (_, other) = App::test();
    assert!(!super::has_password(&app.store, other.id));
    assert!(crate::auth::login(&app.store, "erika@example.com", "geheim1", None).is_ok());
    assert!(crate::auth::login(&app.store, "erika@example.com", "falsch", None).is_err());
    assert!(crate::auth::login(&app.store, "erika@example.com", "", None).is_err());

    // A second run changes nothing; then people leave the directory.
    let r = super::run(&app);
    assert_eq!((r.created, r.updated), (0, 0), "{r:?}");
}

/// A directory that can't be reached says nothing about a password: no one
/// is locked out over it, and the others don't wait for it.
#[test]
fn an_unreachable_directory_locks_nobody_out() {
    let erika: Attrs = vec![("mail", vec!["erika@example.com"]), ("displayName", vec!["Erika"]), ("entryUUID", vec!["e-1"])];
    let url = fake_server(vec![("uid=erika,ou=people,dc=example,dc=com", erika)], vec![]);
    let (app, local) = App::test();
    let set = |url: String| app.update_settings(&crate::app::SettingsOverrides { ldap: Some(settings(url)), ..Default::default() }).unwrap();
    set(url.clone());
    assert_eq!(super::run(&app).error, None);
    // Nothing listens there.
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    set(format!("ldap://127.0.0.1:{port}"));
    let sign_in = |who: &str, pw: &str| crate::auth::login(&app.store, who, pw, Some("203.0.113.77".parse().unwrap()));
    for _ in 0..25 {
        let e = sign_in("erika@example.com", "geheim1").unwrap_err();
        assert!(matches!(e, crate::auth::LoginError::Internal(_)), "{e}");
        assert!(e.later().is_some_and(|why| !why.contains("Too many")));
    }
    assert!(sign_in(&local.email, "secret").is_ok());
    // Back again: the right password works at once, a wrong one is wrong.
    set(url);
    assert!(matches!(sign_in("erika@example.com", "falsch"), Err(crate::auth::LoginError::Invalid)));
    assert!(sign_in("erika@example.com", "geheim1").is_ok());
}

/// An entry with an address no account can have is left out; the others are
/// kept in step all the same.
#[test]
fn one_broken_entry_does_not_stop_the_sync() {
    let person = |mail: &'static str, id: &'static str| -> Attrs { vec![("mail", vec![mail]), ("displayName", vec!["X"]), ("entryUUID", vec![id])] };
    let (app, _) = App::test();
    let run = |people: Vec<(&'static str, Attrs)>| {
        app.update_settings(&crate::app::SettingsOverrides { ldap: Some(settings(fake_server(people, vec![]))), ..Default::default() }).unwrap();
        super::run(&app)
    };
    let enabled = |who: &str| app.store.user_by_email(who).unwrap().unwrap().enabled;
    run(vec![("uid=a", person("anna@example.com", "1")), ("uid=b", person("ben@example.com", "2")), ("uid=c", person("clara@example.com", "3"))]);
    // Ben left; Anna's entry got an address that can't be.
    let r = run(vec![("uid=a", person("an na@example.com", "1")), ("uid=c", person("clara@example.com", "3")), ("uid=d", person("dora@example.com", "4"))]);
    assert_eq!((r.error, r.skipped, r.created, r.disabled), (None, 1, 1, 1));
    assert_eq!((enabled("anna@example.com"), enabled("ben@example.com"), enabled("clara@example.com"), enabled("dora@example.com")), (true, false, true, true));
}

/// A second entry with the address of an account doesn't get at it.
#[test]
fn an_address_stays_with_its_entry() {
    let boss: Attrs = vec![("mail", vec!["erika@example.com"]), ("cn", vec!["Erika"]), ("entryUUID", vec!["e-1"])];
    let copy: Attrs = vec![("mail", vec!["erika@example.com"]), ("cn", vec!["Jan"]), ("entryUUID", vec!["j-1"])];
    let (app, _) = App::test();
    let sync = |people: Vec<(&'static str, Attrs)>| {
        let mut s = settings(fake_server(people, vec![]));
        s.group_filter.clear();
        app.update_settings(&crate::app::SettingsOverrides { ldap: Some(s), ..Default::default() }).unwrap();
        super::run(&app)
    };
    const ERIKA: &str = "uid=erika,ou=people,dc=example,dc=com";
    const JAN: &str = "uid=jan,ou=people,dc=example,dc=com";
    assert_eq!(sync(vec![(ERIKA, boss.clone())]).created, 1);
    let id = app.store.user_by_email("erika@example.com").unwrap().unwrap().id;
    // In whichever order the directory lists them.
    for people in [vec![(ERIKA, boss.clone()), (JAN, copy.clone())], vec![(JAN, copy.clone()), (ERIKA, boss)]] {
        let r = sync(people);
        assert_eq!((r.created, r.skipped, r.error), (0, 1, None));
        assert_eq!(app.store.ldap_dn(id).unwrap().as_deref(), Some(ERIKA));
        assert_eq!(app.store.user(id).unwrap().unwrap().name, "Erika");
    }
    // Once the old entry is gone (made anew after a move, say) the other
    // one with the address takes its place.
    assert_eq!(sync(vec![(JAN, copy)]).skipped, 0);
    assert_eq!(app.store.ldap_dn(id).unwrap().as_deref(), Some(JAN));
}

#[test]
fn people_who_left_are_switched_off() {
    let one: Attrs = vec![("mail", vec!["anna@example.com"]), ("cn", vec!["Anna"]), ("entryUUID", vec!["a"])];
    let two: Attrs = vec![("mail", vec!["ben@example.com"]), ("cn", vec!["Ben"]), ("entryUUID", vec!["b"])];
    let (app, _) = App::test();
    let both = fake_server(vec![("uid=anna,dc=example,dc=com", one.clone()), ("uid=ben,dc=example,dc=com", two)], vec![]);
    let mut s = settings(both);
    s.group_filter.clear();
    app.update_settings(&crate::app::SettingsOverrides { ldap: Some(s.clone()), ..Default::default() }).unwrap();
    assert_eq!(super::run(&app).created, 2);
    s.url = fake_server(vec![("uid=anna,dc=example,dc=com", one)], vec![]);
    app.update_settings(&crate::app::SettingsOverrides { ldap: Some(s.clone()), ..Default::default() }).unwrap();
    let r = super::run(&app);
    assert_eq!(r.disabled, 1, "{r:?}");
    assert!(!app.store.user_by_email("ben@example.com").unwrap().unwrap().enabled);
    // Finding nobody switches nobody off.
    s.url = fake_server(vec![], vec![]);
    app.update_settings(&crate::app::SettingsOverrides { ldap: Some(s), ..Default::default() }).unwrap();
    assert_eq!(super::run(&app).disabled, 0);
    assert!(app.store.user_by_email("anna@example.com").unwrap().unwrap().enabled);
}

/// Whoever may enter addresses in the directory doesn't administer this
/// server with that.
#[test]
fn an_administrator_is_not_taken_over() {
    let entry = |mail: &'static str, id: &'static str| -> Attrs { vec![("mail", vec![mail]), ("cn", vec!["Erika"]), ("entryUUID", vec![id])] };
    let (app, admin) = App::test();
    app.store.update_user(admin.id, None, None, Some(true), None).unwrap();
    let sync = |people: Vec<(&'static str, Attrs)>| {
        let mut s = settings(fake_server(people, vec![]));
        s.group_filter.clear();
        app.update_settings(&crate::app::SettingsOverrides { ldap: Some(s), ..Default::default() }).unwrap();
        super::run(&app)
    };
    const ERIKA: &str = "uid=erika,ou=people,dc=example,dc=com";
    let r = sync(vec![(ERIKA, entry("niklas@example.com", "n-1")), ("uid=ben", entry("ben@example.com", "b"))]);
    assert_eq!((r.created, r.skipped, r.error), (1, 1, None));
    assert_eq!((app.store.ldap_dn(admin.id).unwrap(), app.store.user(admin.id).unwrap().unwrap().name), (None, "Niklas Linz".to_string()));
    let sign_in = |pw: &str| crate::auth::login(&app.store, "niklas@example.com", pw, None);
    assert!(sign_in("geheim1").is_err() && sign_in("secret").is_ok());

    // Linked before getting the rights, the account is the directory's
    // already: also when its entry was made anew.
    app.store.update_user(admin.id, None, None, Some(false), None).unwrap();
    assert_eq!(sync(vec![(ERIKA, entry("niklas@example.com", "n-1"))]).skipped, 0);
    app.store.update_user(admin.id, None, None, Some(true), None).unwrap();
    assert_eq!(sync(vec![(ERIKA, entry("niklas@example.com", "n-2"))]).skipped, 0);
    assert!(sign_in("geheim1").is_ok());
    // The last administrator stays on, gone from the directory or not.
    let mut off = entry("niklas@example.com", "n-2");
    off.push(("userAccountControl", vec!["514"]));
    for people in [vec![(ERIKA, off)], vec![("uid=ben", entry("ben@example.com", "b"))]] {
        let r = sync(people);
        assert_eq!((r.disabled, r.error), (0, None));
        assert!(app.store.user(admin.id).unwrap().unwrap().enabled);
    }
    app.store.update_user(app.store.user_by_email("ben@example.com").unwrap().unwrap().id, None, None, Some(true), Some(true)).unwrap();
    assert_eq!(sync(vec![("uid=ben", entry("ben@example.com", "b"))]).disabled, 1);
}

/// Lists follow their groups, and what an administrator did stays.
#[test]
fn lists_follow_their_groups() {
    const ANNA: &str = "uid=anna,dc=example,dc=com";
    const BEN: &str = "uid=ben,dc=example,dc=com";
    let person = |mail: &'static str, id: &'static str| -> Attrs { vec![("mail", vec![mail]), ("cn", vec![id]), ("entryUUID", vec![id])] };
    let group = |cn: &'static str, id: &'static str, members: Vec<&'static str>| -> (&'static str, Attrs) { (id, vec![("cn", vec![cn]), ("entryUUID", vec![id]), ("member", members)]) };
    let (app, _) = App::test();
    let store = &app.store;
    let sync = |groups: Vec<(&'static str, Attrs)>| {
        let people = vec![(ANNA, person("anna@example.com", "a")), (BEN, person("ben@example.com", "b"))];
        app.update_settings(&crate::app::SettingsOverrides { ldap: Some(settings(fake_server(people, groups))), ..Default::default() }).unwrap();
        let r = super::run(&app);
        assert_eq!(r.error, None);
        r.groups
    };
    let list = |address: &str| store.group_by_address(address).unwrap().map(|g| store.group_members(g.id).unwrap());
    let sales = || group("Vertrieb", "g-1", vec![ANNA]);
    // A name with a meaning outside doesn't become the address, a team's
    // address and an account's aren't taken, and a second group with the
    // same name doesn't get the list.
    store.add_group("team@example.com", "Team", "team", "org", 0, 0).unwrap();
    let mut named = group("IT", "g-7", vec![ANNA]);
    named.1.push(("mail", vec!["hostmaster@example.com"]));
    let kept = sync(vec![sales(), group("Postmaster", "g-2", vec![ANNA]), group("Team", "g-3", vec![ANNA]), group("Niklas", "g-4", vec![ANNA]), group("vertrieb", "g-5", vec![BEN]), named]);
    assert_eq!((kept, list("hostmaster@example.com")), (2, None));
    assert!(list("postmaster@example.com").is_none() && list("postmaster-group@example.com").is_some());
    assert_eq!((list("team@example.com"), list("vertrieb@example.com")), (Some(vec![]), Some(vec!["anna@example.com".to_string()])));

    // By hand: somebody outside, a list of its own, Ben. The people are the
    // directory's, the rest stays.
    store.add_group("alle@example.com", "Alle", "list", "org", 0, 0).unwrap();
    let id = store.group_by_address("vertrieb@example.com").unwrap().unwrap().id;
    store.set_group_members(id, &["alle@example.com".into(), "ben@example.com".into(), "kunde@partner.de".into()]).unwrap();
    assert_eq!(sync(vec![group("vertrieb", "g-5", vec![BEN]), sales()]), 1);
    let theirs = vec!["alle@example.com".to_string(), "anna@example.com".into(), "kunde@partner.de".into()];
    assert_eq!(list("vertrieb@example.com"), Some(theirs.clone()));
    assert!(list("postmaster-group@example.com").is_none(), "its group is gone");

    // More members than the directory names at once, and no group at all:
    // nothing is known, so nothing changes.
    let mut large = sales();
    large.1.retain(|(k, _)| *k != "member");
    large.1.push(("member;range=0-1499", vec![BEN]));
    assert_eq!((sync(vec![large]), sync(vec![])), (0, 0));
    assert_eq!(list("vertrieb@example.com"), Some(theirs));
    assert_eq!(sync(vec![group("Lager", "g-6", vec![BEN])]), 1);
    assert_eq!(list("vertrieb@example.com"), None);
}

/// A database that can't answer switches nobody off either: the entries are
/// there, only their accounts can't be found.
#[test]
fn a_database_that_is_away_switches_nobody_off() {
    let people = vec![
        ("uid=anna,dc=example,dc=com", vec![("mail", vec!["anna@example.com"]), ("cn", vec!["Anna"]), ("entryUUID", vec!["a"])]),
        ("uid=ben,dc=example,dc=com", vec![("mail", vec!["ben@example.com"]), ("cn", vec!["Ben"]), ("entryUUID", vec!["b"])]),
    ];
    let (app, _) = App::test();
    let mut s = settings(fake_server(people, vec![]));
    s.group_filter.clear();
    app.update_settings(&crate::app::SettingsOverrides { ldap: Some(s), ..Default::default() }).unwrap();
    assert_eq!(super::run(&app).created, 2);
    for table in ["domains", "users", "aliases"] {
        let away = app.store.take_away(table);
        let r = super::run(&app);
        drop(away);
        assert_eq!((r.disabled, r.created), (0, 0), "{table}: {r:?}");
        assert!(r.error.is_some() || r.skipped == 2 || table == "aliases", "{table}: {r:?}");
        for who in ["anna@example.com", "ben@example.com"] {
            assert!(app.store.user_by_email(who).unwrap().unwrap().enabled, "{table}");
        }
    }
    let r = super::run(&app);
    assert_eq!((r.error, r.disabled, r.skipped), (None, 0, 0));
}

/// Against a real OpenLDAP (see the admin guide for the test data).
#[test]
fn real_directory() {
    let Ok(url) = std::env::var("ONDURA_TEST_LDAP") else { return };
    let (app, _) = App::test();
    let s = LdapSettings {
        enabled: true,
        url,
        bind_dn: "cn=admin,dc=example,dc=com".into(),
        bind_password: "secret".into(),
        base_dn: "dc=example,dc=com".into(),
        user_filter: "(&(objectClass=inetOrgPerson)(mail=*))".into(),
        group_filter: "(objectClass=groupOfNames)".into(),
        sign_in: true,
        ..Default::default()
    };
    app.update_settings(&crate::app::SettingsOverrides { ldap: Some(s), ..Default::default() }).unwrap();
    let r = super::run(&app);
    assert_eq!(r.error, None);
    assert_eq!((r.created, r.skipped, r.groups), (2, 1, 1), "{r:?}");
    assert!(crate::auth::login(&app.store, "jan@example.com", "geheim2", None).is_ok());
    assert!(crate::auth::login(&app.store, "jan@example.com", "x", None).is_err());
    let jan = app.store.user_by_email("jan@example.com").unwrap().unwrap();
    assert_eq!(app.store.profile(jan.id).unwrap().manager, "erika@example.com");
}

/// LDAPS against the real OpenLDAP with its own CA certificate.
#[test]
fn real_directory_over_tls() {
    let (Ok(url), Ok(ca)) = (std::env::var("ONDURA_TEST_LDAPS"), std::env::var("ONDURA_TEST_LDAPS_CA")) else { return };
    let mut s = LdapSettings { enabled: true, url, bind_dn: "cn=admin,dc=example,dc=com".into(), bind_password: "secret".into(), base_dn: "dc=example,dc=com".into(), ..Default::default() };
    // The Mozilla roots don't know the test CA.
    assert!(super::test(&s).is_err());
    s.ca_pem = std::fs::read_to_string(ca).unwrap();
    assert_eq!(super::test(&s).unwrap().0, 3);
    s.ca_pem.clear();
    s.skip_tls_check = true;
    assert_eq!(super::test(&s).unwrap().0, 3);
}
