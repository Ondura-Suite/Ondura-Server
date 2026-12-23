#!/usr/bin/env python3
"""Fills a fresh development server with demo data for the screenshots in
docs/screenshots (scripts/docs-screenshots.cjs).

    ondura-server -c dev.toml domain add example.com
    for each person below: ondura-server -c dev.toml user add <email> --name "<name>" --password "$PW"
    ondura-server -c dev.toml serve &
    python3 scripts/demo-data.py http://127.0.0.1:8080 "$PW"
    ondura-server -c dev.toml user admin anna.berger@example.com on

The last one after the script: it signs in with the account's password, which
administrators' apps can't.

Needs python-docx, openpyxl, python-pptx and reportlab (pip) for the office
files. Anna Berger is the one signed in on the screenshots.
"""
import base64
import io
import json
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timedelta, timezone
from email.message import EmailMessage
from email.utils import format_datetime, make_msgid
from zoneinfo import ZoneInfo

BASE = sys.argv[1].rstrip("/") if len(sys.argv) > 1 else "http://127.0.0.1:8080"
PW = sys.argv[2] if len(sys.argv) > 2 else "Demo-Passw0rd!"
TZ = ZoneInfo("Europe/Berlin")
PEOPLE = {
    "anna": ("anna.berger@example.com", "Anna Berger"),
    "jonas": ("jonas.keller@example.com", "Jonas Keller"),
    "lea": ("lea.hoffmann@example.com", "Lea Hoffmann"),
    "max": ("max.wagner@example.com", "Max Wagner"),
    "sophie": ("sophie.richter@example.com", "Sophie Richter"),
    "tobias": ("tobias.schmitt@example.com", "Tobias Schmitt"),
}


def api(who, method, path, body=None, raw=None, ctype=None):
    email = PEOPLE[who][0]
    data = raw if raw is not None else (json.dumps(body).encode() if body is not None else None)
    req = urllib.request.Request(BASE + "/api/v1" + path, data=data, method=method)
    req.add_header("Authorization", "Basic " + base64.b64encode(f"{email}:{PW}".encode()).decode())
    req.add_header("X-Ondura-Client", "demo-data")
    req.add_header("Content-Type", ctype or "application/json")
    try:
        with urllib.request.urlopen(req) as r:
            out = r.read()
    except urllib.error.HTTPError as e:
        sys.exit(f"{method} {path}: {e.code} {e.read().decode(errors='replace')[:300]}")
    return json.loads(out) if out else None


now = datetime.now(TZ).replace(second=0, microsecond=0)
today = now.replace(hour=0, minute=0)
monday = today - timedelta(days=today.weekday())


def at(day, h, m=0):
    return int((day + timedelta(hours=h, minutes=m)).timestamp())


# --- mail -------------------------------------------------------------------
me = api("anna", "GET", "/me")
inbox = next(f["id"] for f in me["folders"] if f.get("role") == "inbox")
MAILS = [
    ("Jonas Keller", "jonas.keller@example.com", "Termin nächste Woche", "Hallo Anna,\n\npasst dir Dienstag um 10 Uhr für die Abstimmung zum Projekt Atlas? Ich würde Lea und Max auch einladen.\n\nViele Grüße\nJonas", 0.3, False),
    ("Sabine Kraus", "s.kraus@kraus-events.example", "Angebot Messestand 2027", "Hallo Frau Berger,\n\nanbei wie besprochen unser Angebot für den Messestand auf der Nordmesse Hamburg 2027.\n\nMit freundlichen Grüßen\nSabine Kraus", 1.2, False),
    ("Lea Hoffmann", "lea.hoffmann@example.com", "Entwurf Pressemitteilung", "Hi Anna,\n\nanbei der Entwurf für die Pressemitteilung zum neuen Standort. Kannst du bis Freitag drüberschauen?\n\nLea", 2.5, False),
    ("Stadtwerke Nord", "rechnung@stadtwerke-nord.example", "Ihre Jahresabrechnung 2026", "Sehr geehrte Kundin, sehr geehrter Kunde,\n\nIhre Jahresabrechnung 2026 steht im Kundenportal bereit.", 26, True),
    ("Max Wagner", "max.wagner@example.com", "Budget 2027 – Zahlen für Q2", "Hallo Anna,\n\ndie Tabelle mit den Zahlen für Q2 liegt jetzt in den Dokumenten. Die Messe ist der größte Posten.\n\nMax", 28, True),
    ("Paketdienst", "info@paket.example", "Ihr Paket kommt heute", "Guten Tag, Ihre Sendung wird heute zwischen 14 und 16 Uhr zugestellt.", 30, True),
    ("Sophie Richter", "sophie.richter@example.com", "Weihnachtsfeier am 18.", "Hallo zusammen,\n\ndie Weihnachtsfeier findet am 18. Dezember ab 18 Uhr im Restaurant am Hafen statt.\n\nSophie", 50, True),
    ("Tobias Schmitt", "tobias.schmitt@example.com", "Neue Laptops sind da", "Hi Anna,\n\ndie neuen Laptops für das Vertriebsteam sind angekommen. Ich richte sie diese Woche ein.\n\nTobias", 54, True),
]
for name, addr, subject, text, hours, read in MAILS:
    m = EmailMessage()
    m["From"] = f"{name} <{addr}>"
    m["To"] = "Anna Berger <anna.berger@example.com>"
    m["Subject"] = subject
    m["Date"] = format_datetime(now - timedelta(hours=hours))
    m["Message-ID"] = make_msgid(domain="example.com")
    m.set_content(text)
    api("anna", "POST", "/import", {"folder": inbox, "mime": base64.b64encode(m.as_bytes()).decode(), "read": read, "flagged": False, "draft": False, "received": int((now - timedelta(hours=hours)).timestamp())})

# --- calendar ---------------------------------------------------------------
EVENTS = [
    (0, 9, 0, 30, "Weekly stand-up", "Teams"),
    (0, 10, 2, 0, "Abstimmung Projekt Atlas", "Besprechungsraum 1"),
    (1, 13, 1, 0, "Mittagessen mit Sabine Kraus", "Café am Markt"),
    (2, 14, 1, 30, "Budgetplanung 2027", "Besprechungsraum 1"),
    (3, 9, 1, 0, "Kundentermin Stadtwerke", "Online"),
    (3, 14, 1, 0, "Team-Meeting", "Online"),
    (4, 11, 1, 0, "Review Pressemitteilung", ""),
    (4, 14, 2, 0, "Angebot Messestand fertigstellen", ""),
]
for d, h, dh, dm, subject, loc in EVENTS:
    s = at(monday + timedelta(days=d), h)
    api("anna", "POST", "/event", {"event": {"subject": subject, "location": loc, "start": s, "end": s + dh * 3600 + dm * 60, "tz": "Europe/Berlin", "attendees": []}})

# --- tasks ------------------------------------------------------------------
TASKS = [
    ("Angebot an Kraus Events schicken", -1),
    ("Pressemitteilung freigeben", 1),
    ("Weihnachtsfeier: Liste eintragen", 3),
    ("Reisekosten November abrechnen", 4),
    ("Laptops für Vertriebsteam verteilen", 7),
]
for subject, days in TASKS:
    api("anna", "POST", "/task", {"task": {"subject": subject, "body": "", "due": at(today + timedelta(days=days), 0), "complete": False, "percent_complete": 0, "importance": "normal", "sensitivity": "normal", "categories": [], "steps": []}})


# --- files ------------------------------------------------------------------
def docx():
    from docx import Document
    d = Document()
    d.add_heading("Angebot Messestand 2027", 0)
    d.add_paragraph("Kraus Messebau GmbH · z. Hd. Frau Sabine Kraus · Hafenstraße 12 · 24103 Kiel")
    d.add_paragraph("Sehr geehrte Frau Kraus,")
    d.add_paragraph("vielen Dank für das freundliche Gespräch. Gerne bestätigen wir Ihnen die Eckdaten für unseren Stand auf der Nordmesse Hamburg 2027 (Halle B4, Stand 112):")
    for t in ("Standfläche 6 × 4 m, offen zu zwei Seiten", "Theke mit Stauraum, zwei Stehtische, Bildschirmwand", "Aufbau am 14. März, Abbau am 18. März 2027"):
        d.add_paragraph(t, style="List Bullet")
    d.add_heading("Kostenübersicht", 1)
    t = d.add_table(rows=1, cols=3)
    t.style = "Light Grid Accent 1"
    for c, v in zip(t.rows[0].cells, ("Posten", "Menge", "Preis")):
        c.text = v
    for row in (("Standbau inkl. Grafik", "1", "8.400 €"), ("Möblierung", "1", "1.950 €"), ("Technik (Bildschirmwand)", "1", "1.650 €"), ("Summe netto", "", "12.000 €")):
        cells = t.add_row().cells
        for c, v in zip(cells, row):
            c.text = v
    d.add_paragraph("Bitte senden Sie uns die finalen Maße bis Freitag. Für Rückfragen stehe ich Ihnen jederzeit zur Verfügung.")
    d.add_paragraph("Mit freundlichen Grüßen\nAnna Berger\nMarketing")
    b = io.BytesIO()
    d.save(b)
    return b.getvalue()


def project_docx():
    from docx import Document
    d = Document()
    d.add_heading("Project kickoff", 0)
    d.add_paragraph("Meeting notes, 14 January 2027")
    d.add_heading("Goals", 1)
    d.add_paragraph("The new customer portal goes live in spring. This first meeting sets the scope, the team and the dates for the next three months.")
    for t in ("Launch the portal by the end of April", "Move all existing customers over before summer", "Cut support requests by a third"):
        d.add_paragraph(t, style="List Bullet")
    d.add_heading("Schedule", 1)
    t = d.add_table(rows=1, cols=3)
    t.style = "Table Grid"
    for c, v in zip(t.rows[0].cells, ("Phase", "Owner", "Due")):
        c.text = v
    for row in (("Design", "Lea", "15 Feb"), ("Build", "Tom", "31 Mar"), ("Launch", "Mia", "30 Apr")):
        for c, v in zip(t.add_row().cells, row):
            c.text = v
    d.add_heading("Next steps", 1)
    d.add_paragraph("Lea sends the first designs by the end of the month.")
    b = io.BytesIO()
    d.save(b)
    return b.getvalue()


def xlsx():
    from openpyxl import Workbook
    from openpyxl.chart import BarChart, Reference
    from openpyxl.styles import Font, PatternFill
    wb = Workbook()
    ws = wb.active
    ws.title = "Budget"
    rows = [("Area", "Q1", "Q2", "Q3", "Q4"), ("Staff", 42000, 43500, 44000, 46000), ("Marketing", 8000, 12500, 9000, 15000), ("Trade fairs", 2500, 18000, 1500, 4000), ("IT", 6000, 5500, 7000, 6500), ("Travel", 3000, 4200, 3800, 2900)]
    for r in rows:
        ws.append(r)
    ws["F1"] = "Total"
    for i in range(2, 7):
        ws[f"F{i}"] = f"=SUM(B{i}:E{i})"
    ws["A7"] = "Total"
    for col in "BCDEF":
        ws[f"{col}7"] = f"=SUM({col}2:{col}6)"
    head = PatternFill("solid", fgColor="1E7145")
    for c in ws[1]:
        c.fill = head
        c.font = Font(bold=True, color="FFFFFF")
    for c in ws[7]:
        c.font = Font(bold=True)
    ch = BarChart()
    ch.title = "Budget 2027"
    ch.add_data(Reference(ws, min_col=2, max_col=5, min_row=1, max_row=6), titles_from_data=True)
    ch.set_categories(Reference(ws, min_col=1, min_row=2, max_row=6))
    ch.width, ch.height = 16, 9
    ws.add_chart(ch, "H2")
    b = io.BytesIO()
    wb.save(b)
    return b.getvalue()


def pptx():
    from pptx import Presentation
    p = Presentation()
    s = p.slides.add_slide(p.slide_layouts[0])
    s.shapes.title.text = "Quarterly review"
    s.placeholders[1].text = "Q4 2026 results and plans for 2027"
    for title, points in (("Highlights", ["Revenue up 12 %", "Two new locations", "Customer portal in testing"]), ("Plans for 2027", ["Nordmesse Hamburg in March", "New sales team in Leipzig", "Portal launch in April"]), ("Questions?", [])):
        s = p.slides.add_slide(p.slide_layouts[1])
        s.shapes.title.text = title
        tf = s.placeholders[1].text_frame
        for i, t in enumerate(points):
            (tf.paragraphs[0] if i == 0 else tf.add_paragraph()).text = t
    b = io.BytesIO()
    p.save(b)
    return b.getvalue()


def pdf():
    from reportlab.lib.pagesizes import A4
    from reportlab.lib.styles import getSampleStyleSheet
    from reportlab.platypus import Paragraph, SimpleDocTemplate, Spacer, Table
    st = getSampleStyleSheet()
    b = io.BytesIO()
    doc = SimpleDocTemplate(b, pagesize=A4)
    story = [Paragraph("Angebot Messestand 2027", st["Title"]), Paragraph("Kraus Messebau GmbH · z. Hd. Frau Sabine Kraus · Hafenstraße 12 · 24103 Kiel", st["Normal"]), Spacer(1, 12), Paragraph("Sehr geehrte Frau Kraus,", st["Normal"]), Spacer(1, 6), Paragraph("vielen Dank für das freundliche Gespräch. Gerne bestätigen wir Ihnen die Eckdaten für unseren Stand auf der <b>Nordmesse Hamburg 2027</b> (Halle B4, Stand 112).", st["Normal"]), Spacer(1, 12), Paragraph("Kostenübersicht", st["Heading2"]), Table([["Posten", "Menge", "Preis"], ["Standbau inkl. Grafik", "1", "8.400 €"], ["Möblierung", "1", "1.950 €"], ["Technik (Bildschirmwand)", "1", "1.650 €"], ["Summe netto", "", "12.000 €"]]), Spacer(1, 12), Paragraph("Mit freundlichen Grüßen<br/>Anna Berger<br/>Marketing", st["Normal"])]
    doc.build(story)
    return b.getvalue()


drives = api("anna", "GET", "/cloud/drives")
own = next(d for d in drives["drives"] if d.get("kind") in ("personal", "own") or d.get("personal")) if isinstance(drives, dict) else drives[0]
drive = own["id"]
folders = {n: api("anna", "POST", "/cloud/folder", {"drive": drive, "parent": None, "name": n})["id"] for n in ("Bilder", "Projekte", "Rechnungen", "Vorlagen")}


def upload(who, drive, parent, name, data, ctype):
    q = f"drive={drive}" + (f"&parent={parent}" if parent else "") + "&name=" + urllib.parse.quote(name)
    return api(who, "POST", "/cloud/upload?" + q, raw=data, ctype=ctype)


DOCX = "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
XLSX = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
PPTX = "application/vnd.openxmlformats-officedocument.presentationml.presentation"
upload("anna", drive, None, "Angebot Messestand 2027.docx", docx(), DOCX)
upload("anna", drive, None, "Budget 2027.xlsx", xlsx(), XLSX)
upload("anna", drive, None, "Quartalsbericht Q4.pptx", pptx(), PPTX)
upload("anna", drive, None, "Notizen Kickoff.txt", "Kickoff Projekt Atlas\n- Ziele\n- Termine\n- Team\n".encode(), "text/plain")
upload("anna", drive, folders["Projekte"], "Project kickoff.docx", project_docx(), DOCX)
upload("anna", drive, None, "Angebot Messestand (unterschrieben).pdf", pdf(), "application/pdf")

# --- site -------------------------------------------------------------------
site = api("anna", "POST", "/site/from-template", {"template": "team", "name": "Marketing", "description": "Kampagnen, Messen und Pressearbeit", "lang": "de"})["id"]
for who in ("jonas", "lea", "max", "sophie"):
    api("anna", "POST", "/site/member", {"site": site, "email": PEOPLE[who][0], "role": "editor"})
for title, body in (("Messeplanung 2027", "Alle Termine, Standpläne und Unterlagen für die Messen im kommenden Jahr. Fragen bitte an Jonas."), ("Neuer Standort in Leipzig", "Ab Januar sind wir auch in Leipzig. Das neue Büro hat Platz für zwölf Leute, und die ersten Kolleginnen und Kollegen starten am 4. Januar.")):
    api("anna", "POST", "/site/page", {"site": site, "title": title, "body": body, "news": True})
for d, h, hours, title, loc in ((2, 10, 8, "Fachmesse Hamburg", "Messehalle B4"), (3, 10, 1, "Redaktionsplan Q1", "Online"), (5, 17, 5, "Weihnachtsfeier", "Restaurant am Hafen")):
    s = at(today + timedelta(days=d), h)
    api("anna", "POST", "/site/event", {"site": site, "title": title, "location": loc, "start": s, "end": s + hours * 3600})

# --- Meet -------------------------------------------------------------------
group = api("anna", "POST", "/chat", {"emails": [PEOPLE[w][0] for w in ("jonas", "lea", "max")], "name": "Projekt Atlas"})["id"]
for who, text in (("max", "Die Zahlen für Q2 sind in der Budget-Tabelle."), ("lea", "Danke! Ich bereite für Dienstag die Folien vor."), ("anna", "Super, dann gehen wir das am Dienstag um 10 zusammen durch.")):
    api(who, "POST", "/chat/message", {"chat": group, "body": text})
dm = api("jonas", "POST", "/chat", {"email": PEOPLE["anna"][0]})["id"]
api("jonas", "POST", "/chat/message", {"chat": dm, "body": "Passt, ich rufe dich an."})
print("demo data ready")
