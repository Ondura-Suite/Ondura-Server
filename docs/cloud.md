# Cloud storage

Ondura Server is more than a mail server: it also provides cloud file storage, with
personal drives (the **Files** app) and shared libraries (the **Sites** app).

![Cloud](screenshots/cloud.png)

The collaborative documents live inside this storage, so a document is an item
in a drive next to ordinary files.

This is an optional module. Set `enabled = false` under `[cloud]` to turn it off
entirely, independently of mail and of the `[collab]` module; every endpoint
below then returns `404` and the **Files** area disappears from webmail.
Administrators can also switch Files and Sites on and off in the Admin Center
(*Settings → Apps*, see the admin guide); Sites needs Files.

## Model

- A **drive** is either a user's **personal drive** (created automatically, one
  per account) or a shared **library**. A library has **members**, each with a
  role: `owner`, `editor` or `viewer`. A personal drive is private to its owner.
- A drive holds **items** arranged in folders. An item is a `folder`, an
  uploaded `file`, or a `doc` — a collaborative document (see `collab.md`) that
  is edited in real time.
- Roles decide access: a `viewer` may read and download, an `editor` may also
  create, upload, rename, move and delete, and an `owner` may additionally
  manage members and the library itself. Members of a drive can open the
  documents stored in it with the same read/write level.
- In the web app, items are **moved by drag and drop**: drag a file or folder
  (or the selection it belongs to) onto a folder in the list or onto a part
  of the path above it. Files dragged in from the computer are uploaded into
  the folder shown, or into a folder row they are dropped on. This needs write
  access and works in the folder view (not in search results).
- **Whole folders** can be uploaded too: *Upload → Folder* picks one on the
  computer, and folders dragged in from the computer keep their structure
  (empty folders included when dragged in). Folders that already exist under
  the same name are used, not doubled.
- **Names** of files and folders have at most 255 bytes and hold no `/`, `\`,
  line break or other control character, and none that turns the letters after
  it around (U+202D, U+202E): `Rechnung[U+202E]fdp.exe` would be shown as a
  PDF. An upload with such a name is refused; a file that brings its own, such
  as a saved attachment, gets one without them.
- Folders can be at most 100 levels deep.
- A library folder can have **its own permissions**. From then on it and
  everything below it use the folder's access list instead of the library's
  members; the list starts as a copy of the members and can include accounts
  that are not library members. Library owners always keep full access. Such a
  folder is hidden from everyone not on its list — in listings, search, recent
  files, WebDAV and share links of the library — and appears under **Shared
  with me** for people who were added to it without being library members.
  Whoever is taken out of the library goes from these lists too; to let them
  keep one folder, add them to it again afterwards.
  An editor of the library who can't change such a folder can't take it along
  either: the folder above it can be renamed and moved within the library,
  but not be deleted, moved to another library or to one's own files
  (`403`), and emptying the recycle bin leaves what came from it. A copy has
  only what the person sees. A file deleted from such a folder is restored
  into it, never to the top of the library.
- A file can be **checked out**. Until it is checked in, only the person who
  checked it out can change it (upload over it, rename, move, delete or edit its
  properties); others get `423 Locked`, over the API and over WebDAV. A folder
  holding a checked-out file can't be moved or deleted by others either. The
  holder checks the file in; owners can discard someone else's check-out.
- A library can **require approval**. New and changed files from editors then
  wait for an owner: the owners get a notice, and people with view access (and
  guests on share links) don't see the file — over the web app, WebDAV and
  links, nor what changes in it while it is open in the browser editors — until
  it is approved. It doesn't matter how a file gets there: uploaded, moved or
  copied from another drive, added to, sent by a guest through a link (also
  one that an owner made) or saved from an editor. Owners approve or reject
  with an optional note; the person who submitted the file is told. A rejected
  file stays visible to editors with the note; changing it submits it again.
  Changes by owners count as approved. Files that existed before approval was
  turned on stay visible.
- A library can define **columns** — metadata fields of type text, number,
  date (`YYYY-MM-DD`), choice or yes/no. Every item in the library can carry a
  value per column; values are validated against the column type. Columns and
  values stay with the library: an item moved to another drive drops them, and
  its own permissions too.

Uploaded file contents are stored on disk under the configured directory
(`<files_dir>/<drive_id>/<item_id>`, with previous versions under
`<files_dir>/<drive_id>/<item_id>.versions/<version_id>`); the database holds
only metadata (name, size, content type, tree position). Documents store their
text in the database like any collab document.

New contents are written beside the old ones and take their place as a whole,
together with the change in the database, so a full disk or a server that stops
in between never leaves half a file. What such a stop leaves behind
(`.new-…`) is removed after a day. A copy or a version shares the data on the
disk with the file it was made of until one of the two changes (hard links; on
a file system without them it is copied). So that the database and the mail
keep room, a file isn't stored when less than 5 % of the disk or 1 GB
(whichever is less) would stay free (`507`).

## Configuration

```toml
[cloud]
enabled = true
# Where uploaded file contents are stored. Defaults to <data_dir>/cloud.
# files_dir = "/var/lib/ondura/cloud"
```

### Preview pictures

The tile view shows a small preview of a file: photos scaled down, of other
files the first page.

- **Pictures** (JPEG, PNG, GIF, WebP, BMP, and HEIC/AVIF with `heif-dec`) are
  scaled down by the server to at most 512 px and turned upright, so a folder
  of photos doesn't download the photos themselves; the original is loaded
  only when it is opened. Picture galleries on site pages use the same
  previews. SVG files are shown as they are; pictures over 60 MB keep their
  icon.
- **Office and OpenDocument files** (docx, odt, rtf, xlsx, ods, pptx, odp)
  need no other program. The server reads the file itself (its own ZIP and
  DEFLATE reader) and draws the beginning of the document with its headings,
  the first cells of the first sheet, or the title and points of the first
  slide. Presentations use the picture the file carries, when it has one.
- **PDFs** are rendered with `pdftoppm` from `poppler-utils`, which the Debian
  package installs. Without it (e.g. a tarball install without the tool) PDFs
  keep their icon.
- The old binary formats doc, xls and ppt keep their icon.

At most two previews are made at a time; files over 100 MB and pictures that
would take more than 512 MB of memory to decode get none. Previews
are cached under `<data_dir>/thumbs/<item>-<mark>.<png|jpg|svg>`
(pictures: `<item>-<mark>-<size>.<jpg|png>`; the mark is another one after
every change); a new
version of a file gets a new picture, a failed attempt is not repeated until
the file changes, and the pictures go when the file is deleted for good.
Drawn previews are SVG pictures with all text escaped and are served with a
sandboxing policy. Endpoint: `GET /mail/api/cloud/thumb/<item>` (`404` when
there is none); `GET /mail/api/me` returns `previews: { pdf, office, heif }`.

### The ribbon

The text, spreadsheet and presentation editors share the layout of the
Ondura desktop apps, so moving between the browser and the desktop needs no
relearning:

- **Title bar** with the app's colour (blue for Text, green for Sheets,
  orange for Presentation), the file name, the people editing it, comments,
  and for presentations *Presenter view* and *Present*.
- **Ribbon** with the same tabs as the desktop app. Text: Home, Insert,
  Layout, References, Review, View, and *Table* while the cursor is in a
  table. Sheets: Home, Insert, Formulas, Data, Review, View. Presentation:
  Home, Insert, Design, Transitions, Animations, Slide Show, Review, View,
  Shape Format. Commands
  are grouped (Clipboard, Font, Paragraph, Styles, …) with large and small
  buttons; colour buttons remember the last colour. On narrow windows the
  labels of small buttons are hidden first, then galleries get narrower,
  then the labels of large buttons go.
- **Collapsing:** double-click a tab, press Ctrl+F1 or use the arrow at the
  ribbon's right end. A collapsed ribbon opens over the page when a tab is
  clicked. The choice is kept per app in the browser (`ondura.rb.<app>`).
- **Draw** tab in all three editors: *New drawing* opens the freehand pad
  (pens, highlighter, eraser, undo). The result is inserted as a PNG with a
  transparent background at the cursor, the selected cell or on the current
  slide. The strokes are also stored in the PNG (`ondura-ink` text chunk,
  with the part of the pad that was cut out). Double-clicking such a picture
  opens it in the pad again; the changed drawing replaces it at the same
  scale, moved by as much as its cut-out moved. In Text and Presentation
  this also works after the file was saved and opened again (the PNG is
  kept as it is); in Sheets for drawings added in the editor (`I` lines).
- **Tell me** (Alt+Q) searches every command of the ribbon by name and runs
  the chosen one.
- **File** opens a full-page view with Info (name, kind, location, size,
  whether it can be edited), Download, Print and Version history.
- **Status bar** at the bottom: words (click for the word count with
  characters and paragraphs) and language in Text, the sheet state and
  sum/average/count of the selection in Sheets, *Slide n of m*, notes and
  slide list in Presentation, and the zoom slider (Text and Sheets).
- **Insert table** shows a grid to pick the size with the mouse, as on the
  desktop.

New commands that came with the ribbon:

- Text: cut, copy and paste buttons (paste needs the browser's clipboard
  permission; otherwise Ctrl+V), grow and shrink font, select all, header
  and footer, word count, accept or reject all changes, page width zoom, and
  a style gallery built from the document's own styles.
- Sheets: the function library on the Formulas tab (AutoSum with Sum,
  Average, Count, Max and Min, and *Insert function* with categories and
  search), currency, percent and thousands formats, clear, hyperlink, note,
  grow and shrink font, gridlines and formula bar on or off, and vertical
  alignment (top, middle, bottom).
- Presentation: hide slide, apply a transition to all slides, start from the
  beginning or the current slide, presenter view, replace, grow and shrink
  font, and table size picker.

The rest of the desktop apps' commands followed:

- Text: an Undo group; change case (sentence, lower, upper, capitalize each
  word, toggle); paragraph borders (bottom, top, top and bottom, box, none)
  and sorting paragraphs A–Z/Z–A; show paragraph marks; dictation (where the
  browser offers speech recognition) and read aloud; cover page, blank page,
  page number (a `{PAGE}` field in the footer), date and time in a chosen
  format, text from a file; left, right and first-line indents and space
  before/after as number boxes on the Layout tab (cm and pt); next footnote
  and update table of contents; spelling on/off, accessibility check
  (pictures, heading order, empty paragraphs, tables without a header,
  light text), comment and change navigation, delete comment, markup display
  (all, simple, none, original); read mode, print and web layout, gridlines,
  focus (full screen), one page, zoom in/out; delete table and clear cells.
  Indents and borders are paragraph keys of the text form: `il`, `ir`, `fi`
  (px; a negative `fi` is a hanging indent), read from and written as
  `w:ind` (left/start, right/end, firstLine/hanging, other attributes kept),
  and `bd` (`b`, `t`, `tb`, `box` or `none`), written as single lines in
  `w:pBdr`.
- Sheets: an Undo group; paste options (values, formulas, formatting, no
  borders, transpose, column widths); cell styles (Good, Bad, Neutral,
  Calculation, Input, Output, Warning, Total, Title, Heading 1/2, Notes,
  Normal) and format as table (banded rows in four colours, with a filter);
  row height, column width, AutoFit, default width, rename/insert/delete
  sheet on *Format*; fill down/right/up/left and series; clear all, formats,
  contents, notes or hyperlinks; sort A–Z/Z–A, custom sort (two keys,
  headers) and filter; find, replace, go to and select notes, constants,
  formulas or blanks; insert symbol; Today/Now; trace precedents and
  dependents (boxes on the grid), remove arrows, show formulas, error
  checking, evaluate formula, calculate now; goal seek (changes one cell
  until a formula cell reaches a value) and Solver (Data → Analyze: maximise,
  minimise or reach a value of a formula cell by changing up to 50 cells,
  with ≤, ≥, = and integer constraints and the option to keep variables
  non-negative; it searches in the browser with a penalty method and writes
  the result as one edit, so Undo brings the old values back); workbook statistics, accessibility
  check, note navigation and show all notes; freeze panes, top row or first
  column, zoom to selection, zoom in/out.
- Presentation: an Undo group; cut, copy and paste of elements and the
  format painter; change case, clear formatting, subscript and superscript,
  character spacing (very tight … very loose), highlight; justify, line
  spacing and space before/after, vertical text alignment (top, middle,
  bottom); outline weight, rotate 90° left/right, flip horizontal/vertical,
  bring forward/send backward one step; dictation. Insert: header and footer
  (date — automatic or fixed —, slide number and footer text in the layout's
  places, on one or all slides, optionally not on title slides), date and
  slide number as fields, styled text, symbols. Design: apply the background
  to all slides, hide background graphics. Transitions and Animations:
  preview on the stage, *After* seconds for moving on by itself, move an
  effect earlier or later. Slide Show: rehearse timings (a clock in the
  corner; at the end the times can be kept as each slide's *After*), use
  timings on/off, loop until Esc. Review: spelling on/off, word count (also
  hidden slides and words in the notes), accessibility check (slides without
  a title, pictures, empty placeholders, crowded slides), read aloud. View:
  normal, outline view (titles and text of every slide), slide sorter
  (tiles; click to pick, double-click to open, drag to reorder), reading
  view (the show in the window), gridlines, fit to window and zoom.
  *Shape Format* has the shape styles, arrange and alignment commands and the
  size and rotation of the selected element as number boxes (cm, degrees).

### Spreadsheets in the browser

![Ondura Sheets](screenshots/excel.png)

xlsx and csv files open in the web app's spreadsheet editor (click the
file, or *Open in the browser*; *New spreadsheet* creates an empty xlsx).
The file stays the real thing: other apps, WebDAV and Nextcloud see the same
content.

- **While open**, the file's content lives in a collaborative document
  (`office.rs`, table `office_sessions`: file, document, the file's size and
  CRC when last read or written, last written revision and time). Everyone
  who opens the file joins that document; access follows the role on the
  file (viewers read, editors write, a file checked out by someone else is
  read-only). The document's text has one line per sheet, column width and
  cell (`sheetfile.rs`), so edits to different cells by different people
  merge.
- **Writing back:** the editor that made a change writes the file about 1.5 s
  later (and when leaving the editor). xlsx is written by the server from the
  document, with the results of formulas the browser calculated, so readers
  that don't calculate still show values; Excel and LibreOffice calculate
  again on opening. A formula that needs very much time (more than ten million
  steps) shows `#CALC!` in the browser and gets no result in the file; the
  other programs work it out. csv is written as the browser sends it (first sheet,
  values of formulas, `;` in German, `,` otherwise). The first write after
  ten minutes keeps the previous content as a version.
- **Changed elsewhere:** if the file no longer matches what was read or last
  written (uploaded over, changed over WebDAV), nothing is written; the
  editor shows a notice and reopening reads the file again into a new
  document.
- **Everything else in an xlsx stays.** When a file is opened, a copy is
  kept beside the session (`<data_dir>/office/<doc>.xlsx`), and every write
  starts from that copy (`xlsxkeep.rs`): only the cells, column widths,
  merged cells, frozen rows and columns, the list of sheets and changed cell formats are
  written new; charts, pictures, comments, conditional formats, data
  validation, hyperlinks, named ranges, tables, filters, print settings, row
  heights, hidden rows and columns, fonts and theme colours, and parts the
  server doesn't know are kept. Unchanged parts are copied as they were;
  changed XML is edited in place. A cell keeps the file's own format
  (`x=<n>` in its style) unless its formatting was changed in the editor; a
  changed one gets a new format built from the old one, so its font size,
  theme colour and the like stay too.
- **Rows and columns inserted or deleted** in the editor are logged in the
  document (`X` lines). The writer moves what it doesn't hold along with
  them: comment, conditional format, validation, hyperlink, filter and table
  ranges, picture and chart anchors, and references in charts, named ranges
  and pivot caches. A renamed sheet is renamed in those references; a
  deleted one takes its parts along. Table column names follow their header
  cells. The calculation chain is dropped and `fullCalcOnLoad` set.
- **Cells nobody changed** are copied exactly as the file had them, so rich
  text (several formats inside one cell) stays; a cell edited in the browser
  gets one format. **Array formulas** keep their area (`ar=<area>` in the
  formula cell's style): the editor calculates ranges element by element and
  fills the area, Ctrl+Shift+Enter enters one over the selection, parts of
  an area can't be changed on their own, and the filled values are written
  with the formula. Dynamic arrays keep their `cm` marker.
- **Row heights and hidden rows and columns** are shown and edited: drag a
  row's lower edge, *Hide/Show rows/columns* in the context menu (`H` lines
  and an `h` flag on `W` lines in the text form; a hidden row or column keeps
  its size). Files over 50 MB or 200,000 cells are not opened, nor those
  that would take more than a minute or 2 GB of memory to read.
- **Nothing gets lost when the editor closes early:** opening a file whose
  document has edits not yet in the file (`unsaved`) makes the editor write
  them at once, and the 5-minute job writes documents quiet for two minutes
  that nobody wrote (without formula results; Excel and LibreOffice
  calculate them on opening).
- **Formulas** are calculated in the browser: arithmetic, comparisons, `&`,
  `%`, ranges (also whole columns, other sheets), and SUM, AVERAGE, MIN, MAX,
  MEDIAN, LARGE, SMALL, RANK, COUNT, COUNTA, COUNTBLANK, PRODUCT, ROUND,
  ROUNDUP, ROUNDDOWN, INT, ABS, SIGN, SQRT, POWER, MOD, CEILING, FLOOR, PI,
  RAND, IF, IFS, IFERROR, AND, OR, NOT, CONCAT, CONCATENATE, TEXTJOIN, LEN,
  UPPER, LOWER, PROPER, TRIM, LEFT, RIGHT, MID, FIND, SEARCH, SUBSTITUTE,
  REPT, VALUE, TEXT, TODAY, NOW, DATE, YEAR, MONTH, DAY, WEEKDAY, HOUR,
  MINUTE, EOMONTH, SUMIF, SUMIFS, AVERAGEIF, COUNTIF, COUNTIFS, VLOOKUP,
  HLOOKUP, MATCH, INDEX, XLOOKUP, ISBLANK, ISNUMBER, ISTEXT, ISERROR, NA,
  AVERAGEIFS, MAXIFS, MINIFS, SUMPRODUCT, STDEV(.S/.P), STDEVP, VAR(.S/.P),
  VARP, LN, LOG, LOG10, EXP, TRUNC, MROUND, EVEN, ODD, CHOOSE, SWITCH, XOR,
  IFNA, EXACT, CHAR, CODE, SECOND, TIME, EDATE, DAYS, DATEDIF,
  NETWORKDAYS, WORKDAY, WEEKNUM, ISOWEEKNUM, PMT, FV, PV, NPV, ROWS,
  COLUMNS, HYPERLINK (shown as a link; Ctrl+click opens http(s) and mailto
  addresses). German function names and `;` are accepted when typing and
  stored in English with `,`. Functions newer than the file format (IFS,
  MAXIFS, XLOOKUP, TEXTJOIN, …) are written with the `_xlfn.` prefix
  (`sheetfile::with_xlfn`), as Excel expects.
- Merged cells are shown and can be made or undone (*Merge and center*).
- **Zoom** (50–200 %, beside the status) scales the grid for this browser;
  clicks, drags and resizing are mapped back to the grid's own pixels.
- **Column width to fit:** double-clicking a column's edge fits the column
  to its widest shown value (fonts and sizes of the cells counted); a row's
  edge sets the row to the height its largest text needs (wrapped cells by
  their lines), or back to the default.
- **Ctrl+;** (or Ctrl+.) enters today's date, with Shift the time now.
  **Ctrl++** inserts as many rows above the selection as it has (columns to
  the left when whole columns are selected), **Ctrl+-** deletes them.
- **Number formats:** the usual ones from the menu, or *Custom format…* for
  a code of one's own (first section; literal text, `0` for least digits,
  trailing `,` for thousands, dates and times, `%`), shown in the editor and
  written as the cell's number format.
- **Remove duplicate rows** (context menu): rows of the selection (or the
  data block around the cell, without a header) whose shown values repeat an
  earlier row go; the rest move up. **Split text into columns** splits the
  selected column's text at a separator into the columns to its right.
- **Borders** (▦ menu): all, outside the selection, bottom, top, left,
  right, thick bottom, none. A style's `bd` is a thin box, `bd=<sides>` the
  bordered sides (`t`, `b`, `l`, `r`; upper case medium), read from and
  written as the cell format's border. Documents with `O\tborders` carry
  them; older ones keep the file's sides unless the box is switched on or off.
- **Vertical alignment** (top, middle, bottom on the Home tab): `v=t`,
  `v=m` or `v=b` in the style, read from and written as the cell format's
  vertical alignment (also in ods). Documents with `O\tvalign` carry it;
  older ones keep the file's alignment.
- **Font and size** of cells: `sz` (points) and `fn` (name) in the style,
  given where they differ from the workbook's default font. Documents that
  carry them have an `O\tfonts` line; without it (sessions from before)
  the file's sizes and names are kept and the two menus are off.
- **Freeze panes** (❄) freezes the rows above and the columns left of the
  selection (the top row when A1 is selected); again unfreezes. The `S`
  line carries them (`S\tid\tname\trows\tcolumns`), written as the
  sheet view's frozen `pane` (`xSplit`/`ySplit`).
- Sessions of deleted files and their kept copies are removed hourly.

Endpoints: `POST /mail/api/cloud/office/open { item }` → `{ doc, format,
canWrite, … }`; `POST /mail/api/cloud/office/save { item, doc, rev, values |
text }` → `{ saved }` or `{ stale }` / `{ conflict }`; `POST
/mail/api/cloud/office/new { drive, parent, name, sheet }` → `{ item }`. The
document itself is edited over the collaboration WebSocket like any other.

#### Charts, conditional formats and filters

`GET /mail/api/cloud/office/sheetextras?item=` describes the charts
(anchors, kind, series ranges, colours, title), conditional formats (ranges
and rules with their colours) and filter ranges of an open xlsx file as
opened (`sheetlook.rs`). The editor moves them along with the rows and
columns inserted or deleted since (the document's `X` lines) and works
everything out from the cells it holds, so they follow every edit:

- **Charts** (column, bar, line, area, pie, doughnut, scatter; clustered
  or stacked) are drawn over the cells where the file places them.
- **New charts:** *📊* makes a column, bar, line, area, pie, doughnut or
  scatter chart from the selection (or the block of filled cells around it;
  headings in the first row name the series, the first column gives the
  categories — for scatter charts the x values, placed by their number). It sits beside the data; editors drag it to move it, drag
  its corner to resize it and change its kind and title or delete it. It
  is a `G` line in the document (`sheetchart.rs`: kind, title, place, size,
  series ranges, which follow inserted and deleted rows and columns) and is
  written into the file as a chart part in the sheet's drawing (made when
  the sheet has none), so Excel and LibreOffice show it.
- **Pivot tables:** *Σ▦* takes the data around the selection (headings in
  the first row) and asks for the column whose values make the rows, an
  optional one for the columns, the column of values and sum, count,
  average, maximum or minimum. *Make pivot table* puts the table on a new
  sheet: the editor lays it out in cells (captions in the editor's
  language, row and column items sorted, totals, the grand total) and keeps
  it as a `P` line (`sheetpivot.rs`: data sheet and area, place, size,
  fields, function, captions). The file gets a real pivot table: a pivot
  cache over the data area (`refreshOnLoad`, no saved records) and a pivot
  table part with its fields, items, location and data field, so Excel and
  LibreOffice treat it as a pivot table and refresh it from the data. With
  the cursor in a pivot table, *Σ▦* changes its fields (*Update* lays it out
  again from the data as it is now) or removes it. Inserted and deleted
  rows and columns move its place and data area. The file's own pivot
  tables of this kind (one row field, at most one column field, one data
  field over a worksheet area) come in as `P` lines too (`O pivots`, when
  every pivot table of the file is of this kind): unchanged they stay as
  they are, a changed one is written anew, a removed one is taken out of
  the file. Other pivot tables stay as they are, shown as their cells.
- **Summaries with formulas:** the same menu's *Make summary* (one row
  field, sum, count or average) makes a new sheet with one row per value
  (sorted) and `SUMIF` / `COUNTIF` / `AVERAGEIF` formulas over the data and
  a total row, so it follows later changes to the data (new values need a
  new summary). Written as ordinary cells.
- **Pictures:** the file's pictures are shown where it places them; *🖼*
  puts a picture (PNG, JPEG, GIF; uploaded with `…/office/upload`) on the
  selected cell, as an `I` line (`src`, place, size) that editors move,
  resize and delete; written as a picture in the sheet's drawing with the
  bytes in `xl/media/`.
- **The file's charts** of those kinds (every series with its values on a
  sheet) come into the document as `G` lines too (with `x`, where they are
  in the file, and their two-cell anchor; the document starts with
  `O charts`), so they are moved, resized, changed and deleted the same
  way. Untouched they stay in the file exactly as they were; a changed one
  is written anew in its place (in the editor's look), a deleted one is
  taken out of the drawing. Other charts (scatter, doughnut, …) are shown
  only.
- **Conditional formats:** cell value comparisons, text contains / begins /
  ends, top/bottom N or %, above/below average, duplicate and unique values
  (fill, font colour, bold), colour scales and data bars.
- **Notes** (cell comments) show as a red corner; selecting the cell shows
  the note with its author. Editors add, change and delete them from the
  cell's context menu. When opened, a file whose note drawings hold only
  notes (and that has no threaded comments) hands them to the document (`O notes`, `N` lines: sheet, cell,
  author, text; they move with inserted and deleted rows and columns);
  a sheet whose notes changed gets its comments part and note drawing
  (VML) written anew (made when missing, with `legacyDrawing` in the
  sheet). Files with buttons or other shapes in their note drawings keep
  their notes as they are.
- **New conditional formats:** *◧* applies to the selection: greater
  than, less than, between, equal to (a value or a cell), text that
  contains, duplicate values (light red fill, dark red text), a three-colour
  scale or data bars; *Clear rules of the selection* removes the editor's
  own. They are `F` lines (sheet, id, `{ ranges, rules }` in the shape
  `sheetlook` reads) that follow inserted and deleted rows and columns,
  and are written as `conditionalFormatting` after the file's own, with
  their looks added to the styles' `dxfs`.
- **Validation lists:** a cell with a list validation of the file (values
  written out, or from cells) shows ▾ when selected to choose a value; with
  the file's error message on, other typed values aren't taken (the file's
  message, if it has one, is shown).
  *Dropdown list…* in a cell's context menu makes one for the selected
  cells (values separated by semicolons; empty removes it): a `V` line
  (sheet, area, values) that moves with inserted and deleted rows and
  columns and is written as a list validation beside the file's own
  (`dataValidations`, made when missing). Its values are the only ones
  taken.
- **Filters:** the file's filter (or one made with the toolbar's filter
  button) gets ▾ buttons with the column's values to show or hide and
  sorting. For people who can edit, the filter is part of the document (an
  `A` line: area, shown values per column, hidden rows), so everyone sees it
  and it is written to the file as its `autoFilter` with the rows it hides;
  Excel and LibreOffice open the file filtered. Readers' filters stay in
  their own window.

#### Page setup, outline and names

- **Page Layout** tab (xlsx): margins (normal, narrow, wide), orientation,
  print area (the selection, or cleared) and scaling (none, the sheet on one
  page, all columns on one page). A sheet's setup is the line
  `Q\tsheet\torientation\tmargins\tfit\tprint area` (`p`/`l`; margins
  empty when the file has its own that match no preset). Saving writes
  `pageMargins`, the `pageSetup` attributes `orientation`, `fitToWidth`
  and `fitToHeight` (paper size and the rest kept), `sheetPr/pageSetUpPr
  fitToPage` and the `_xlnm.Print_Area` name — only for sheets whose setup
  changed, so a file's settings stay untouched otherwise. Printing uses the
  print area, orientation, margins and scale.
- **Outline** (Data tab): group and ungroup rows or columns (levels 1–7),
  hide and show the detail of the group at the selection, clear the
  outline. The level is the sixth field of `W`/`H` lines
  (`H\tsheet\trow\theight\th\tlevel`), written as `outlineLevel` on rows
  and columns plus `outlineLevelRow`/`outlineLevelCol` in `sheetFormatPr`.
  Sessions without `O\toutline` (from before) leave the file's levels alone.
- **Names** (Formulas → Name Manager, Define name): the workbook's names
  are `D\tname\treference` lines (`O\tnames` marks them as complete). They
  work in formulas, in the name box and follow inserted or deleted rows and
  columns and renamed sheets. Names a sheet owns and built-in names stay as
  the file has them; a name still as it was read keeps the file's element.
- **Sparklines** (Insert → Sparklines): line (with markers if wanted),
  column and win/loss sparklines drawn in their cells, for a data range and
  one location cell, or one per row or column of the data. A group is a
  `K\tsheet\tid\t{"type","color","markers","items":[[data,at],…]}` line,
  written as an `x14:sparklineGroup` in the sheet's extension list (added
  to the file's own sparkline groups). *Clear* takes the selected cells out
  of the groups made here. Sparklines of the file are shown and kept as they are.
- **Slicers** (Insert → Filters): a pane at the right with one box of
  value buttons per chosen column of the sheet's filter (a filter is set up
  first if there is none). A click shows only that value, Ctrl+click adds or
  takes away one; values the other columns' filters leave out are dimmed.
  The slicers only drive the filter: the filter is saved in the file (the
  `A` line), while which slicers are open is kept per file in the browser.
  They are not written as slicer objects.

### Word documents in the browser

![Ondura Text](screenshots/word.png)

docx files open in the web app's text editor (click the file, or *Open in
the browser*; *New document* creates an empty docx). As with spreadsheets,
the file stays the real thing and is written back as people edit, starting
from the copy kept when it was opened (same sessions, versions, conflict
handling, unsaved-edit writes and endpoints; `docxfile.rs`).

- **While open**, the document holds one line per paragraph (and lines for
  styles, lists and the page size, read only): `P <id> <paragraph settings>
  <runs>`, runs with their formatting (`b`, `i`, `u`, `s`, `sup`, `sub`,
  `fg`, `hl`, `sz`, `f`), `x=<n>` for the file's run they came from, links
  (`h=k<n>` the file's, `h=u:<address>` new), and `o=<n>` for things kept as
  they are (pictures, footnote and comment marks, fields, bookmarks, page
  breaks, equations). Paragraph settings: style, alignment, list (`n=` the
  file's, `l=b|n:<level>` new), table cell (`t=<table>:<row>:<cell>`,
  `cs`, `vm`), `bp=<id>` (made from that paragraph). Edits in different
  paragraphs merge.
- **Writing back:** paragraphs whose line didn't change are copied as they
  were; changed ones keep their settings and the formatting of the runs they
  came from (fonts, sizes, theme colours, character styles) with the changes
  applied in schema order. Tables keep their layout and cell settings;
  headers, footers, footnotes, comments, sections, pictures, styles and all
  other parts stay. New lists get list definitions in the numbering part
  (made when missing); new links get relationships.
- **Kept, not edited:** paragraphs with tracked changes, content controls or
  similar are shown but locked; content controls between paragraphs (such
  as a table of contents), nested tables and cells with them are shown as
  boxes and kept.
- **Tables:** rows and columns are added and removed in the editor (and new
  3 × 3 tables inserted). Cells then carry `tc=<row>:<cell>`, the cell of
  the file they came from, so rows and cells keep their settings (heights,
  borders, shading, widths); new ones copy their neighbours' (without
  continuing vertical merges) and the column grid follows.
- **Pictures** are inserted at the cursor (PNG, JPEG, GIF; sized to fit the
  page, see `POST …/office/upload`): a run `o=n;k=img;src=upload:<name>`
  becomes an inline drawing with the picture in `word/media/`.
- **Header and footer** (the last section's default ones) are shown
  greyed at the top and bottom of the page (`R` lines: kind `h`/`f`, text,
  `e` when editable) and printed with it. Simple ones — only text, tabs and
  fields — are changed with a double-click as plain text, page fields
  shown as `{PAGE}` and `{NUMPAGES}`; they are written anew from the text
  with the settings of their first paragraph and run, the tokens as
  `w:fldSimple` fields. A document without a header or footer gets one
  (`word/headerO1.xml` / `footerO1.xml`, a relationship, a reference in the
  last section). Headers with pictures, tables, shapes or content controls
  (or fields other than page numbers) are only shown.
- **Mentions:** a comment or reply naming `@address` calls
  `POST /mail/api/cloud/office/mention { item, text }`: people who can open
  the file get a notice (and an e-mail when they have a mailbox) with the
  link `/files#open=<item>`, which opens the file in its editor
  (`GET …/office/item?item=` gives the file to open); the addresses of those
  who can't come back and the editor says so.
- **Comments** from the file are shown beside the page (`K` lines; marks
  `k=cs|ce|cr;c=<id>` in the paragraphs), with the text they're about
  highlighted. People who can edit add comments to selected text, reply,
  resolve or reopen and delete them (with their replies); deleting the text a
  comment is about deletes the comment. They're written into the file's
  comments part, replies and done marks into the extended part Word uses
  (both made when the file has none), so Word and LibreOffice show them.
- **Tracked changes** are shown in colour (inserted text underlined green,
  deleted text struck through red: runs `rv=i` / `rv=d` of the locked
  paragraphs that hold them, with `rx` the change's id). A click on a
  change accepts or rejects just that one; *Accept all* / *Reject all*
  (`POST …/office/revisions` with `{ item, doc, rev, accept, id? }`) writes what
  was edited so far, settles every change in the document, its headers,
  footers and notes (moves too; rejected formatting changes keep the new
  formatting), keeps the file before as a version and answers the new
  session, which the editor reopens; others are asked to reopen.
- **Recording changes:** ⇄ turns tracking on or off for everyone (a `T on`
  line, written as `w:trackRevisions` in the settings part, which is made
  when the file has none; a file that tracks opens with it on). While on,
  typed and pasted text is marked inserted and removed text stays, marked
  deleted (runs `rv=i` / `rv=d` with the author `ra` and time `rd`, no
  `rx`); removing one's own new text just removes it. They are written as
  `w:ins` / `w:del` with that author and date, so Word and LibreOffice show
  them as changes. A click on one accepts or rejects it in the editor;
  *Accept all* / *Reject all* include them. New paragraphs, joins and
  formatting are not recorded.
- **Pasting** formatted text (from web pages, Word, LibreOffice) keeps bold,
  italic, underline, strike-through, super/subscript and colours,
  paragraphs, headings (as the file's heading styles) and bulleted and
  numbered lists; plain text is pasted as before.
- **Editor:** a page as wide as the document's, styles with their look
  (from the styles part), paragraph style, font, size, bold, italic,
  underline, strikethrough, super/subscript, text colour, highlight, clear
  formatting, alignment, line spacing (`ls`, a multiple; written as
  `w:spacing w:line`, other spacing kept; paragraphs without `ls` keep
  theirs), space before and after paragraphs (¶; `sb`/`sa` in px, written
  as `w:spacing` `before`/`after`, read where a paragraph sets them), bulleted and numbered lists with levels (Tab /
  Shift+Tab), links (Ctrl+K), page breaks (Ctrl+Enter or ⤓; a run
  `o=n;k=page` written as `w:br w:type="page"`), pictures shown and
  inserted, tables inserted and changed, comments, undo/redo of one's own edits, formatted paste, others'
  cursors live; the word count (characters in its tooltip) beside the
  status; a navigation pane listing the headings (a click goes there).
- **Cell shading** (▦ colour, ▢ none) for the table cells in the selection:
  `sh=RRGGBB` (or `none`) on the cell's paragraphs, read from and written as
  the cell's `w:shd` fill in schema order; cells without `sh` keep theirs.
- **Zoom** (50–200 %, beside the word count) changes only how the page is
  shown; the choice is kept in the browser.
- **Special characters** (Ω): a menu of common signs (currency, maths,
  quotes, arrows, …) put in at the cursor. **Change case** (Aa) turns the
  selection to upper case, then lower case, then capitalized words (not
  while changes are tracked).
- **Pictures** are resized with the corner handle a click shows (the shape
  is kept): the run's `w`/`hh` (px) change, and a picture of the file gets
  its `wp:extent` and `a:ext` sizes rewritten (copied as it was otherwise).
- **Footnotes** (¹): `F\tid\ttext` lines hold the footnotes (those of the
  file are shown, numbered in the order of their marks, and kept as they
  are); a mark is a run `k=fn;fn=<id>`. A new footnote (id not a number,
  its text changed with a click) is written into the footnotes part with
  the next free id — the part, its relationship and content type are made
  when the file has none — and its mark as a superscript
  `w:footnoteReference`. Footnotes whose mark was deleted are not written.
- **Endnotes** (ⁱ, References tab): the same as footnotes with `E\tid\ttext`
  lines and runs `k=en;en=<id>`, shown with lower-case Roman numerals after
  the footnotes at the end of the document and written into the endnotes
  part as `w:endnoteReference` (the part is made when the file has none).
- **Breaks** (Layout → Breaks): a page break, a column break (run `k=colbr`,
  written `w:br w:type="column"`) and section breaks. A section break is
  the paragraph key `sx=n` (next page) or `sx=c` (continuous): the paragraph
  gets a `w:sectPr` copied from the document's last section with that
  `w:type`. Section breaks of the file are kept in the paragraph's own
  properties.
- **Line numbers** (Layout): the tenth field of the `G` line is `1` when the
  last section has `w:lnNumType` (written with `countBy="1"`, restarting
  continuously; removed when the field is empty).
- **Design tab**: page colour and watermark are the line
  `V\tcolour\twatermark` (written only when one of them is set). The colour
  is the document's `w:background` (with `w:displayBackgroundShape` in the
  settings so other apps show it); the watermark is the text of a VML
  text-path shape in the default header (the same shape other apps write,
  found by `PowerPlusWaterMark` or a `v:textpath`), made with a header when
  the document has none. The header's own text stays editable; the
  watermark run is left out of it.
- **Drop cap** (Insert → Text): the first letter of the paragraph moves into
  a paragraph of its own before it, key `dc=d3` (in the text) or `dc=m3` (in
  the margin), written as `w:framePr w:dropCap="drop|margin" w:lines="3"`
  with exact line spacing, as other apps keep drop caps. The editor floats
  that paragraph beside the next lines. *None* moves the letter back.
- **Hyphenation** (Layout): the line `Z\ton` is `w:autoHyphenation` in the
  settings; the editor hyphenates with the browser (`hyphens: auto`).
- **Equations** (Insert → Equation): typed in a linear form (`(a+b)/2`,
  `x^2`, `x_i`, `\sqrt(x)`, `\sum_(i=1)^n i`, `\alpha`, …) with buttons for
  structures and symbols and a live preview; shown as MathML. They are
  objects `k=eq;m=<linear form>` (`;`, `=` and `%` percent-encoded). The
  file's Office Math (`m:oMath`) is read into its linear form for showing
  and kept as it is; a new or changed one (`o=n`, double-click to change)
  is written as `m:oMath` from the linear form (fractions, scripts, roots,
  brackets, n-ary operators). The conversions live in `mathlin.rs`.
- **Citations and bibliography** (References): sources are `C` lines
  (`C\ttag\ttype\tauthors\ttitle\tyear\tpublisher\tcity\turl\tjournal`), kept
  in the document's custom XML part with the bibliography namespace
  (`b:Sources`, the source manager other apps use; made with its item
  properties when the file has none). Sources that didn't change keep their
  element as in the file. *Insert Citation* puts in `k=cit;c=<tag>`, written
  as a `CITATION tag` field showing "(Author, Year)"; *Bibliography* is a
  `B` line `k=bib;h=<heading>`, written as a content control
  (`docPartGallery` "Bibliographies") with a `BIBLIOGRAPHY` field marked
  dirty and the entries in an author–year style. Code in `docxbib.rs`.
- **Index**: *Mark Entry* puts in `k=xe;c=<term>` (an `XE "term"` field,
  shown with the paragraph marks); *Insert Index* is a `B` line `k=idx`,
  written as a content control tagged `Index` with an `INDEX` field marked
  dirty and the marked terms in order (page numbers come when another app
  updates the field). *Update* writes a bibliography or index of the file
  again from the document as it is now.
- **Envelopes and labels** (Mailings → Create): print an envelope (DL, C5,
  C6, C4 or No. 10; delivery address from the selection, return address the
  user's name) or a sheet of labels (common A4 layouts) through the print
  view. With a recipient list loaded, «Fields» are filled in and there is
  one envelope or label per recipient. Nothing is added to the document.
- **Mail merge** (Mailings tab): recipients come from the address book, a
  CSV file or a list typed in (semicolon separated, first line the field
  names). Merge fields are plain text `«Field»` in the document, so the file
  stays an ordinary document; a greeting line puts in "Dear «Name»,".
  Preview shows the document with the fields of one recipient filled in
  (read only while on), moving through the records. Finish prints all
  letters through the print view (one after the other, each on new pages)
  or sends each recipient an email with the merged text (`POST
  /mail/api/send`, recipient address from a chosen field).
- **Table of contents** (≣): put in before the current paragraph as a `B`
  line `k=toc` (shown with the headings as they are now). Written as a
  content control (`docPartGallery` "Table of Contents") holding a `TOC \o
  "1-3" \h \z \u` field marked dirty, with the headings of levels 1–3 as
  its text (the file's `toc N` styles, or indents); Word fills in page
  numbers when it updates the field. Tables of contents of the file are
  read as `k=toc` blocks and kept.
- **Page layout** (▭): portrait or landscape, normal, narrow or wide
  margins, one to three columns. The page is the `G` line:
  `G\twidth\tleft\tright\theight\ttop\tbottom\torientation\tcolumns\tlinenumbers`
  (twips, orientation `landscape` or empty), from the last section's
  `w:pgSz` / `w:pgMar` / `w:cols`. A changed line rewrites those elements
  (other attributes such as header and gutter kept; changed columns become
  equal columns) or adds them in schema order; a line with fewer fields
  (an older session) leaves what it doesn't state as it is.
- `GET /mail/api/cloud/office/media?item=&path=word/media/…` serves the
  pictures of an open file to people who can open it.
- **Charts** in a document (`k=chart;src=word/charts/…`, kept as they are)
  are drawn from the values the chart part keeps:
  `GET /mail/api/cloud/office/chart?item=&path=` answers its kind, title,
  categories and series (`sheetlook::chart_cached`).

### OpenDocument files

**ods files the editor can hold completely** open as themselves and are
saved as ods (`odswrite.rs`): sheets, cells, formulas (written in
OpenFormula with the results the browser worked out), bold, italic,
underline, strike-through, wrapping, borders, alignment, colours, font
sizes and names, number formats (decimals, thousands, percentages, dates,
times, text around them), column widths, row heights, hidden rows and
columns, merged cells, frozen rows and columns and notes. That is every
ods file without pictures, charts, drawings, validations, conditional
formats, named ranges, database ranges, pivot tables or forms (`GET
/mail/api/cloud/office/odf?item=` → `{ "direct" }`). In them the editor
offers no charts, pictures, conditional formats, dropdown lists or pivot
tables, which ods files edited here can't keep.

**odt files the text editor can hold completely** open in it as themselves
and are saved as odt (`odtwrite.rs`, from the editor's text form):
headings, title and quotes, alignment, spacing before and after, line
spacing, bulleted and numbered lists with levels, bold, italic, underline,
strike-through, super/subscript, colours, highlighting, font sizes and
names, links, line breaks, tabs, page breaks, tables (columns spanned, rows
merged, cell shading), the page (size, orientation, margins, columns),
plain header and footer text with page numbers, **pictures in the text**
(anchored to a character or paragraph; shown from the file's `Pictures/`,
new ones put in, written as `draw:frame`s with the bytes in `Pictures/` and
the manifest) and **comments** (over a range or on a point, with author,
date, resolved and replies — `office:annotation` with
`loext:parent-name`/`loext:resolved`; LibreOffice shows them),
**footnotes and endnotes** (`text:note`, shown at the end of the page and
editable there; endnotes keep their kind through their id `oe…` and are
written back as endnotes; new ones inserted with *Insert footnote*), a
**table of contents** (a block the editor shows; written as
`text:table-of-content` over headings of levels 1–3 with its title, entries
filled in, page numbers added when LibreOffice updates it; ≣ inserts one),
**fields** (page number and count, date, time, author, title, subject, file
name, chapter, creator and creation date — `k=fld` objects with the
element in `fk` and its attributes in `fa`, written back as they were;
the document's metadata is kept, so the title field still shows it) and **tracked changes** (text
inserted or deleted within a paragraph, with author and date:
`text:tracked-changes` with `text:changed-region`s, `text:change-start`/
`text:change-end` around inserted text and `text:change` where text was
deleted; whether changes are recorded is `text:track-changes`). Changes
across paragraphs are kept too: an insertion running on into the next
paragraph marks it `pi=<id>` (its break was inserted; rejecting joins it to
the paragraph before), and deleted text with paragraph breaks carries
`dp=1` (written back as a deletion of several paragraphs; rejecting splits
the paragraph there again). The
file's changes keep their ids; paragraphs with them are locked until the
change is accepted or rejected, which `POST …/office/revisions` does for
odt as for docx (saving first, then settling the changes in the text form
and writing the file again). That is every odt file without other drawings
(shapes, text boxes, pictures anchored to the page), embedded objects,
notes of more than one plain paragraph, format changes, sections,
other indexes, other fields (user fields, variables, sequences, references),
tables inside tables or other headers and footers (`odf` answers `direct`
for it).

**odp files the slide editor can hold completely** open in it as themselves
and are saved as odp (`odpwrite.rs`; while open, the slides live in the
editor's model and a pptx made from the file is kept for its pictures):
page size, slides in order (hidden ones marked), slide colours, text boxes
and shapes the editor knows (preset geometry, fill, outline and width,
rotation, text anchoring) with paragraphs (alignment, bullets and
numbering with levels) and runs (bold, italic, underline, strike-through,
size, colour, font), lines, pictures, tables (column widths, row heights,
cell fills and text) and speaker notes. **Master pages with their designs**
are kept: each master becomes a layout of the editor (`L` line with id
`odp:<master name>`; its background — colour, picture, or a gradient's
first colour — and its drawings shown on every slide that uses it, its
title and outline frames as placeholders for new slides, *New slide* lists
the masters by name). Slides name their master (`l`) and whether they show
its drawings (`nm` ↔ `presentation:background-objects-visible`); a slide
without a colour of its own shows its master's background. The file's
styles part and the pictures it uses are kept with the session
(`ondura/odp-styles.xml` in the session's pptx, `odf::odp_session`) and
written back unchanged, so the masters stay exactly as LibreOffice made
them (the page size then stays the file's; drawings of a master the editor
doesn't know are kept but not shown). **Charts** (embedded chart objects)
come in as the editor's charts — kind (column, bar, line, area, pie,
doughnut, scatter), stacking, title, categories, series names, values and
colours from the chart's own data table (`odf::odf_chart`) — and are written
back as chart objects (`Object <n>/content.xml` with a data table the series
read from, a legend and the series colours; other chart formatting starts
anew); new charts work too. **Effects** of LibreOffice's presets that the
editor knows (appear, fade, fly, wipe, zoom, ascend, grow and shrink, spin,
fade out, disappear, custom motion paths) on whole drawings, started on a
click, with or after the previous, become the slide's `an` and are written
back as an ODF main sequence (drawings get `draw:id`/`xml:id`);
**transitions** (fade, push, wipe, cover, split, zoom, dissolve, advanced by
hand) are kept as `smil:type`/`smil:subtype`. That is every odp file whose
slides have no other objects, other effects (sounds, text by letters,
interactive sequences), automatic advance, table designs, custom drawings,
connectors or 3D, and whose masters hold no objects, 3D or animations.
(*Edit a copy as
.pptx* still puts the slides on blank layouts.)

Other ods, odt and odp files are edited as a copy: opening one in Files (or *Edit a
copy as .xlsx/.docx/.pptx* in its menu) asks, then `POST
/mail/api/cloud/office/convert` (`{ "item" }`) writes `<name>.xlsx`,
`<name>.docx` or `<name>.pptx` beside it — or into the
person's own files when they can only read there (`elsewhere: true`) — and
the editor opens the copy; the original stays unchanged (`odf.rs`).

- Spreadsheets bring sheets, values, formulas (OpenFormula turned into the
  editor's syntax, with the results the file holds), merged cells, column
  widths, row heights, hidden rows and columns, bold, italic, underline,
  strike-through, wrapping, borders, alignment, colours and number formats
  (numbers, percentages, currencies, dates, times).
- Text documents bring headings, alignment, bulleted and numbered lists with
  levels, bold, italic, underline, strike-through, super/subscript, colours,
  highlighting, font sizes and names, links, line breaks, tabs and tables
  (columns spanned).
- Presentations bring the page size, slides in order, text boxes and
  outlines (run looks: bold, italic, underline, strike-through, size, colour,
  font; alignment; bullets and numbering with levels; line breaks), shapes as
  the closest preset with fill and outline (text centred), lines, pictures,
  tables (column widths, row heights, cell colours) and page colours (as a
  rectangle behind the slide), each on a blank layout.
- Pictures (in text documents and spreadsheets), charts, comments, notes,
  conditional formats, master page drawings, animations and the like stay
  only in the original.

### Function suggestions

Typing a formula's function name in a cell or the formula bar lists the
matching functions the editor calculates (with the German names when the
web app is in German); arrow keys choose, Tab or a click takes one with its
opening bracket.

### Fill handle

The square at the selection's corner is dragged down or to the right to
continue each column (or row) of the selection: numbers keep their step
(one number is copied, one date goes on by a day), text ending in a number
counts on (`Posten 1, 2, …`), weekday and month names (German or English,
full or short) continue, formulas move along, anything else repeats. One
undo step.

### Format painter

🖌 in the text and spreadsheet editors copies the look where the cursor is
(text: the run's formatting; spreadsheets: the active cell's format) and
puts it on the next selection made with the mouse.

### Find and replace

Ctrl+F (or 🔍) opens a find bar in every editor; Ctrl+H opens it with the
replace field. Enter and Shift+Enter step through the matches, *Aa* matches
case, Escape closes it.

- **Word documents:** text of all paragraphs (table cells included; the
  header and footer are not searched); replacing goes through the editor's own editing, so
  it is one undo step and recorded as a tracked change while tracking is
  on. Paragraphs locked by the file's tracked changes are found but not
  changed.
- **Spreadsheets:** shown values on every sheet; replacing changes typed
  values, not formulas.
- **Presentations:** text in shapes and table cells on every slide, run by
  run; the slide is opened and the shape selected.
- **PDF files:** the pages' text (from `pdftotext`), also across words; the
  match is marked and scrolled to. Nothing is replaced.

### Printing

The text, spreadsheet and slide editors have a *Print* button that prints
what the editor shows: documents as pages with the file's page size and
margins, spreadsheets as a table of the selection (or the used range, with
merged cells, cell styles and conditional formats), and presentations one
visible slide per page. Printing goes through a hidden, sandboxed frame,
so the browser's print dialog can also save a PDF. The PDF editor saves
pending changes and opens the file itself for printing.

### Presentations in the browser

![Ondura Slides](screenshots/powerpoint.png)

pptx files open in the web app's slide editor (click the file, or *Open in
the browser*; *New presentation* creates a 16:9 pptx with title, content,
title-only and blank layouts). As with the other formats, the file stays the
real thing and is written back as people edit, from the copy kept when it
was opened (same sessions, versions, conflict handling, unsaved-edit writes
and endpoints; `pptxfile.rs`).

- **While open**, the document holds JSON lines: `F` (slide size), `L`
  layouts (read only: background, what layout and master draw, placeholders
  with their looks), `S` slides in order (part in the file, copied-from,
  layout, hidden, speaker notes) and `E` elements per slide in drawing order
  (shapes and text boxes, pictures, lines, kept objects). Text keeps only
  what the file states per run (`b`, `i`, `u`, `s`, size, colour, font,
  `hl` highlight, `bl` baseline shift in percent for super/subscript, `sp`
  character spacing in pt, `cap` all/small capitals; fields `fld` with
  `ft` their kind, e.g. `slidenum`) and paragraph (alignment, level, bullet,
  `ls` line spacing as a multiple, `sb`/`sa` space before/after in pt), with
  `x` pointing at the file's run
  or paragraph whose other settings stay; `def` carries the inherited look
  (placeholder → layout → master → theme) for showing.
- **Writing back:** unchanged elements keep their XML byte for byte; moved,
  resized, recoloured or retyped ones are changed in place (position, fill,
  outline, geometry, paragraphs with their original settings); new shapes,
  text boxes, lines and pictures are added; placeholders on new slides
  inherit the layout's position. Slides are added (from a layout), copied
  (with everything on them, charts and tables included), removed (with their
  notes page) and reordered in the presentation part; masters, layouts,
  themes, transitions, animations and all other parts stay.
- **Text tools:** font (written as the run's `a:latin`), size, bold,
  italic, underline, strike-through, colour, alignment, bullets and levels,
  for the selected text or the whole selected element; ⊞ places the
  selected element at the slide's left, centre, right, top, middle or bottom.
- **Tables:** the text of a cell is edited in place (double-click the
  cell; same formatting tools as text boxes) and written into that cell,
  which keeps its look; rows and columns stay as they are. The ▦ button
  inserts a new 3 × 3 table, written as a graphic frame without a table
  style whose cells carry thin grid lines. Right-clicking a cell inserts
  rows above/below and columns left/right, or deletes the row or column.
  New rows and columns copy the look of the row or column next to them
  (the table keeps its width; a new row adds height). The text form keeps
  which of the file's rows and columns each one stands for (`ro`, `co`),
  and the writer rebuilds the table from the file's own rows, cells and
  grid columns. Tables with merged cells (`fixed`) keep their rows and
  columns.
- **Kept, not edited:** groups, charts, diagram graphics and other objects are
  shown (groups drawn; charts drawn from the values their chart part keeps
  — `chart` with kind, title, categories and series, see
  `sheetlook::chart_cached` — the rest as a box) and can be moved, resized or
  deleted; their content stays.
- **Layout of a slide** (Home → Layout, Reset): the slide's `l` changes
  and its placeholders move to the new layout's places (matched by kind and
  index; a subtitle and body text stand in for each other), empty ones the
  layout has no place for go and the layout's other placeholders are added.
  The writer points the slide's layout relationship at the new layout.
- **Slide master** (View → Slide Master): shows the master's layouts and
  changes the master's background colour and its theme's heading and body
  fonts, the `M` line. Changed values are written into the master
  (`p:bg` with a solid fill) and the theme (`a:majorFont`/`a:minorFont`
  latin typeface); layouts with their own background keep it. Text that
  inherits the theme fonts shows the new ones right away.
- **Diagram graphics** (Insert): a list, process, cycle, hierarchy (levels
  by indenting the lines) or pyramid built from ordinary shapes and
  connector lines, so every program shows and edits them.
- **Speaker notes** are written into the slide's notes page (its body
  placeholder, not the slide picture). A slide without one gets a notes
  page when notes are typed (`ppt/notesSlides/notesSlideO<n>.xml`); a file
  without a notes master gets one too, with its own copy of the theme and
  a `p:notesMasterIdLst` entry.
- **Editor:** slide list with drag-and-drop, hide/show, duplicate and
  delete; selecting, moving and resizing (Shift keeps the aspect), arrow
  keys; text editing in place (double-click or Enter) with size, bold,
  italic, underline, strike-through, colour, alignment, bullets, numbering
  and levels; shapes (20 presets and lines), text boxes, pictures (PNG,
  JPEG, GIF), fill and outline colours, front/back; undo/redo; full-screen
  presenting (F5; arrows, Space, click; hidden slides skipped).
- **New charts:** *📊* puts a column chart with sample data on the slide
  and opens its data, where the kind (column, bar, line, area, pie,
  doughnut), title, categories, series and values are set. It is written
  as a chart part of its own (`ppt/charts/chartO<n>.xml`) with the data in
  it as literals (`c:strLit` / `c:numLit`, no embedded workbook).
- **Chart data:** double-clicking a chart opens its data (title,
  categories, series names and values; rows can be added and removed).
  Saving writes them into the chart part's cached values (`c:strCache` /
  `c:numCache`, formulas kept), which PowerPoint and LibreOffice draw. A
  workbook embedded in the chart keeps its old values, and a copied slide
  shares the chart part with its original, so its data is changed on the
  original slide only.
- **Copy and paste:** Ctrl+C / Ctrl+X / Ctrl+V and Ctrl+D (duplicate) for
  shapes, text boxes, pictures, lines, tables and charts, also onto other
  slides: pasted as new elements (on the same slide slightly offset);
  placeholders become plain text boxes, free-form shapes rectangles.
- **Presenter view:** the current slide, the next one, its notes, the
  slide number and the time since starting; *Open audience window* opens a
  window (for the projector) that shows the slides, with transitions, and
  follows the presenter's keys and buttons.
- **Animations:** a slide's `an` lists its effects in order (element `e`,
  kind `k`, start `w`), read from its `p:timing`. Kinds: entrance — appear,
  fade in, fly in, wipe, zoom, float in (others the file has as
  `e<preset>`); emphasis — pulse, spin (others `m<preset>`, played as a
  pulse); exit — fade out, disappear (others `x<preset>`, played as fading
  out); motion paths — `path:<ms>:<path>` with the path as PowerPoint writes
  it (fractions of the slide, `M`, `L`, `C`, `Z`, relative forms too),
  played by moving the element along it (curves in steps) for its length,
  where it stays afterwards. Each
  starts on a click, `with` the previous effect or `after` it; effects at
  the start that don't wait for a click run when the slide comes up. The
  toolbar sets the effect and its start for the selected element (badges
  show the click it comes with, ▶ for the slide's start); deleting the
  element removes it. When the file's animations are only such effects,
  one per element (`ae`), a changed list is written as a new `p:timing`
  (PowerPoint's preset ids, a click group per click, steps of 0.5 s for
  `after`); slides with other animations keep theirs (`ae: false`, the
  choice is disabled). Presenting and the presenter view play them click
  by click; coming back shows the end state. LibreOffice reads the written
  effects with their kinds and starts.
- **Transitions:** each slide's transition is read (`tr` on its `S` line:
  the kind of `p:transition`, also inside `mc:AlternateContent`) and can be
  set in the toolbar — fade, push, wipe, cover, split, zoom, dissolve, cut
  or none; a changed one is written as `p:transition` (medium speed) after
  `p:clrMapOvr`, replacing the old one. Presenting plays it (as a CSS
  animation, not with reduced motion) when moving forward.
- **Morph** (`tr` `morph`): written as `mc:AlternateContent` whose choice is
  `p159:morph` (by object) and whose fallback is a fade, so apps without
  morph fade. In the show, elements found on both slides (same source
  shape, placeholder, text, picture or plain shape) glide from their old
  place, size and rotation to the new one; the rest fades in or out.
- **Moving on by itself:** `adv` on the `S` line is the seconds after which
  the show goes to the next slide (`advTm` of `p:transition`, in ms; set on
  every transition of the slide, or a transition holding only it is added).
  The show honours it unless *Use timings* is off.
- **Sounds** (Insert → Audio; `k` `audio` on an `E` line, `src` the media
  part or `upload:<name>`): WAV, MP3 or M4A, shown as a speaker. Written as
  a `p:pic` with `a:audioFile` (linked) and `p14:media` (embedded) pointing
  at `ppt/media/<name>` and a speaker picture; sounds of the file are read
  the same way. A `play` effect (preset class `mediacall`, a `playFrom(0.0)`
  command with the sound's `p:audio` media node in the timing) starts it.
- **Record** (Slide Show → Record): a rehearsal with the microphone on.
  What is said while a slide is up is mixed down to a mono 22 kHz WAV,
  uploaded and put on the slide as a sound in the bottom right corner with
  a `play` effect at the start (replacing the slide's earlier narration),
  and the time spent on each slide becomes its `adv`.
- **Vertical text anchor:** `va` on an `E` line (`t`, `ctr`, `b`) is the
  element's own `anchor` on `a:bodyPr`; elements without it inherit theirs.
- **Slide background** (▨): a colour of its own (`bg.c` on the `S` line,
  written as `p:bg/p:bgPr` with a solid fill at the start of `p:cSld`) or
  back to the layout's (the slide's `p:bg` removed). Picture backgrounds
  are shown and kept as they are.
- `POST /mail/api/cloud/office/upload?item=` (picture bytes, 15 MB, or a
  WAV, MP3 or M4A sound, 60 MB) →
  `{ src: "upload:<name>" }`: a picture or sound kept beside the session until the
  file is written; `GET …/office/media?item=&path=upload:<name>` shows it.

### Opening files in the web app

Clicking a file never downloads it by itself:

- Word, Excel, PowerPoint, OpenDocument, PDF and whiteboard files open in their editors.
- Files with macros (`.docm`, `.xlsm`, `.pptm`) open in the same editors as `.docx`, `.xlsx` and `.pptx`. A bar under the ribbon says that macros don't run in the browser. Saving patches the opened package, so the macro project (`vbaProject.bin`), its relationship and the macro-enabled content type stay in the file.
- Plain-text files (text, Markdown, logs, JSON, XML, YAML, configuration and source code, up to 5 MB) open in a text editor. Saving (also Ctrl+S) uploads the new text over the file, so the previous contents stay as a version. Markdown has a preview.
- Pictures, video and audio open in the viewer.
- Any other type shows "This file type can't be opened in the browser" with a download button.

Downloading is in the right-click menu (the same as the ⋯ menu) and for a selection: tick files with the circle in front of them (or Ctrl/Cmd-click) and use the bar at the bottom; more than one file comes as a zip archive.

### PDF files in the browser

![Ondura PDF](screenshots/pdf.png)

PDF files open in the web app's PDF editor (click the file; *Preview* in the
item menu shows the plain preview). It needs `pdftoppm` and `pdftotext`
(poppler-utils); without them PDF files open in the preview as before. As
with spreadsheets and Word documents, the file stays the real thing and is
written back as people edit, from the copy kept when it was opened (same
sessions, versions, conflict handling, unsaved-edit writes and endpoints;
`pdfedit.rs`).

- **While open**, the document holds one JSON line per page, form field and
  annotation: `P {"o","r","b"}` pages in the order shown (index in the file,
  rotation, visible box; a page without a line is removed), `V {"n","t","v",
  "w",…}` form fields (text, checkbox, radio, choice) with their widgets,
  `A {"id","p","k",…}` annotations (`highlight`, `underline`, `strike`,
  `ink`, `text`, `note`) with quads, paths, box, colour, width, text, font
  size and author; those read from the file carry `ref`, their object.
  Coordinates are PDF points on the unrotated page. Edits to different
  lines merge.
- **Writing back** appends an incremental update: changed annotations and
  fields replace their objects, new annotations come with appearance
  streams (so every viewer shows them), filled text fields get appearances
  in Helvetica (WinAnsi; other characters show as "?" in the appearance,
  the value keeps them), checkboxes and radio buttons switch states, and
  turned or reordered pages rewrite the page tree (flattened when it was
  nested). Everything already in the file stays byte for byte, so
  signatures stay valid for annotations and form entries; viewers count
  turned, moved or removed pages as changes to the signed document.
- **Removing pages** writes the file anew with only what is still used, so
  the removed pages are really gone (`pdfedit/clean.rs`): their text, notes
  and form fields (a field on several pages keeps the other places), the
  pictures, fonts and forms only they showed, also where all pages share one
  list of them, their part of the document structure with the texts for
  screen readers, bookmarks and named places that lead there (a bookmark
  with others below it stays, leading nowhere), and previews of the document.
  Links to them become null. Earlier versions of the file (Version history)
  still have the pages. Files whose cross-references are damaged are read by
  scanning and also written anew.
- **Pages into a new PDF:** *⎘* asks for page numbers (`1-3, 5`) and
  `POST /mail/api/cloud/office/extract { item, pages }` (pages by their `o`)
  writes a PDF of just those pages, as the editor shows them (turned,
  annotated), beside the file (or in one's own files when one can only read
  there), named `<name> (n pages).pdf`.
- **Putting pages in:** *□+* adds a blank page (the current page's size)
  and *📄+* the pages of another PDF after the current page. The other PDF
  is uploaded with `POST …/office/upload?item=` (PDF bytes; answers
  `{ src, pages: [{ b, r }] }`) and kept beside the session; its pages get
  lines `P {"o": <number past the file's pages>, "s": <src>, "i": <page>}`,
  blank ones `"s": "blank"` with their box. Writing copies each such page
  with what it uses (content, fonts, pictures, annotations — not that
  file's form fields or links to its other pages, nor what else is on a list
  of pictures its pages share) into the file, once per shared object. `pdfpage`/`pdfwords` take `src=` for those pages. A JPEG or
  PNG picture uploaded there becomes a page of its own (see below).
- **New PDFs** (`pdfedit/create.rs`): *New PDF* in Files starts with an empty
  A4 page (`POST …/office/new` with `kind: "pdf"`) or puts PDFs and pictures
  of the folder together, in the order they are ticked (`POST
  …/office/topdf { drive, parent, name, items }`, at most 200 files and
  the editing size limit together): every page of each PDF and a page per
  picture. Pictures get an A4 page turned to fit them, fitted inside a 1 cm
  margin and centred; JPEGs go in as they are, PNGs (8 bits per channel, not
  interlaced; grey, colour, palette, with transparency as a soft mask) are
  decoded and compressed again. The new file opens in the editor.
- **Redaction:** the black *ab* tool marks words (or, dragged where there
  is no text, an area) for redaction; marks are kept in the file as `Redact`
  annotations (red frame, `A` lines with `"k": "redact"`) until applied.
  *⬛✓* (`POST /mail/api/cloud/office/redact { item }`) applies them into a
  new file beside this one, `<name> (redacted).pdf` (`pdfedit/redact.rs`,
  `pdfedit/pagetext.rs`). On each marked page, and in the forms it draws,
  the glyphs inside the areas are taken out of the text, pictures that
  overlap them go as a whole (a scanned page is one picture), and so do
  drawings inside them; black boxes are drawn over the areas. Notes there go
  with their answers, form fields with all their places and values and the
  form's XFA copy, and what was marked also goes from the texts for screen
  readers. Where a font doesn't tell how wide its letters are, the line goes
  from the mark on. The file is written anew with only what is still used,
  without previews of the page or the document, so neither the removed
  content nor earlier revisions remain. If a page can't be read well enough
  for that, nothing is written and the editor says so.
  What stays: lines and coloured areas that reach beyond a mark (covered),
  bookmarks, attachments, and the document's properties such as title and
  author. The width of a removed word can still be seen, so a very short
  secret is better marked with some of the words around it. The open file
  keeps its marks and its text. Recorded as `pdf.redact`.
- **Signing with a certificate:** *🔏* signs the file as the editor shows it
  with the account's S/MIME certificate (Settings → S/MIME) into a new file
  `<name> (signed).pdf`: an incremental update adds a signature field with an
  `adbe.pkcs7.detached` CMS signature (SHA-256, RSA or ECDSA) over the whole
  file except the signature, the signer's name, time and an optional reason;
  visible at the bottom right of the current page or invisible. Earlier
  signatures stay valid. Checked with poppler's `pdfsig` ("Signature is
  Valid"). `POST /mail/api/cloud/office/sign { item, page, rect?, reason? }`.
  *🛡* lists a file's signatures (`GET …/office/signatures?item=`): signer,
  address, issuer, time, reason, whether the signature matches (`valid`,
  otherwise `cause`: `changed`, `parts` or `other`), whether it still covers
  the whole file (`whole`), whether the certificate leads to a trusted root
  (`trusted`; Admin Center → *S/MIME trust*, the same as for mail) and
  whether it had run out (`expired`). A green check needs all of them.
  Anybody can make a certificate with any name in it, so without a trusted
  root the list says that nobody confirms who signed. A signature has to be
  over everything but its own value: one that leaves out more of the file is
  not valid. Recorded as `pdf.sign`.
- **Not edited:** encrypted files can't be opened; existing annotations of
  other kinds (stamps, links, shapes…) and pushbuttons and signature fields
  stay and are shown as part of the page. Streams packed with Flate, LZW or
  run lengths or written as text (ASCII85, hex) are read, others (JPEG and
  other pictures) are kept as they are.
- **Editor:** pages drawn by `pdftoppm` from a copy without the annotations
  and fields the editor draws itself, page list with drag-and-drop, turning,
  moving and removing pages, zoom, marking text word by word (positions from
  `pdftotext -bbox`; a box where a page has no text), freehand drawing, text
  boxes, notes, a drawn signature (kept in the browser for next time), form
  fields filled in place, selecting, moving, recolouring and deleting
  annotations, blank pages and pages of other PDFs put in, undo/redo of one's own edits. A note says when the file is
  signed.
- **Changing page text:** with *Ꭲ✎* a click on a line takes its words
  (those close together on the same line, from `pdftotext -bbox`) into a
  text box over them, with a white background, the text and a size from the
  line's height, open for editing; `rp` keeps the box of the line it
  replaces. On saving, the line is replaced in the page itself: the glyphs
  drawn inside that box are taken out of the page's content stream (their
  advance kept as `TJ` spacing, so the rest of the line stays in place),
  and the new text is drawn into the page in Helvetica. Search, copying
  and `pdftotext` then find the new text only. Positions follow the
  content's matrices and text state; widths come from the fonts' `Widths`
  (or `W` for two-byte Identity-H CID fonts). Text inside form XObjects or
  in fonts with other multi-byte encodings, and lines drawn as graphics
  (link underlines, rules), stay; where nothing could be taken out the
  white background is painted over the old text instead. In a signed file
  the text box stays an annotation over the page, so the signature stays
  valid.
- `GET /mail/api/cloud/office/pdfpage?item=&page=&w=` → a page as PNG,
  `w` pixels wide (rounded up to 100; cached beside the kept copy);
  `GET /mail/api/cloud/office/pdfwords?item=&page=` → `{ w, h, words:
  [[x0, y0, x1, y1, text], …] }` in points from the top left of the visible
  page. Both only for people who can open the file.

## Authentication

The API lives under `/mail/api/cloud` and uses the webmail account, the same way
as the rest of the webmail API:

- **Webmail session cookie** — used automatically by the browser.
- **HTTP Basic** — for native clients.

Every mutating call must also send the header `X-Ondura-Mail: 1` (a CSRF guard),
exactly like the other webmail endpoints.

## Endpoints

Drives and libraries:

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/mail/api/cloud/drives` | List the drives the user can see (personal first, then libraries). |
| POST | `/mail/api/cloud/library` | Create a library (`{ "name": … }`). |
| POST | `/mail/api/cloud/library/rename` | Rename a library (`{ "drive", "name" }`, owner only). |
| POST | `/mail/api/cloud/library/delete` | Delete a library and its contents (`{ "drive" }`, owner only). |

Items:

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/mail/api/cloud/items?drive=&parent=` | List a folder's children (omit `parent` for the root); returns the breadcrumb, the caller's effective role, `requireApproval`, `canWrite`, `canManage` (may manage the folder's permissions), the library's `columns`, and per item `restricted`, `checkedOut`, `approval` and `fields` (values by column id). |
| POST | `/mail/api/cloud/folder` | Create a folder (`{ "drive", "parent", "name", "modified", "existing" }`; `modified`, optional, is the date it has on the computer it comes from, in Unix seconds). With `existing: true` a folder of that name that is there already is taken instead of making a second one. |
| POST | `/mail/api/cloud/doc` | Create a document (`{ "drive", "parent", "name" }`); returns the item id and the collab `doc` id. |
| POST | `/mail/api/cloud/rename` | Rename an item (`{ "item", "name", "taken" }`). `taken` (optional) says what happens when something else in the folder has the name: `"number"` puts a number behind it, `"refuse"` leaves the item as it is (`412`). The answer has the `name` it got. Without `taken` both have the name, which sync clients need between two steps. |
| POST | `/mail/api/cloud/move` | Move an item to another folder in the same drive (`{ "item", "parent", "taken" }`; `taken` as for renaming). |
| POST | `/mail/api/cloud/delete` | Move an item (and its subtree) to the recycle bin (`{ "item", "known" }`). `known` (optional) is the `mark` of the tree (`/cloud/tree`) the caller goes by: when the item or something in it was changed, made or moved there since, it stays (`412`). |
| POST | `/mail/api/cloud/upload?drive=&parent=&name=&modified=&over=` | Upload a file; the body is the raw file content and `Content-Type` its type. `modified` (optional, Unix seconds) is the date the file has where it comes from; without it the file gets the time of the upload. Uploading over a same-name file overwrites it and keeps the previous contents as a version. `over` (optional) says what the caller takes that file for, `<item>:<contents>` as listed or `new` for none: when it isn't so any more, nothing is stored (`412`). A new name or place later leaves the date. |
| POST | `/mail/api/cloud/dates` | Give files and folders back the date they have on the computer they come from: `{ "drive", "items": [[id, contents, time], …] }`, at most 1,000. Only an earlier date is taken, and only while the file has the contents the date belongs to (`contents` as listed). A folder with a date from a computer is listed with `contents` 1, otherwise with 0. |
| GET | `/mail/api/cloud/download/{item}` | Download a file. Pictures (not SVG), PDFs and plain text, Markdown and CSV are served inline so they can be previewed; HTML, SVG and everything else always as a download. Every file response carries a sandbox Content-Security-Policy (PDFs one without script), so a stored file can never run script in the server's origin. |
| GET | `/mail/api/cloud/digest/{item}` | The SHA-256 of a file's contents (`sha256`, and `contents` as listed), to tell whether a file on a computer is the same one without downloading it. |
| GET | `/mail/api/cloud/zip?items=1,2,3` | Download several files (folders with everything in them) as one zip archive. Items the user can't see are left out; at most 1 GiB and 10,000 files in one archive. Above that there is none (`413`) rather than one with something missing. |

Sharing and browsing:

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/mail/api/cloud/recent?limit=` | The user's most recently updated files and documents across all their drives, each with the drive it lives in. |
| GET | `/mail/api/cloud/shared-with-me` | Documents shared directly with the user (not ones they own), and library folders the user was added to without being a library member. Each entry has a `kind` (`doc` or `folder`). |
| GET | `/mail/api/cloud/search?q=` | Search files, folders and documents by name across every drive the user can see. |
| GET | `/mail/api/cloud/links?item=` | A file or folder's share links. |
| POST | `/mail/api/cloud/link` | Create a share link (`{ "item", "write", "upload_only", "expires_days" \| "expires_at", "password", "hide_download", "label", "note" }`; all but `item` optional, no expiry by default). |
| POST | `/mail/api/cloud/link/update` | Change a link (same fields as creating, plus `token`); fields left out stay as they are. Works for library links too. |
| POST | `/mail/api/cloud/link/revoke` | Revoke a link (`{ "token" }`); works for library links too. |
| GET | `/mail/api/cloud/library/links?drive=` | A library's own share links (owners). |
| POST | `/mail/api/cloud/library/link` | Create a link to a whole library (`{ "drive", … }` with the same fields as a file or folder link, owners). |
| GET | `/mail/api/cloud/shared/{token}` | Public: a share link's target (file, folder or library — `library: true`), no account required. |
| GET | `/mail/api/cloud/shared/{token}/items?parent=` | Public: browse a shared folder's subtree. |
| GET | `/mail/api/cloud/shared/{token}/download?item=` | Public: download a shared file (`item` names a file inside a shared folder); `inline=1` shows it in the browser. |
| GET | `/mail/api/cloud/shared/{token}/zip?parent=` | Public: a shared folder (or one below it) with everything in it as one zip archive. |
| POST | `/mail/api/cloud/shared/{token}/upload?parent=&name=` | Public, edit links and file drops only: upload into a shared folder, or replace a shared file. |
| POST/GET | `/mail/api/cloud/shared/{token}/office/{open,save,upload,media,sheetextras,chart,pdfpage,pdfwords}` | Public: the browser editors' calls for a file the link reaches (same bodies and queries as `/cloud/office/…`). |

### Share links

Files, folders and whole libraries can be shared with people outside the
organisation through a link that needs no account. In the web app this is
*Share* on a file or folder (*Share library* for a library); the Nextcloud
apps' *Share link* makes the same links (see [Nextcloud](nextcloud.md)). A
link is one of three kinds:

- **View only** — guests open, preview and download; a folder link lists the
  folder and the folders below it and offers *Download all* as a zip.
- **Can edit** — guests also upload into the folder, replace files (the old
  contents stay as a version) and edit Office files in the browser editors.
- **File drop** (folders and libraries only) — guests can only upload. They
  don't see what is in the folder, can't upload into folders below it, and a
  name that is taken gets a number (`Bewerbung (2).pdf`), so nothing that
  someone else dropped is overwritten.

Each link may also have an expiry date, a password, **hidden download**
(files can be viewed on the link's page but not downloaded, a deterrent rather
than protection: whatever a browser shows can be saved), a **label** that only
the people managing the link see, and a **note** shown to guests. Link lists
report `uploadOnly`, `hideDownload`, `label`, `note`, `downloads` (downloads
and zips through the link) and `hasPassword`, and give the organisation's
`policy`. Revoking a link removes it with its password and options; trashing
the item stops its links until it is restored. Every link may be copied, sent
by mail (a new message with the link, its expiry and a hint that the password
comes separately) or changed later.

Items with a working link carry a link icon in the file list (and share type
3 in WebDAV, so the Nextcloud apps show them as shared). **Shared by me** in
Files lists everything the person shares, grouped by item: their links, and
the documents they own that are shared with people; **Shares in libraries**
in Sites does the same for the libraries they manage (library links, links on
items, people on folder access lists). Each share can be copied, changed or
removed there (`GET /mail/api/cloud/shared-by-me`). Links open on the Files
app's address — its own host name when `[http.apps] files` is set.

Administrators set what links may do in the Admin Center under *Settings →
Public share links* (stored with the other settings, `shareLinks` in
`GET/PATCH /admin/api/settings`): turn public links off altogether (existing
links stop opening until they are allowed again), allow only view links (no
edit links or file drops), require a password, and set a longest expiry in
days — new links then expire after that at the latest, also when none was
chosen. The rules apply to new and changed links; a link made before a
password became required keeps working, but its password can't be removed.
Links to documents follow them as well (see [collab.md](collab.md)).

A share link may carry an expiry and a password. A guest
opening a password-protected link enters the password first (ten wrong tries
lock the link for 15 minutes); the browser then keeps it unlocked for a day,
until the password is changed. Passwords are stored as hashes and set with
`"password"` when creating a link or with `/cloud/link/update` (empty removes
it); link lists report `hasPassword`. Unlocking is
`POST /mail/api/cloud/shared/{token}/unlock` (`{ "password" }`).

**Search** (`GET /mail/api/cloud/search?q=`) finds files, folders and
documents in every drive the person can see by name or by what they say: a
job reads the text of new and changed files every five minutes (Office and
OpenDocument files, PDF with `pdftotext`, RTF, HTML, plain text; up to 25 MB
per file, a minute per run) and keeps it lower-cased in `drive_text`
(`filetext.rs`); documents are searched in their own text. Results found by
their content carry a `snippet` with the words around the match. The first 200
characters of a search count.

**Favorites**: any file or folder the user can open can be starred; Files lists
them under **Favorites** (`POST /mail/api/cloud/favorite` with
`{ "item", "on" }`, `GET /mail/api/cloud/favorites`; listings mark them with
`favorite`).

**Profile folders**: the Ondura Drive desktop app backs up Desktop, Documents,
Pictures, Music, Videos and Downloads of a computer into folders of the same
name at the top of the personal drive, and reports each of them
(`POST /mail/api/cloud/profile-folder` with `{ "item", "kind", "device", "on" }`,
`kind` one of `desktop`, `documents`, `pictures`, `music`, `videos`,
`downloads`; `on: false`
when the backup ends; table `drive_profile_folders`, one row per computer).
Listings of the top of the drive mark them with `profile: { kind, devices:
[{ name, at }] }`; Files shows them with the icon of their kind and a "Profile
folder" badge, always first in the list. The folder itself can't be deleted,
renamed or moved (`409`, also through the API, `403` for the Nextcloud apps); what is inside it is changed
as usual. The lock ends when the backup ends, when a computer that hasn't
reported for a week is released in the web app (the folder's menu, "Profile
folder"), or by itself after 30 days without a report (the app reports every
12 hours while it runs). Should the folder disappear from the drive anyway,
the app makes it again and uploads the files instead of deleting them on the
computer.

A link opens a guest view with no
account: a single file shows an inline preview (images, PDFs, text) with a
download button, and a folder can be browsed within its own subtree. An edit link
lets the guest upload — into the shared folder (and its subfolders) or as a new
version of the shared file; guest uploads are attributed to the account that
created the link and count toward that drive's quota. A file the link doesn't
show (labelled to stay inside, waiting for approval) isn't replaced through it:
an upload of that name gets a number. Guests don't see the names of files and
folders that are labelled to stay inside either. A link to an item in the recycle bin, also
through a folder above it, or one past its expiry, stops resolving.

Spreadsheets, Word documents, presentations and PDF files a link reaches open
in the browser's editors (*Edit in the browser* on a file link; a click in a
shared folder): edit links can change them, view links only read them, and a
file checked out by someone is read-only for guests. Guests join the same live
session as everyone else (shown as *Gast n*); their writes count as the link
creator's and toward that drive's quota. The editors' connection is
`/collab/ws?doc=<doc>&share=<token>`; for a link with a password, unlocking
sets its cookie for that path too. Version history stays with accounts.

A library link works like a folder link for the whole library. Folders with
their own permissions stay out of reach through any link created above them.

Version history:

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/mail/api/cloud/versions?item=` | A file's stored versions, newest first. |
| POST | `/mail/api/cloud/version/restore` | Restore a version (`{ "item", "version" }`); the current contents are snapshotted first, so a restore can be undone. |
| GET | `/mail/api/cloud/version/download?version=` | Download one stored version. |

A file keeps its previous contents as a version whenever it is overwritten, over
both the webmail upload and WebDAV. History is capped at the newest 50 versions
per file, and in a drive with a storage quota the versions take at most as much
as the quota (the oldest go first); version data is removed with the file when it is permanently deleted,
and, with file retention set in the Admin Center, once a version is older than
the set number of days (see [admin.md](admin.md)).

Recycle bin (per drive):

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/mail/api/cloud/trash?drive=` | List the drive's trashed items, most recent first, with `binDays` (days until items are removed for good, 0 = not automatically) and `canWrite`: for the drive and for each item, whether the caller may restore it or delete it for good. |
| POST | `/mail/api/cloud/trash/restore` | Restore an item (`{ "item" }`). When its folder, or one above that, is gone or in the bin itself, it returns to the drive root; when its name is taken by now, it gets a number. |
| POST | `/mail/api/cloud/trash/delete` | Permanently delete a trashed item and its subtree (`{ "item" }`); `409` for one that isn't in the bin. |
| POST | `/mail/api/cloud/trash/empty` | Permanently delete everything in the drive's bin (`{ "drive" }`). |

Deleting an item is a soft delete: it moves to the drive's recycle bin and stays
out of the normal listings, but still counts toward the storage quota until the
bin is emptied. With file retention set, the
server removes items from every bin a number of days after they were deleted;
the bin says so. Older versions of a file
don't count toward it. Each person sees how much their drive, its bin and its
versions take up, and their largest files, under *Settings → Storage* in the
web app (`GET /mail/api/storage`). Deleting a library is a hard delete of the
whole library.

When 50 files or more of a drive go to the bin within a day (those in a deleted
folder count too), somebody is told by mail, as it may have been a mistake or a
computer whose sync folder was damaged: in a personal drive its owner, whoever
deleted the files, in a library everybody who deleted that many. The mail names
some of them and links to the bin. It goes out when nothing was deleted for three
minutes, or after a quarter of an hour. The next mail about the same drive comes
after an hour at the earliest, with everything deleted since the last one.

Each library can also hold **plans** — shared task boards for its members
(see `webmail.md`, *Plans*); they are deleted with the library.

Files from the personal drive and from libraries can be added to an e-mail
straight from the web app's composer (**From Files**), as a copy or as a view
link.

Members (libraries only):

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/mail/api/cloud/members?drive=` | List members and roles. |
| POST | `/mail/api/cloud/member` | Add or change a member (`{ "drive", "email", "role" }`, owner only). |
| POST | `/mail/api/cloud/member/delete` | Remove a member (`{ "drive", "user" }`, owner only). |

Folder permissions (library folders; managing needs the library's owner role or
the owner role on the folder's own list):

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/mail/api/cloud/permissions?item=` | Whether the folder has its own permissions (`restricted`), the folder they come from otherwise (`inheritsFrom`), `canManage` and the access list. |
| POST | `/mail/api/cloud/permissions/restrict` | `{ "item", "restricted": true }` gives the folder its own list (a copy of the members); `false` makes it use the library's members again and drops the list. |
| POST | `/mail/api/cloud/permissions/set` | Add or change an entry (`{ "item", "email", "role" }`). |
| POST | `/mail/api/cloud/permissions/remove` | Remove an entry (`{ "item", "user" }`). |

Check-out and columns:

| Method | Path | Purpose |
| --- | --- | --- |
| POST | `/mail/api/cloud/checkout` | Check a file out (`{ "item" }`, editors); `423` if someone else has it. |
| POST | `/mail/api/cloud/checkin` | Check a file in (`{ "item" }`): the holder, or someone who may manage it to discard the check-out. |
| POST | `/mail/api/cloud/column` | Add a column (`{ "drive", "name", "kind", "choices" }`, owners); `kind` is `text`, `number`, `date`, `choice` or `yesno`. |
| POST | `/mail/api/cloud/column/delete` | Delete a column and its values (`{ "drive", "id" }`, owners). |
| POST | `/mail/api/cloud/library/settings` | Library settings (`{ "drive", "require_approval" }`, owners). |
| POST | `/mail/api/cloud/review` | Approve or reject a waiting file (`{ "item", "approve", "note" }`, owners). |
| POST | `/mail/api/cloud/field` | Set an item's value for a column (`{ "item", "column", "value" }`, editors); an empty value clears it. |

## Webmail

A **Files** entry appears in the webmail navigation when the module is enabled.
It shows the personal drive under **My Files**, a **Recent** list and a **Shared
with me** list of documents other people have shared directly, with folder
browsing, drag-free breadcrumb navigation, file upload and download, inline
previews in a full-window viewer (pictures, PDFs, text, Markdown rendered,
CSV as a table; arrow keys move through the folder's files), a list or tile
view (tiles show pictures as thumbnails and PDF and Office files as a picture
of their first page; the choice is remembered), new folders
and new documents, rename, share
links, version history, a **Recycle bin** that restores or permanently removes
deleted items, a search box that finds items by name across every drive, and —
for libraries — a member manager, **Manage access** for folders with their own
permissions, **Check out** / **Check in** on files, **Settings** (owners: approval
and columns) with a **Properties** dialog to fill in column values, sorting by
name, date, size or any column and filtering by a column value, **Approve** /
**Reject** on waiting files, and **Share library** for guest links to
the whole library. Checked-out files show who holds them, column values show
under the item name, and folders with their own permissions carry a lock. A
folder someone was added to opens from **Shared with me** inside its library.
Opening a document hands over to the
collaborative editor described in `collab.md`.

**Sites** — a site is a team's home in Ondura Sites: a name, a description,
members, several document libraries and lists. Sites are listed at the top of
the Sites side bar; libraries that belong to no site follow. Anyone can
create a site and becomes its owner.

- **Members** have the same roles as in libraries (owner, editor, viewer). A
  site's members are kept as members of each of its libraries with the same
  role, so adding someone to the site opens all of its libraries to them;
  removing them takes that access away again, also from an owner and for
  folders with their own permissions. (Up to 1.1.100 owners of a library and
  people on the list of such a folder kept their access: to take it away, add
  them to the site again and remove them once more.) A site and a library
  always keep an owner: the last one can't leave, and a library that would
  have none left goes to the site's owners. When the account of a site's only
  owner is deleted, the site goes to its next member, an owner or editor
  before a viewer. A library can still have extra members of its own, and one
  that shall stay with a person is taken out of the site first. An account can
  create at most 500 sites.
- **Libraries**: owners create a new library in the site or add a library they
  own that belongs to no other site, at most 200 in one site. A library opened
  from a site has a link back to it. Deleting a site removes its lists but
  keeps its libraries.
- **Lists** are tables: every item has a title, owners add columns of the
  types text, long text, number, date, choice (with fixed values), person and
  yes/no, which can be required. Editors add, change and delete items; viewers
  read them. The list view sorts by any column, searches all values and shows
  who changed an item when. At most 30 columns, 5000 items per list and 100
  lists per site, 100 KB of text per item and 20 MB per list.
- **Form**: in the list settings the columns can be moved up and down (that is
  their order in the list and in the item form), and under *Form* each column
  can start a section with a heading, show a help text below the field, give
  new items a default value, and appear only when a choice or yes/no column
  has a certain value. A required field only counts while it is shown.
- **Views and export**: above a list, *Filter* keeps the items with one value
  in a column, *Group by* collects them under headings by a column (choice,
  person, yes/no, text or date; groups fold away with a click) and *Columns*
  picks the columns shown. *Save view…* keeps sorting, search, filter, grouping
  and columns under a name; views are personal, and owners can show a view to
  everyone on the site and make it the one the list opens with (👥 and ★ in the
  view menu). *Export (CSV)* downloads the items shown, with the columns shown
  (UTF-8, semicolons in German, commas otherwise; cells that start like a
  formula get a leading apostrophe). At most 50 views per list and person.
- **Files**: editors attach files to an item (the *Files* tab of the item, or
  drop them there); everyone on the site can open them. Pictures and PDFs open
  in the browser in a sandbox, everything else downloads. Adding and removing
  a file is recorded in the item's history, and the list shows 📎 with the
  number of files. Files are kept under the cloud files directory in
  `site-files/<site>/` and removed with their item, list or site. At most 25 MB
  per file, 20 files per item and 2 GB per site.
- **Comments and history**: every member, viewers included, can comment on an
  item; when someone comments, the others who commented on that item before
  get a notice that opens the item. Authors delete their own comments, owners
  any. The *History* tab lists each change with who made it, when, and every
  changed field with its old and new value (of a long text the beginning);
  saving an item without a change adds nothing. The list shows the number of
  comments next to an item's title. At most 500 comments of 4000 characters
  per item; the newest 200 changes are kept, plus the entry that records when
  the item was created.
- **Calendar**: a site has a calendar of events (title, place, start and end
  or whole days, description). An event can repeat daily, on
  weekdays, weekly, monthly or yearly, until a date (marked ↻). Opening an
  occurrence asks whether to change only it or the whole series: a single
  occurrence can get another time, title, place or notes, or be cancelled,
  and the change can be taken back; changing the series' time or pattern
  drops such single changes. The subscription link gives calendar apps the
  series with its rule and its changed and cancelled occurrences. The next
  five events of the coming two months show under *Events* on the site's
  home. Every member's calendar lists their sites under *Sites* in the side
  bar and shows the events in the site's colour; unticking a site hides it
  (remembered in the browser). Editors and owners add, change and delete
  events, there or in the calendar; viewers read them. At most 5000 events
  per site, each at most a year long.
  *Invite by mail* sends an event to people inside or outside the
  organization as an ordinary meeting invitation (iTIP), from the editor who
  saves it, who becomes the organizer. Their answers (from Outlook, phones or
  the web app) are recorded on the site event and listed in its window,
  whichever site member's mailbox they reach; an answer counts for whoever
  sent it. Changing the event sends the
  update to everyone (a new time asks for answers again), a changed or
  cancelled single occurrence sends the series again, removing someone sends
  them a cancellation, and deleting the event cancels it for all. Sending
  needs a mailbox. At most 200 people per event. People inside the
  organization find the invitation in their own calendar as well, beside the
  site's calendar.
  Members using Outlook (EWS) or a phone with Exchange (ActiveSync) also find
  the site calendar as a calendar folder of their mailbox, editable for
  editors (see [admin.md](admin.md)).
  *Subscribe* gives each member a personal link (`webcal://…/site/feed/<token>.ics`)
  to add the site calendar to a phone (iPhone: subscribed calendar; Android: an
  app such as ICSx⁵), Outlook or Thunderbird. It shows the events from a year
  back to three years ahead, read-only, with all-day events in the server's time
  zone. The link stops working when the person leaves the site or their account
  is turned off; *New link* replaces it.
  To edit site events from a phone or desktop calendar app, the same panel
  shows CalDAV details: server `https://<host>/caldav/` (found from the host
  name through `/.well-known/caldav`), the account's address and its
  password or an app password. Every site the person belongs to is one
  calendar (`/caldav/sites/<site>/`); each event is one calendar object, a
  series with its rule and single changes. Editors and owners add, change
  and delete events (with `If-Match`/`If-None-Match`), viewers only read.
  Changes go through the same code as the web app: invited people get
  updates, a series whose time or rule changes loses its single changes,
  and single changes the app sends are taken over. Events a client creates
  keep the address and UID it gave them. Invitations themselves are managed
  in the web app; attendees sent by a calendar app are ignored. Supported:
  `PROPFIND` (depth 0 and 1; principal, calendar home, `getctag`,
  `getetag`, privileges, colour), `REPORT` `calendar-multiget` and
  `calendar-query` (time ranges; series are always listed), `GET`, `PUT`,
  `DELETE`. Shared and room accounts can't sign in; accounts without a
  mailbox can.
- **Pages and news** are written in Markdown with a live preview; pictures
  can be pasted, dropped or picked like in notes. A page marked as news shows
  as a card with a short plain-text excerpt in the *News* section of the
  site's home (the six newest); other pages are listed under *Pages*. Each page
  has its own address (`/sites/page/<id>`) and shows who wrote and last
  changed it. Editors and owners write and delete pages; viewers read them. At
  most 500 pages per site and 200 KiB of text per page.
- **Sections and web parts**: *Sections & web parts* in the page editor turns
  a page into sections of one, two or three columns (or a wide left or right
  column), optionally highlighted with a tinted background. Each column holds
  web parts:
  - *Text*: Markdown with pictures;
  - *News*: the site's newest news cards;
  - *Events*: the next events of the coming two months;
  - *List*: a list of the site in one of its views (its default view, all
    items or a saved view), with up to four columns and *Show all*;
  - *Files*: the newest files of a library of the site, or of a folder in it,
    opened like in the library;
  - *Document or file*: a collaborative document of one of the site's
    libraries, shown as formatted text with *Open* for the editor; a PDF
    shown in the browser's viewer at a chosen height (200–2000 px) with
    *Open* and *Download*; or an Office file (docx, odt, rtf, xlsx, ods,
    pptx, odp) shown as the server's preview picture of its first page,
    sheet or slide, with *Download*;
  - *Picture gallery*: the newest pictures of a library of the site (or a
    folder in it), opened in the viewer;
  - *People*: cards with picture, name, title and department of chosen
    people, or of the site's members;
  - *Notebook*: the pages of one of the site's notebooks, opened in the
    editor;
  - *Quick links*: links to web pages, mail addresses or pages of this server.

  Every web part can have a heading and, where it lists things, a maximum
  number (1–50). Sections and web parts are moved with ↑/↓; *Preview* shows
  the page as readers will see it. What a web part shows follows the reader's
  own access: a library or folder they can't open shows as not available.
  *Plain page* turns the page back into Markdown, keeping only its text.
  A new page or news item starts from a template: a blank Markdown page, a
  team home (welcome, news, events, links, people, files, notebook), a project
  page (goal, task list, events, files, team), a knowledge page (text with
  links and a notebook) or a picture page; templates use the site's first
  list, library and notebook and leave out what the site doesn't have. At
  most 20 sections and 10 web parts per column; news excerpts and search use
  the text parts.

**Site templates** — *New site* can start from a template instead of an
empty site: *Team* (library *Documents*, list *Tasks* with status, owner and
due date, notebook *Team notes*), *Project* (library *Project documents*,
lists *Milestones* and *Risks*, notebook *Project notes*) or *Event* (library
*Material*, lists *Registrations* and *Tasks*). Each also gets a first page
laid out with web parts for these (welcome or goal text, news, events,
people, files, notebook, the lists; the event page shows the material's
pictures). Names follow the language of the web app (German or English);
everything can be renamed and changed afterwards.

Site owners can also keep their own site as a template (*Site settings →
Save as template*). A saved template holds the libraries with their
top-level folders, the lists with their columns and shared views, the
notebooks (optionally with the text of their pages) and the pages with
their layouts; files, list items, news, events and members stay behind.
Saved templates are offered to everyone next to the built-in ones; a new
site gets its own copies, and web parts point at the copies (a list part
keeps its view, a files part starts at the library's top; embedded documents
are left out, as files don't come along). Only the person
who saved a template or an admin can delete it; sites made from it are not
affected. A server keeps at most 200 saved templates of up to 2 MB each, 50 of
them from one person. Folders with their own permissions are left out, since
everybody on the server can read a template.

Endpoints under `/mail/api`: `GET /sites`, `GET /site?id=`, `POST /site`
(`{ id?, name, description }`), `POST /site/from-template` (`{ template:
"team" | "project" | "event" | "saved:<id>", name, description, lang }`),
`GET /site/templates` (saved templates with counts and `canDelete`), `POST
/site/save-template` (`{ site, name, description, notebookPages }`), `POST
/site/template/delete` (`{ id }`), `POST /site/delete`, `POST /site/member`
(`{ site, email, role }`), `POST /site/member/delete` (`{ site, user }`),
`POST /site/library` (`{ site, name }` for a new library or `{ site, drive }`
for an existing one), `POST /site/library/remove`, `POST /site/list` (`{ site,
id?, name, columns: [{ id?, name, kind, choices, required, section, help,
default, showIf }] }` — `showIf` as `<column id>:<value>`), `POST
/site/list/delete`, `GET /site/list?id=` (list and items), `POST
/site/list/item` (`{ list, id?, title, values: { <column id>: value } }`),
`POST /site/list/item/delete`, `POST /site/list/file?item=&name=` (the file
as request body), `GET /site/list/file/<id>`, `POST /site/list/file/delete`, `POST /site/list/view` (`{ list, id?, name,
shared, isDefault, spec: { sort, descending, q, filter, columns, group } }`),
`POST /site/list/view/delete`, `GET /site/list/item?id=` (comments and
history), `POST /site/list/item/comment` (`{ item, body }`), `POST
/site/list/item/comment/delete`, `GET /site/events?site=&from=&to=` (at
most 62 days), `POST /site/event` (`{ site, id?, title, location, notes,
start, end, allDay, recurrence?, attendees?: [{ email }] }` — `recurrence` as
for calendar events; the event comes back with `attendees` (with `status`) and
`organizer`), `POST /site/event/delete`, `GET /site/event?id=` (as saved), `POST
/site/event/occurrence` (`{ id, occurrence, delete?, reset?, title?, location?,
notes?, start?, end? }`), `POST /site/feed` (`{ site, renew? }` → `path`),
`GET /site/feed/<token>.ics` (no sign-in), `GET /site/page?id=`, `POST /site/page`
(`{ site, id?, title, body, news, layout? }` — `layout` as `{ sections: [{
kind, emphasis, columns: [[{ kind, title, text, list, view, drive, folder,
limit, links: [{ title, url }] }]] }] }`, section kinds `one`, `two`, `three`,
`left`, `right`; web part kinds `text`, `news`, `events`, `list`, `files`,
`gallery`, `people` (with `people`: addresses), `notebook` (with `notebook`),
`document` (with `drive`, `item` and for PDFs `height`), `links`; `view` 0 for the list's default view and -1 for all items), `POST
/site/page/delete`, `GET /site/documents?site=` (the documents, PDFs and Office files in
the site's libraries the caller can see, with their folder `path`), `GET
/site/document?site=&item=` (one of them; a document comes with its
`content`).

**Saved views** — in a library, *Save view…* keeps the current sorting (up or
down), filter, list or tile view and the columns shown under a name. Views are
personal; the library's owners can also show a view to everyone in the library
and make one the default the library opens with (marked 👥 and ★ in the view
list). People change and delete their own views, owners the shared ones.
Endpoints: `GET /mail/api/cloud/views?drive=` (`views`, `canShare`), `POST
/mail/api/cloud/view` (`{ id?, drive, name, shared, isDefault, spec: { sort,
descending, filter, grid, columns } }`), `POST /mail/api/cloud/view/delete`
(`{ id }`).

Collaborative documents live **only** inside the cloud: they are created as items
in a drive and opened from Files, with no separate documents section.

The cloud is split into two apps with their own URLs: **Files** (`/files`, the
personal drive) and **Sites** (`/sites`, the shared libraries; before 1.0.112
its address was `/sharepoint`, which still works). Each library has its own
link (`/sites/<id>`) — the **Copy link** button copies it — so a library can be
shared or bookmarked.

![Sites](screenshots/sites.png)

## Nextcloud clients

Each user's personal drive, and the libraries they belong to (in an `Ondura Sites`
folder), are reachable by the official Nextcloud mobile and desktop clients
(WebDAV, Login Flow, chunked uploads) — that is how photo auto-upload and desktop
sync work. The apps also show previews, favorites, the recycle bin and earlier
versions from here, and search. See `nextcloud.md`.
