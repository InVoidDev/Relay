//! Decoding files into text and back without losing information.

use encoding_rs::Encoding;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Eol {
    #[default]
    Lf,
    CrLf,
}

impl Eol {
    pub fn other(self) -> Self { match self { Eol::Lf => Eol::CrLf, Eol::CrLf => Eol::Lf } }
    pub fn label(self) -> &'static str {
        match self {
            Eol::Lf => "LF",
            Eol::CrLf => "CRLF",
        }
    }
}

/// How a document is represented on disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Format {
    /// A WHATWG encoding label.
    pub encoding: String,
    pub bom: bool,
    pub eol: Eol,
}

impl Default for Format {
    fn default() -> Self {
        Self { encoding: "UTF-8".into(), bom: false, eol: if cfg!(windows) { Eol::CrLf } else { Eol::Lf } }
    }
}

impl Format {
    pub fn unix() -> Self {
        Self { encoding: "UTF-8".into(), bom: false, eol: Eol::Lf }
    }
    pub fn label(&self) -> String {
        if self.bom { format!("{} BOM", self.encoding) } else { self.encoding.clone() }
    }
}

pub const ENCODINGS: &[&str] = &[
    "UTF-8", "UTF-16LE", "UTF-16BE", "windows-1252", "ISO-8859-2", "ISO-8859-15", "windows-1250",
    "windows-1251", "KOI8-R", "macintosh", "Shift_JIS", "EUC-JP", "GBK", "gb18030", "Big5", "EUC-KR",
];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TextError {
    #[error("this looks like a binary file")]
    Binary,
    #[error("the file is not valid {0}")]
    Invalid(String),
    #[error("some characters cannot be written as {0}; choose another encoding")]
    Unencodable(String),
    #[error("unknown encoding {0}")]
    Unknown(String),
}

/// Decodes `bytes`. Text always uses `\n` in memory.
///
/// Decoding is strict: a file that would not survive a round trip is refused
/// rather than opened with replacement characters that a save would persist.
pub fn decode(bytes: &[u8], forced: Option<&str>) -> Result<(String, Format), TextError> {
    let bom = Encoding::for_bom(bytes);
    let (enc, bom_len) = match (forced, bom) {
        (Some(l), b) => {
            let e = Encoding::for_label(l.as_bytes()).ok_or_else(|| TextError::Unknown(l.into()))?;
            (e, b.filter(|(x, _)| *x == e).map_or(0, |(_, n)| n))
        }
        (None, Some((e, n))) => (e, n),
        (None, None) => {
            if bytes[..bytes.len().min(8192)].contains(&0) {
                return Err(TextError::Binary);
            }
            if std::str::from_utf8(bytes).is_ok() {
                (encoding_rs::UTF_8, 0)
            } else {
                (encoding_rs::WINDOWS_1252, 0)
            }
        }
    };
    let text = enc
        .decode_without_bom_handling_and_without_replacement(&bytes[bom_len..])
        .ok_or_else(|| TextError::Invalid(enc.name().into()))?;
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count();
    // Mixed files keep their stray carriage returns as visible characters.
    let eol = if crlf > 0 && crlf == lf { Eol::CrLf } else { Eol::Lf };
    let text = if eol == Eol::CrLf { text.replace("\r\n", "\n") } else { text.into_owned() };
    Ok((text, Format { encoding: enc.name().into(), bom: bom_len > 0, eol }))
}

/// Like `decode`, but without a copy for the usual case.
pub fn decode_owned(bytes: Vec<u8>, forced: Option<&str>) -> Result<(String, Format), TextError> {
    let utf8 = forced.is_none_or(|l| Encoding::for_label(l.as_bytes()) == Some(encoding_rs::UTF_8));
    if !utf8 || Encoding::for_bom(&bytes).is_some() || bytes[..bytes.len().min(8192)].contains(&0) || bytes.contains(&b'\r') { return decode(&bytes, forced); }
    match String::from_utf8(bytes) {
        Ok(t) => Ok((t, Format::unix())),
        Err(e) => decode(e.as_bytes(), forced),
    }
}

/// Encodes a rope piece by piece, without having all of it as one string.
pub fn encode_rope(text: &ropey::Rope, f: &Format) -> Result<Vec<u8>, TextError> {
    let enc = Encoding::for_label(f.encoding.as_bytes()).ok_or_else(|| TextError::Unknown(f.encoding.clone()))?;
    if enc != encoding_rs::UTF_8 { return encode(&text.to_string(), f); }
    let extra = if f.eol == Eol::CrLf { text.len_lines() } else { 0 };
    let mut out = Vec::with_capacity(text.len_bytes() + extra + 3);
    if f.bom { out.extend([0xEF, 0xBB, 0xBF]); }
    for c in text.chunks() {
        if f.eol == Eol::Lf { out.extend_from_slice(c.as_bytes()); continue; }
        for (i, line) in c.split('\n').enumerate() {
            if i > 0 { out.extend_from_slice(b"\r\n"); }
            out.extend_from_slice(line.as_bytes());
        }
    }
    Ok(out)
}

/// Ropes as plain strings in JSON, written without building the string first.
pub mod rope {
    use ropey::Rope;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(r: &Rope, s: S) -> Result<S::Ok, S::Error> { s.collect_str(r) }
    pub fn deserialize<'d, D: Deserializer<'d>>(d: D) -> Result<Rope, D::Error> { Ok(Rope::from(String::deserialize(d)?)) }
    pub mod option {
        use super::*;
        struct Text<'a>(&'a Rope);
        impl serde::Serialize for Text<'_> { fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> { s.collect_str(self.0) } }
        pub fn serialize<S: Serializer>(r: &Option<Rope>, s: S) -> Result<S::Ok, S::Error> { match r { Some(r) => s.serialize_some(&Text(r)), None => s.serialize_none() } }
        pub fn deserialize<'d, D: Deserializer<'d>>(d: D) -> Result<Option<Rope>, D::Error> { Ok(Option::<String>::deserialize(d)?.map(Rope::from)) }
    }
}

pub fn encode(text: &str, f: &Format) -> Result<Vec<u8>, TextError> {
    let enc = Encoding::for_label(f.encoding.as_bytes()).ok_or_else(|| TextError::Unknown(f.encoding.clone()))?;
    let converted;
    let text = if f.eol == Eol::CrLf {
        converted = text.replace('\n', "\r\n");
        &converted
    } else {
        text
    };
    let mut out = Vec::with_capacity(text.len() + 3);
    // encoding_rs only decodes UTF-16, as the web platform requires.
    if enc == encoding_rs::UTF_16LE || enc == encoding_rs::UTF_16BE {
        let le = enc == encoding_rs::UTF_16LE;
        let units = f.bom.then_some(0xFEFF).into_iter().chain(text.encode_utf16());
        for u in units {
            out.extend(if le { u.to_le_bytes() } else { u.to_be_bytes() });
        }
        return Ok(out);
    }
    if f.bom && enc == encoding_rs::UTF_8 {
        out.extend([0xEF, 0xBB, 0xBF]);
    }
    let (bytes, _, lossy) = enc.encode(text);
    if lossy {
        return Err(TextError::Unencodable(f.encoding.clone()));
    }
    out.extend_from_slice(&bytes);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ropes_encode_like_strings() {
        let text = "a\nb\r\né\n\n".repeat(3000) + "end";
        let r = ropey::Rope::from_str(&text);
        for encoding in ["UTF-8", "UTF-16LE", "windows-1252"] {
            for bom in [false, true] {
                for eol in [Eol::Lf, Eol::CrLf] {
                    let f = Format { encoding: encoding.into(), bom, eol };
                    assert_eq!(encode_rope(&r, &f), encode(&text, &f), "{f:?}");
                }
            }
        }
        for b in [&b"plain\n"[..], b"\xef\xbb\xbfbom", b"a\r\nb\r\n", b"caf\xe9", b"\0binary", b"mixed\r\n\n"] {
            for forced in [None, Some("UTF-8"), Some("windows-1252")] { assert_eq!(decode_owned(b.to_vec(), forced), decode(b, forced)); }
        }
    }

    #[test]
    fn round_trips() {
        for bytes in [
            b"a\nb\n".to_vec(),
            b"a\r\nb\r\n".to_vec(),
            b"mixed\r\nx\n".to_vec(),
            b"caf\xe9\n".to_vec(),
            vec![0xEF, 0xBB, 0xBF, b'x'],
            vec![0xFF, 0xFE, b'x', 0, b'\r', 0, b'\n', 0],
            vec![0xFE, 0xFF, 0, b'x'],
            Vec::new(),
        ] {
            let (t, f) = decode(&bytes, None).unwrap();
            assert_eq!(encode(&t, &f).unwrap(), bytes, "{f:?}");
        }
    }

    #[test]
    fn refuses_loss() {
        assert_eq!(decode(b"\x7fELF\0\0", None), Err(TextError::Binary));
        assert!(matches!(decode(b"\xff\xfe\xfd", Some("UTF-8")), Err(TextError::Invalid(_))));
        let f = Format { encoding: "windows-1252".into(), bom: false, eol: Eol::Lf };
        assert!(matches!(encode("日本", &f), Err(TextError::Unencodable(_))));
    }
}
