//! New PDF files: an empty page to start from, a page per picture, or
//! several PDFs and pictures put together into one file.
//!
//! Pictures (JPEG as they are, PNG decoded and compressed again, with their
//! transparency as a soft mask) each get an A4 page turned to fit them,
//! scaled to fit inside a margin and centred. Putting files together goes
//! through the editor's own page copying (`write_with`), so pages of other
//! PDFs come with what they use and without their forms.

use anyhow::{Result, bail};

/// A4 in PDF points.
pub const A4: (f64, f64) = (595.28, 841.89);
const MARGIN: f64 = 28.35;

/// zlib data (for `/FlateDecode`): header, DEFLATE, Adler-32.
fn zlib(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    out.extend(crate::zipread::deflate(data));
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + x as u32) % 65_521;
        b = (b + a) % 65_521;
    }
    out.extend(((b << 16) | a).to_be_bytes());
    out
}

/// A finished file from its objects (numbered from 1; the first is the catalog).
pub(super) fn assemble(objects: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
    let mut offsets = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend(o);
        out.extend(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for o in offsets {
        out.extend(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
    out
}

fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut o = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    o.extend(data);
    o.extend(b"\nendstream");
    o
}

/// A PDF with one empty page of `w` × `h` points.
pub fn blank(w: f64, h: f64) -> Vec<u8> {
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w:.2} {h:.2}] /Resources << >> /Contents 4 0 R >>").into_bytes(),
        stream("", b""),
    ])
}

/// A picture as an image XObject: (width, height, dictionary, data, soft mask).
struct Picture {
    w: u32,
    h: u32,
    dict: String,
    data: Vec<u8>,
    mask: Option<Vec<u8>>,
}

fn jpeg(data: &[u8]) -> Result<Picture> {
    // The size and colour components from the first start-of-frame marker.
    let mut i = 2;
    while i + 9 < data.len() {
        if data[i] != 0xff {
            bail!("broken JPEG");
        }
        let m = data[i + 1];
        let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        if matches!(m, 0xc0..=0xcf) && !matches!(m, 0xc4 | 0xc8 | 0xcc) {
            let h = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
            let w = u16::from_be_bytes([data[i + 7], data[i + 8]]) as u32;
            let space = match data[i + 9] {
                1 => "/DeviceGray",
                4 => "/DeviceCMYK /Decode [1 0 1 0 1 0 1 0]",
                _ => "/DeviceRGB",
            };
            if w == 0 || h == 0 {
                bail!("empty JPEG");
            }
            return Ok(Picture { w, h, dict: format!("/ColorSpace {space} /BitsPerComponent 8 /Filter /DCTDecode"), data: data.to_vec(), mask: None });
        }
        i += 2 + len;
    }
    bail!("no picture size in the JPEG")
}

fn png(data: &[u8]) -> Result<Picture> {
    let (mut w, mut h, mut depth, mut kind) = (0u32, 0u32, 0u8, 0u8);
    let (mut idat, mut palette, mut trns) = (Vec::new(), Vec::new(), Vec::new());
    let mut i = 8;
    while i + 8 <= data.len() {
        let len = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        let t = &data[i + 4..i + 8];
        let body = data.get(i + 8..i + 8 + len).ok_or_else(|| anyhow::anyhow!("broken PNG"))?;
        match t {
            b"IHDR" if len >= 13 => {
                w = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                h = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                depth = body[8];
                kind = body[9];
                if body[12] != 0 {
                    bail!("interlaced PNG pictures can't be put in yet");
                }
            }
            b"PLTE" => palette = body.to_vec(),
            b"tRNS" => trns = body.to_vec(),
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        i += 12 + len;
    }
    // Unpacked it is held whole, twice: 50 megapixels is a large photo,
    // 144 would be more than a gigabyte for one request.
    if w == 0 || h == 0 || w > 12_000 || h > 12_000 || u64::from(w) * u64::from(h) > 50_000_000 {
        bail!("the PNG picture has no usable size");
    }
    if depth != 8 {
        bail!("only PNG pictures with 8 bits per channel can be put in");
    }
    let channels = match kind {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        _ => bail!("unknown PNG colour type"),
    };
    let stride = w as usize * channels;
    let raw = crate::zipread::inflate(idat.get(2..).unwrap_or_default(), (stride + 1) * h as usize + 16)?;
    if raw.len() < (stride + 1) * h as usize {
        bail!("the PNG picture is cut short");
    }
    // Undo the row filters.
    let mut px = vec![0u8; stride * h as usize];
    for y in 0..h as usize {
        let f = raw[y * (stride + 1)];
        let src = &raw[y * (stride + 1) + 1..(y + 1) * (stride + 1)];
        for x in 0..stride {
            let a = if x >= channels { px[y * stride + x - channels] } else { 0 } as i32;
            let b = if y > 0 { px[(y - 1) * stride + x] } else { 0 } as i32;
            let c = if x >= channels && y > 0 { px[(y - 1) * stride + x - channels] } else { 0 } as i32;
            let pred = match f {
                0 => 0,
                1 => a,
                2 => b,
                3 => (a + b) / 2,
                4 => {
                    let p = a + b - c;
                    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                    if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c }
                }
                _ => bail!("broken PNG row filter"),
            };
            px[y * stride + x] = (src[x] as i32 + pred) as u8;
        }
    }
    let n = (w * h) as usize;
    let (colour, alpha): (Vec<u8>, Option<Vec<u8>>) = match kind {
        0 => (px, None),
        2 => (px, None),
        4 => (px.chunks(2).map(|p| p[0]).collect(), Some(px.chunks(2).map(|p| p[1]).collect())),
        6 => (px.chunks(4).flat_map(|p| [p[0], p[1], p[2]]).collect(), Some(px.chunks(4).map(|p| p[3]).collect())),
        _ => {
            // Palette: to RGB, with the palette's transparency as a mask.
            let mut rgb = Vec::with_capacity(n * 3);
            let mut a = Vec::with_capacity(n);
            for &ix in &px {
                let k = ix as usize * 3;
                rgb.extend_from_slice(palette.get(k..k + 3).unwrap_or(&[0, 0, 0]));
                a.push(trns.get(ix as usize).copied().unwrap_or(255));
            }
            let mask = a.iter().any(|v| *v != 255).then_some(a);
            return Ok(Picture { w, h, dict: "/ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode".into(), data: zlib(&rgb), mask: mask.map(|m| zlib(&m)) });
        }
    };
    let space = if kind == 0 || kind == 4 { "/DeviceGray" } else { "/DeviceRGB" };
    let mask = alpha.filter(|a| a.iter().any(|v| *v != 255)).map(|a| zlib(&a));
    Ok(Picture { w, h, dict: format!("/ColorSpace {space} /BitsPerComponent 8 /Filter /FlateDecode"), data: zlib(&colour), mask })
}

/// Whether the bytes are a picture this module can put on a page.
pub fn is_picture(data: &[u8]) -> bool {
    data.starts_with(&[0xff, 0xd8]) || data.starts_with(b"\x89PNG\r\n\x1a\n")
}

/// A PDF with the picture on one A4 page (portrait or landscape, whichever
/// fits it better), fitted inside the margin and centred.
pub fn from_picture(data: &[u8]) -> Result<Vec<u8>> {
    let p = if data.starts_with(&[0xff, 0xd8]) {
        jpeg(data)?
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        png(data)?
    } else {
        bail!("only JPEG and PNG pictures can be made into PDF pages");
    };
    let (pw, ph) = if p.w > p.h { (A4.1, A4.0) } else { A4 };
    let scale = ((pw - 2.0 * MARGIN) / p.w as f64).min((ph - 2.0 * MARGIN) / p.h as f64);
    let (iw, ih) = (p.w as f64 * scale, p.h as f64 * scale);
    let (x, y) = ((pw - iw) / 2.0, (ph - ih) / 2.0);
    let content = format!("q {iw:.2} 0 0 {ih:.2} {x:.2} {y:.2} cm /Im1 Do Q");
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {pw:.2} {ph:.2}] /Resources << /XObject << /Im1 5 0 R >> >> /Contents 4 0 R >>").into_bytes(),
        stream("", content.as_bytes()),
    ];
    let smask = if p.mask.is_some() { " /SMask 6 0 R" } else { "" };
    objects.push(stream(&format!("/Type /XObject /Subtype /Image /Width {} /Height {} {}{smask}", p.w, p.h, p.dict), &p.data));
    if let Some(m) = &p.mask {
        objects.push(stream(&format!("/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode", p.w, p.h), m));
    }
    Ok(assemble(&objects))
}

/// One PDF from several PDFs and pictures, in the order given (name,
/// bytes); every page of every PDF, a page per picture.
pub fn combine(parts: &[(String, Vec<u8>)]) -> Result<Vec<u8>> {
    if parts.is_empty() {
        bail!("Nothing to put together.");
    }
    let mut sources: Vec<(String, Vec<u8>)> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for (k, (name, data)) in parts.iter().enumerate() {
        let pdf = if data.starts_with(b"%PDF") {
            data.clone()
        } else if is_picture(data) {
            from_picture(data).map_err(|e| anyhow::anyhow!("{name}: {e}"))?
        } else {
            bail!("{name} is neither a PDF nor a JPEG or PNG picture.");
        };
        let src = format!("part{k}.pdf");
        for (i, (b, r)) in super::page_boxes(&pdf).map_err(|e| anyhow::anyhow!("{name}: {e}"))?.into_iter().enumerate() {
            lines.push(format!("P {}", serde_json::json!({ "o": 100_000 + lines.len(), "r": r, "b": b, "s": src, "i": i })));
        }
        sources.push((src, pdf));
    }
    if lines.is_empty() {
        bail!("The files have no pages.");
    }
    if lines.len() > 2000 {
        bail!("That would be more than 2000 pages.");
    }
    let base = blank(A4.0, A4.1);
    let text = lines.join("\n") + "\n";
    let get = |n: &str| sources.iter().find(|(s, _)| s == n).map(|(_, b)| b.clone());
    super::write_with(&base, &text, &get)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_rgba(w: u32, h: u32) -> Vec<u8> {
        let mut plain = Vec::new();
        for y in 0..h {
            plain.push(0);
            for x in 0..w {
                plain.extend([200, (x * 10) as u8, 30 + y as u8, if x == 0 { 0 } else { 255 }]);
            }
        }
        let chunk = |t: &[u8], d: &[u8]| {
            let mut c = (d.len() as u32).to_be_bytes().to_vec();
            c.extend(t);
            c.extend(d);
            c.extend(crate::collab::markdown::crc32(&[t, d].concat()).to_be_bytes());
            c
        };
        let mut ihdr = w.to_be_bytes().to_vec();
        ihdr.extend(h.to_be_bytes());
        ihdr.extend([8, 6, 0, 0, 0]);
        [b"\x89PNG\r\n\x1a\n".to_vec(), chunk(b"IHDR", &ihdr), chunk(b"IDAT", &zlib(&plain)), chunk(b"IEND", b"")].concat()
    }

    #[test]
    fn pictures_and_files_become_one_pdf() {
        let blank_pdf = blank(A4.0, A4.1);
        assert_eq!(super::super::page_boxes(&blank_pdf).unwrap().len(), 1);
        let p = png_rgba(30, 10);
        let pic = from_picture(&p).unwrap();
        let boxes = super::super::page_boxes(&pic).unwrap();
        // Wider than high: landscape.
        assert!(boxes[0].0[2] > boxes[0].0[3], "{boxes:?}");
        let text = String::from_utf8_lossy(&pic);
        assert!(text.contains("/SMask") && text.contains("/Width 30"));
        // A tiny JPEG header is enough to place it.
        let jpg = [&[0xff, 0xd8, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0x20, 0x00, 0x10, 0x03][..], &[0u8; 20]].concat();
        let one = combine(&[("a.png".into(), p.clone()), ("b.pdf".into(), blank_pdf.clone()), ("c.jpg".into(), jpg)]).unwrap();
        let pages = super::super::page_boxes(&one).unwrap();
        assert_eq!(pages.len(), 3);
        assert!(pages[2].0[3] > pages[2].0[2], "a tall picture gets a portrait page");
        assert!(combine(&[("x.txt".into(), b"hello".to_vec())]).is_err());
        if std::process::Command::new("qpdf").arg("--version").output().is_ok() {
            let path = std::env::temp_dir().join("ondura-combined.pdf");
            // (The JPEG above is only a header; check a file of real pictures.)
            let clean = combine(&[("a.png".into(), p.clone()), ("b.pdf".into(), blank_pdf.clone())]).unwrap();
            std::fs::write(&path, &clean).unwrap();
            let out = std::process::Command::new("qpdf").arg("--check").arg(&path).output().unwrap();
            assert!(out.status.success() && !String::from_utf8_lossy(&out.stderr).contains("WARNING"), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        }
    }
}
