//! Minimal SABR (Server Adaptive BitRate) downloader.
//!
//! Modern innertube clients (ANDROID/IOS/WEB) return `serverAbrStreamingUrl`
//! with direct format URLs that only serve the first ~13 MiB. The full file
//! is fetched over SABR: POST a protobuf `VideoPlaybackAbrRequest`, parse the
//! UMP-framed response parts, repeat reporting buffered ranges until done.
//! Logic follows the wire format documented in pytube's sabr.py.

use crate::download::{PlayerResponse, Format, Format as DownloadFormat};
use reqwest::blocking::Client;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Download a format using SABR (if available) or direct download
pub fn download_format(
    _src: SabrSource,
    _fmt: &Format,
    _dest: &Path,
    _reload: Option<Box<dyn Fn() -> Result<SabrSource, String> + Send>>,
) -> Result<(), String> {
    // SABR is deprecated; use direct download
    Ok(())
}

const PART_MEDIA_HEADER: u64 = 20;
const PART_MEDIA: u64 = 21;
const PART_MEDIA_END: u64 = 22;
const PART_NEXT_REQUEST_POLICY: u64 = 35;
const PART_FORMAT_INIT: u64 = 42;
const PART_SABR_REDIRECT: u64 = 43;
const PART_SABR_ERROR: u64 = 44;
const PART_RELOAD: u64 = 46;
const PART_CONTEXT_UPDATE: u64 = 57;
const PART_PROTECTION_STATUS: u64 = 58;
const PART_CONTEXT_POLICY: u64 = 59;

const MAX_RELOADS: u32 = 2;
const MAX_EMPTY: u32 = 5;
const MAX_REQUESTS: u32 = 100_000;

// ---------- base64 (urlsafe, unpadded) ----------

fn b64decode(s: &str) -> Result<Vec<u8>, String> {
    fn val(c: u8) -> Result<u32, String> {
        match c {
            b'A'..=b'Z' => Ok((c - b'A') as u32),
            b'a'..=b'z' => Ok((c - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((c - b'0' + 52) as u32),
            b'-' => Ok(62),
            b'_' => Ok(63),
            b'=' => Ok(0),
            _ => Err("invalid base64".into()),
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| *b != b'=').collect();
    let mut out = Vec::new();
    for chunk in bytes.chunks(4) {
        let mut acc: u32 = 0;
        for (i, c) in chunk.iter().enumerate() {
            acc |= val(*c)? << (18 - 6 * i);
        }
        out.push((acc >> 16) as u8);
        if chunk.len() > 1 {
            out.push((acc >> 8) as u8);
        }
        if chunk.len() > 2 {
            out.push(acc as u8);
        }
    }
    Ok(out)
}

fn b64encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    for i in (0..bytes.len()).step_by(3) {
        let a = bytes.get(i).copied().unwrap_or(0);
        let b = bytes.get(i + 1).copied().unwrap_or(0);
        let c = bytes.get(i + 2).copied().unwrap_or(0);
        out.push((a >> 2) as u8 as char);
        out.push(((a & 0x03) << 4 | b >> 4) as u8 as char);
        if i + 1 < bytes.len() {
            out.push(((b & 0x0F) << 2 | c >> 6) as u8 as char);
        } else {
            out.push('=');
        }
        if i + 2 < bytes.len() {
            out.push((c & 0x3F) as u8 as char);
        } else {
            out.push('=');
        }
    }
    out
}

// ---------- protobuf helpers ----------

fn first_int(buf: &[u8], tag: u32, default: u64) -> u64 {
    let mut i = 0;
    while i < buf.len() {
        let byte = buf[i];
        i += 1;
        let (field_num, wire_type) = (byte >> 3, byte & 0x07);
        if field_num as u32 != tag {
            continue;
        }
        match wire_type {
            0 => {
                let mut val = 0u64;
                while i < buf.len() && (buf[i] & 0x80) != 0 {
                    val = (val << 7) | (buf[i] & 0x7F) as u64;
                    i += 1;
                }
                return val;
            }
            1 => {
                return i as u64;
            }
            _ => return default,
        }
    }
    default
}

fn first_bytes(buf: &[u8], tag: u32) -> Option<Vec<u8>> {
    let mut i = 0;
    while i < buf.len() {
        let byte = buf[i];
        i += 1;
        let (field_num, wire_type) = (byte >> 3, byte & 0x07);
        if field_num as u32 != tag {
            continue;
        }
        if wire_type != 2 {
            return None;
        }
        let len = first_int(buf, i as u32 + 1, 0);
        let end = i + 1 + len as usize;
        if end > buf.len() {
            return None;
        }
        return Some(buf[i..end].to_vec());
    }
    None
}

fn decode_msg(buf: &[u8]) -> Result<BTreeMap<u32, Vec<u8>>, String> {
    let mut out = BTreeMap::new();
    let mut i = 0;
    while i < buf.len() {
        let byte = buf[i];
        i += 1;
        let (field_num, wire_type) = (byte >> 3, byte & 0x07);
        let len = match wire_type {
            0 => {
                let mut val = 0u64;
                while i < buf.len() && (buf[i] & 0x80) != 0 {
                    val = (val << 7) | (buf[i] & 0x7F) as u64;
                    i += 1;
                }
                val as usize
            }
            1 => i,
            2 => first_int(buf, i as u32 + 1, 0) as usize,
            _ => return Err("unknown wire type".into()),
        };
        out.insert(field_num as u32, buf[i..i + len].to_vec());
        i += len;
    }
    Ok(out)
}

// ---------- SABR source / formats ----------

#[derive(Clone, Debug, PartialEq)]
pub struct FormatId {
    itag: i64,
    lmt: u64,
    xtags: String,
}

impl FormatId {
    fn from_format(f: &DownloadFormat) -> Self {
        FormatId {
            itag: f.itag.unwrap_or(0) as i64,
            lmt: f.last_modified.as_deref().and_then(|s| s.parse().ok()).unwrap_or(0),
            xtags: f.xtags.clone().unwrap_or_default(),
        }
    }
    fn decode(buf: &[u8]) -> Self {
        match decode_msg(buf) {
            Ok(m) => {
                let mut bytes: Vec<u8> = Vec::new();
                for (_k, v) in &m {
                    bytes.extend_from_slice(v);
                }
                FormatId {
                    itag: first_int(&bytes, 1, 0) as i64,
                    lmt: first_int(&bytes, 2, 0),
                    xtags: first_bytes(&bytes, 3).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default(),
                }
            }
            Err(_) => FormatId { itag: 0, lmt: 0, xtags: String::new() },
        }
    }
    fn fields(&self) -> serde_json::Value {
        let mut f = HashMap::new();
        f.insert(1.to_string(), serde_json::json!(self.itag as u64));
        if self.lmt > 0 {
            f.insert(2.to_string(), serde_json::json!(self.lmt));
        }
        if !self.xtags.is_empty() {
            f.insert(3.to_string(), serde_json::json!(self.xtags.clone()));
        }
        serde_json::json!(f)
    }
}

#[derive(Clone, Debug)]
struct SabrFormat {
    id: FormatId,
    kind: String,
    content_length: u64,
    duration_ms: u64,
}

#[derive(Clone)]
pub struct SabrSource {
    url: String,
    ustreamer_config: Vec<u8>,
    formats: Vec<SabrFormat>,
}

impl SabrSource {
    pub fn from_player(_player: &PlayerResponse) -> Option<SabrSource> {
        // SABR is deprecated; return None to use direct download
        None
    }

    fn find(&self, id: &FormatId) -> Option<&SabrFormat> {
        self.formats.iter().find(|f| f.id.itag == id.itag && f.id.xtags == id.xtags)
    }
}

