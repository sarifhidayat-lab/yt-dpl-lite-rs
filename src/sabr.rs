//! Minimal SABR (Server Adaptive BitRate) downloader.
//!
//! Modern innertube clients (ANDROID/IOS/WEB) return `serverAbrStreamingUrl`
//! with direct format URLs that only serve the first ~13 MiB. The full file
//! is fetched over SABR: POST a protobuf `VideoPlaybackAbrRequest`, parse the
//! UMP-framed response parts, repeat reporting buffered ranges until done.
//! Logic follows the wire format documented in pytube's sabr.py.

use crate::download::{Format, PlayerResponse};
use reqwest::blocking::Client;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::Path;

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
        let n = chunk.len();
        out.push((acc >> 16) as u8);
        if n > 2 {
            out.push((acc >> 8) as u8);
        }
        if n > 3 {
            out.push(acc as u8);
        }
    }
    Ok(out)
}

// ---------- protobuf ----------

#[derive(Clone, Debug)]
enum Pb {
    Int(u64),
    Bytes(Vec<u8>),
    Msg(Vec<(i32, Pb)>),
}

fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let low = (v & 0x7F) as u8;
        v >>= 7;
        if v > 0 {
            out.push(low | 0x80);
        } else {
            out.push(low);
            break;
        }
    }
}

fn encode_msg(fields: &[(i32, Pb)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (num, val) in fields {
        match val {
            Pb::Int(i) => {
                pb_varint(&mut out, (*num as u64) << 3);
                pb_varint(&mut out, *i);
            }
            Pb::Bytes(b) => {
                pb_varint(&mut out, ((*num as u64) << 3) | 2);
                pb_varint(&mut out, b.len() as u64);
                out.extend_from_slice(b);
            }
            Pb::Msg(m) => {
                let inner = encode_msg(m);
                pb_varint(&mut out, ((*num as u64) << 3) | 2);
                pb_varint(&mut out, inner.len() as u64);
                out.extend_from_slice(&inner);
            }
        }
    }
    out
}

type PbMsg = HashMap<i32, Vec<Pb>>;

fn decode_msg(buf: &[u8]) -> Result<PbMsg, String> {
    let mut fields: PbMsg = HashMap::new();
    let mut pos = 0usize;
    let read_varint = |buf: &[u8], pos: &mut usize| -> Result<u64, String> {
        let mut value: u64 = 0;
        let mut shift = 0;
        loop {
            if *pos >= buf.len() {
                return Err("truncated varint".into());
            }
            let b = buf[*pos];
            *pos += 1;
            value |= ((b & 0x7F) as u64) << shift;
            if b < 0x80 {
                return Ok(value);
            }
            shift += 7;
            if shift > 63 {
                return Err("varint too long".into());
            }
        }
    };
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let (number, wire) = ((key >> 3) as i32, key & 7);
        if number == 0 {
            return Err("field 0".into());
        }
        let value = match wire {
            0 => Pb::Int(read_varint(buf, &mut pos)?),
            2 => {
                let size = read_varint(buf, &mut pos)? as usize;
                if pos + size > buf.len() {
                    return Err("truncated field".into());
                }
                let v = Pb::Bytes(buf[pos..pos + size].to_vec());
                pos += size;
                v
            }
            1 | 5 => {
                let size = if wire == 1 { 8 } else { 4 };
                if pos + size > buf.len() {
                    return Err("truncated fixed".into());
                }
                let mut v: u64 = 0;
                for (i, b) in buf[pos..pos + size].iter().enumerate() {
                    v |= (*b as u64) << (8 * i);
                }
                pos += size;
                Pb::Int(v)
            }
            _ => return Err(format!("wire type {}", wire)),
        };
        fields.entry(number).or_default().push(value);
    }
    Ok(fields)
}

fn first<'a>(m: &'a PbMsg, n: i32) -> Option<&'a Pb> {
    m.get(&n).and_then(|v| v.first())
}
fn first_int(m: &PbMsg, n: i32, def: u64) -> u64 {
    match first(m, n) {
        Some(Pb::Int(i)) => *i,
        _ => def,
    }
}
fn first_bytes<'a>(m: &'a PbMsg, n: i32) -> Option<&'a [u8]> {
    match first(m, n) {
        Some(Pb::Bytes(b)) => Some(b),
        _ => None,
    }
}
fn packed_ints(values: &[Pb]) -> Vec<u64> {
    let mut out = Vec::new();
    for v in values {
        match v {
            Pb::Int(i) => out.push(*i),
            Pb::Bytes(b) => {
                let mut pos = 0;
                while pos < b.len() {
                    let mut number: u64 = 0;
                    let mut shift = 0;
                    loop {
                        if pos >= b.len() {
                            break;
                        }
                        let byte = b[pos];
                        pos += 1;
                        number |= ((byte & 0x7F) as u64) << shift;
                        if byte < 0x80 {
                            break;
                        }
                        shift += 7;
                    }
                    out.push(number);
                }
            }
            _ => {}
        }
    }
    out
}

// ---------- UMP varint framing ----------

fn read_ump_varint(buf: &[u8], offset: usize) -> Result<(u64, usize), String> {
    if offset >= buf.len() {
        return Err("truncated ump varint".into());
    }
    let first = buf[offset];
    if first < 0x80 {
        return Ok((first as u64, offset + 1));
    }
    let extra = if first < 0xC0 {
        1
    } else if first < 0xE0 {
        2
    } else if first < 0xF0 {
        3
    } else {
        4
    };
    let end = offset + 1 + extra;
    if end > buf.len() {
        return Err("truncated ump varint".into());
    }
    if extra == 4 {
        let mut v: u64 = 0;
        for (i, b) in buf[offset + 1..end].iter().enumerate() {
            v |= (*b as u64) << (8 * i);
        }
        return Ok((v, end));
    }
    let base = match extra {
        1 => (first & 0x3F) as u64,
        2 => (first & 0x1F) as u64,
        _ => (first & 0x0F) as u64,
    };
    let shift = match extra {
        1 => 6,
        2 => 5,
        _ => 4,
    };
    let mut tail: u64 = 0;
    for (i, b) in buf[offset + 1..end].iter().enumerate() {
        tail |= (*b as u64) << (8 * i);
    }
    Ok((base + (tail << shift), end))
}

// ---------- SABR source / formats ----------

#[derive(Clone, Debug, PartialEq)]
pub struct FormatId {
    itag: i64,
    lmt: u64,
    xtags: String,
}

impl FormatId {
    fn from_format(f: &Format) -> Self {
        FormatId {
            itag: f.itag.unwrap_or(0),
            lmt: f.last_modified.as_deref().and_then(|s| s.parse().ok()).unwrap_or(0),
            xtags: f.xtags.clone().unwrap_or_default(),
        }
    }
    fn decode(buf: &[u8]) -> Self {
        match decode_msg(buf) {
            Ok(m) => FormatId {
                itag: first_int(&m, 1, 0) as i64,
                lmt: first_int(&m, 2, 0),
                xtags: first_bytes(&m, 3).map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default(),
            },
            Err(_) => FormatId { itag: 0, lmt: 0, xtags: String::new() },
        }
    }
    fn fields(&self) -> Pb {
        let mut f = vec![(1, Pb::Int(self.itag as u64))];
        if self.lmt > 0 {
            f.push((2, Pb::Int(self.lmt)));
        }
        if !self.xtags.is_empty() {
            f.push((3, Pb::Bytes(self.xtags.as_bytes().to_vec())));
        }
        Pb::Msg(f)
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
    pub fn from_player(player: &PlayerResponse) -> Option<SabrSource> {
        let sd = &player.streamingData;
        let url = sd.server_abr_streaming_url.clone()?;
        let cfg = player
            .player_config
            .as_ref()?
            .get("mediaCommonConfig")?
            .get("mediaUstreamerRequestConfig")?
            .get("videoPlaybackUstreamerConfig")?
            .as_str()?;
        let config = b64decode(cfg).ok()?;
        let formats = sd
            .formats
            .iter()
            .chain(sd.adaptiveFormats.iter())
            .filter_map(|f| {
                let kind = f.mime_type.split('/').next()?.to_string();
                if kind == "audio" || kind == "video" {
                    Some(SabrFormat {
                        id: FormatId::from_format(f),
                        kind,
                        content_length: f.content_length.as_deref().and_then(|s| s.parse().ok()).unwrap_or(0),
                        duration_ms: f.approx_duration_ms.as_deref().and_then(|s| s.parse().ok()).unwrap_or(0),
                    })
                } else {
                    None
                }
            })
            .collect();
        Some(SabrSource { url, ustreamer_config: config, formats })
    }

    fn find(&self, id: &FormatId) -> Option<&SabrFormat> {
        self.formats.iter().find(|f| f.id.itag == id.itag && f.id.xtags == id.xtags)
    }
}

// ---------- segment assembly ----------

struct Segment {
    format_id: FormatId,
    sequence: Option<u64>,
    start: u64,
    length: u64,
    start_ms: u64,
    duration_ms: u64,
    chunks: Vec<Vec<u8>>,
    received: u64,
}

fn parse_media_header(payload: &[u8]) -> Result<(u64, Segment), String> {
    let m = decode_msg(payload)?;
    let format_id = if m.contains_key(&13) {
        FormatId::decode(first_bytes(&m, 13).unwrap_or(&[]))
    } else {
        FormatId {
            itag: first_int(&m, 3, 0) as i64,
            lmt: first_int(&m, 4, 0),
            xtags: first_bytes(&m, 5).map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default(),
        }
    };
    let mut start_ms = first(&m, 11).map(|_| first_int(&m, 11, 0));
    let mut duration_ms = first(&m, 12).map(|_| first_int(&m, 12, 0));
    if let Some(ticks_bytes) = first_bytes(&m, 15) {
        if let Ok(ticks) = decode_msg(ticks_bytes) {
            let scale = first_int(&ticks, 3, 1000).max(1);
            if start_ms.is_none() {
                start_ms = Some(first_int(&ticks, 1, 0) * 1000 / scale);
            }
            if duration_ms.is_none() {
                duration_ms = Some(first_int(&ticks, 2, 0) * 1000 / scale);
            }
        }
    }
    let init = first_int(&m, 8, 0) != 0;
    Ok((
        first_int(&m, 1, 0),
        Segment {
            format_id,
            sequence: if init { None } else { Some(first_int(&m, 9, 0)) },
            start: first_int(&m, 6, 0),
            length: first_int(&m, 14, 0),
            start_ms: start_ms.unwrap_or(0),
            duration_ms: duration_ms.unwrap_or(0),
            chunks: Vec::new(),
            received: 0,
        },
    ))
}

struct Dl {
    source: SabrSource,
    target: SabrFormat,
    other: Option<SabrFormat>,
    format_id: FormatId,
    claim_other: bool,
    url: String,
    config: Vec<u8>,
    cookie: Option<Vec<u8>>,
    backoff_ms: u64,
    contexts: HashMap<u64, (Vec<u8>, bool)>,
    sending: HashSet<u64>,
    protection_status: u64,
    end_sequence: Option<u64>,
    next: u64,
    pending: BTreeMap<u64, Vec<u8>>,
    pending_info: BTreeMap<u64, (u64, u64, u64)>, // start -> (seq, start_ms, duration_ms)
    last_sequence: u64,
    buffered_start_ms: Option<u64>,
    buffered_end_ms: u64,
    reloads: u32,
}

type ReloadFn = Box<dyn Fn() -> Result<SabrSource, String> + Send>;

impl Dl {
    fn companion(&self) -> Option<SabrFormat> {
        if self.target.kind != "video" {
            return None;
        }
        let audios: Vec<&SabrFormat> = self.source.formats.iter().filter(|f| f.kind == "audio").collect();
        audios
            .iter()
            .find(|f| f.id.xtags.is_empty())
            .or(audios.first())
            .map(|f| (*f).clone())
    }

    fn formats_for(&self, kind: &str) -> Option<FormatId> {
        if self.target.kind == kind {
            Some(self.format_id.clone())
        } else {
            self.other.as_ref().map(|o| o.id.clone())
        }
    }

    fn build_request(&self) -> Vec<u8> {
        let mut abr_state = vec![(28, Pb::Int(self.buffered_end_ms))];
        if self.target.kind == "audio" {
            abr_state.push((40, Pb::Int(1)));
        }
        let mut fields: Vec<(i32, Pb)> = vec![(1, Pb::Msg(abr_state))];
        if self.last_sequence > 0 {
            let start = self.buffered_start_ms.unwrap_or(0);
            fields.push((
                3,
                Pb::Msg(vec![
                    (1, self.format_id.fields()),
                    (2, Pb::Int(start)),
                    (3, Pb::Int(self.buffered_end_ms.saturating_sub(start))),
                    (4, Pb::Int(1)),
                    (5, Pb::Int(self.last_sequence)),
                ]),
            ));
        }
        if let Some(o) = &self.other {
            if self.claim_other {
                let dur = if o.duration_ms > 0 { o.duration_ms } else { self.target.duration_ms };
                fields.push((
                    3,
                    Pb::Msg(vec![
                        (1, o.id.fields()),
                        (2, Pb::Int(0)),
                        (3, Pb::Int(dur)),
                        (4, Pb::Int(1)),
                        (5, Pb::Int(0x7FFFFFFF)),
                    ]),
                ));
            }
        }
        fields.push((5, Pb::Bytes(self.config.clone())));
        for (number, kind) in [(16, "audio"), (17, "video")] {
            if let Some(fid) = self.formats_for(kind) {
                fields.push((number, fid.fields()));
            }
        }
        // stream protection / client context (field 19)
        let mut info = vec![
            (16, Pb::Int(3)),
            (17, Pb::Bytes(b"20.10.38".to_vec())),
            (18, Pb::Bytes(b"Android".to_vec())),
            (19, Pb::Bytes(b"11".to_vec())),
            (12, Pb::Bytes(b"Samsung".to_vec())),
            (13, Pb::Bytes(b"SM-G981B".to_vec())),
        ];
        info.sort_by_key(|(n, _)| *n);
        let mut context: Vec<(i32, Pb)> = vec![(1, Pb::Msg(info))];
        if let Some(cookie) = &self.cookie {
            context.push((3, Pb::Bytes(cookie.clone())));
        }
        let mut kinds: Vec<u64> = self.contexts.keys().cloned().collect();
        kinds.sort();
        for kind in kinds {
            let (value, by_default) = self.contexts.get(&kind).unwrap().clone();
            if self.sending.contains(&kind) || by_default {
                context.push((5, Pb::Msg(vec![(1, Pb::Int(kind)), (2, Pb::Bytes(value))])));
            } else {
                context.push((6, Pb::Int(kind)));
            }
        }
        fields.push((19, Pb::Msg(context)));
        encode_msg(&fields)
    }

    fn finish_segment(&mut self, seg: Segment, out: &mut Vec<u8>) {
        if seg.length > 0 && seg.received != seg.length {
            return;
        }
        let mut data = Vec::new();
        for c in &seg.chunks {
            data.extend_from_slice(c);
        }
        if seg.start < self.next || self.pending.contains_key(&seg.start) {
            return;
        }
        let info = seg.sequence.map(|s| (s, seg.start_ms, seg.duration_ms));
        self.pending.insert(seg.start, data);
        if let Some(i) = info {
            self.pending_info.insert(seg.start, i);
        }
        while let Some(data) = self.pending.remove(&self.next) {
            let info = self.pending_info.remove(&self.next);
            self.next += data.len() as u64;
            if let Some((seq, sms, dms)) = info {
                self.last_sequence = seq;
                if self.buffered_start_ms.is_none() {
                    self.buffered_start_ms = Some(sms);
                }
                self.buffered_end_ms = sms + dms;
            }
            out.extend_from_slice(&data);
        }
    }

    fn handle_part(
        &mut self,
        part_id: u64,
        payload: &[u8],
        segments: &mut HashMap<u64, Segment>,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        match part_id {
            PART_MEDIA_HEADER => {
                let (hid, seg) = parse_media_header(payload)?;
                if seg.format_id.itag == self.format_id.itag && seg.format_id.xtags == self.format_id.xtags {
                    segments.insert(hid, seg);
                }
            }
            PART_MEDIA => {
                if !payload.is_empty() {
                    let hid = payload[0] as u64;
                    // header id may be a varint inside payload? pytube uses first byte
                    if let Some(seg) = segments.get_mut(&hid) {
                        seg.chunks.push(payload[1..].to_vec());
                        seg.received += (payload.len() - 1) as u64;
                    }
                }
            }
            PART_MEDIA_END => {
                if !payload.is_empty() {
                    if let Some(seg) = segments.remove(&(payload[0] as u64)) {
                        self.finish_segment(seg, out);
                    }
                }
            }
            PART_NEXT_REQUEST_POLICY => {
                let m = decode_msg(payload)?;
                self.backoff_ms = first_int(&m, 4, 0);
                if let Some(c) = first_bytes(&m, 7) {
                    self.cookie = Some(c.to_vec());
                }
            }
            PART_FORMAT_INIT => {
                let m = decode_msg(payload)?;
                let fid = FormatId::decode(first_bytes(&m, 2).unwrap_or(&[]));
                if fid.itag == self.format_id.itag
                    && fid.xtags == self.format_id.xtags
                    && (fid.lmt == 0 || self.format_id.lmt == 0 || fid.lmt == self.format_id.lmt)
                {
                    if let Some(Pb::Int(i)) = first(&m, 4) {
                        self.end_sequence = Some(*i);
                    }
                }
            }
            PART_SABR_REDIRECT => {
                let m = decode_msg(payload)?;
                if let Some(b) = first_bytes(&m, 1) {
                    let url = String::from_utf8_lossy(b).into_owned();
                    if url.starts_with("https://") {
                        self.url = url;
                    }
                }
            }
            PART_SABR_ERROR => {
                let m = decode_msg(payload)?;
                let etype = first_bytes(&m, 1).map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
                let action = first_int(&m, 2, 0);
                if action == 2 {
                    if (etype == "sabr.no_audio_selected" || etype == "sabr.no_video_selected")
                        && self.other.is_some()
                        && self.claim_other
                    {
                        self.claim_other = false;
                    } else {
                        return Err(format!("SABR server error: {} ({})", etype, action));
                    }
                }
            }
            PART_RELOAD => {
                return Err("__RELOAD__".to_string());
            }
            PART_CONTEXT_UPDATE => {
                let m = decode_msg(payload)?;
                if let Some(Pb::Int(kind)) = first(&m, 1).cloned() {
                    if first_int(&m, 2, 0) != 2 {
                        let v = first_bytes(&m, 3).unwrap_or(&[]).to_vec();
                        let d = first_int(&m, 4, 0) != 0;
                        self.contexts.insert(kind, (v, d));
                    }
                }
            }
            PART_CONTEXT_POLICY => {
                let m = decode_msg(payload)?;
                if let Some(vals) = m.get(&1) {
                    for i in packed_ints(vals) { self.sending.insert(i); }
                }
                if let Some(vals) = m.get(&2) {
                    for i in packed_ints(vals) { self.sending.remove(&i); }
                }
                if let Some(vals) = m.get(&3) {
                    for i in packed_ints(vals) {
                        self.contexts.remove(&i);
                        self.sending.remove(&i);
                    }
                }
            }
            PART_PROTECTION_STATUS => {
                let m = decode_msg(payload)?;
                self.protection_status = first_int(&m, 1, 1);
            }
            _ => {}
        }
        Ok(())
    }

    fn complete(&self) -> bool {
        if self.target.content_length > 0 {
            self.next >= self.target.content_length
        } else {
            self.end_sequence.map(|e| self.last_sequence >= e).unwrap_or(false)
        }
    }

    fn run(
        &mut self,
        client: &Client,
        file: &mut std::fs::File,
        reload: &mut Option<ReloadFn>,
    ) -> Result<usize, String> {
        let mut requests: u32 = 0;
        let mut empty: u32 = 0;
        while !self.complete() {
            if requests >= MAX_REQUESTS {
                return Err("SABR stalled (too many requests)".into());
            }
            requests += 1;
            let before = (self.next, self.pending.len());
            let body = self.build_request();
            let resp = client
                .post(&self.url)
                .header("Content-Type", "application/x-protobuf")
                .header("Accept", "application/vnd.yt-ump")
                .header("User-Agent", "com.google.android.youtube/20.10.38 (Linux; U; Android 11) gzip")
                .body(body)
                .send();
            let resp = match resp {
                Ok(r) => r,
                Err(e) => return Err(format!("SABR request failed: {}", e)),
            };
            if !resp.status().is_success() {
                let st = resp.status();
                return Err(format!("SABR HTTP {}", st));
            }
            let buf = resp.bytes().map_err(|e| format!("SABR read: {}", e))?;
            let mut segments: HashMap<u64, Segment> = HashMap::new();
            let mut out: Vec<u8> = Vec::new();
            let mut offset = 0usize;
            let mut reload_needed = false;
            while offset < buf.len() {
                let (pid, after_id) = match read_ump_varint(&buf, offset) {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let (size, start) = match read_ump_varint(&buf, after_id) {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let end = start + size as usize;
                if end > buf.len() {
                    break;
                }
                match self.handle_part(pid, &buf[start..end], &mut segments, &mut out) {
                    Ok(()) => {}
                    Err(e) if e == "__RELOAD__" => {
                        reload_needed = true;
                        break;
                    }
                    Err(e) => return Err(e),
                }
                offset = end;
            }
            if !out.is_empty() {
                file.write_all(&out).map_err(|e| format!("Write error: {}", e))?;
            }
            if reload_needed {
                if self.reloads >= MAX_RELOADS {
                    return Err("SABR reload required (too many)".into());
                }
                let fresh = match reload {
                    Some(f) => f().map_err(|e| format!("SABR reload failed: {}", e))?,
                    None => return Err("SABR reload required".into()),
                };
                self.reloads += 1;
                let fid = self.format_id.clone();
                let target = fresh.find(&fid).cloned();
                match target {
                    Some(t) => {
                        self.source = fresh.clone();
                        self.target = t;
                        self.url = fresh.url.clone();
                        self.config = fresh.ustreamer_config.clone();
                        self.cookie = None;
                        self.contexts.clear();
                        self.sending.clear();
                        self.other = self.companion_public();
                    }
                    None => return Err("SABR reload: format missing".into()),
                }
                continue;
            }
            if self.protection_status == 3 {
                return Err("SABR requires a PO token for this video".into());
            }
            if (self.next, self.pending.len()) == before {
                empty += 1;
                if empty >= MAX_EMPTY {
                    if self.protection_status != 1 {
                        return Err("SABR requires a PO token for this video".into());
                    }
                    return Err("SABR stalled (no new data)".into());
                }
            } else {
                empty = 0;
            }
            if self.backoff_ms > 0 && !self.complete() {
                let ms = self.backoff_ms.min(30_000);
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
        }
        Ok(self.next as usize)
    }

    fn companion_public(&self) -> Option<SabrFormat> {
        if self.target.kind != "video" {
            return None;
        }
        let audios: Vec<&SabrFormat> = self.source.formats.iter().filter(|f| f.kind == "audio").collect();
        audios.iter().find(|f| f.id.xtags.is_empty()).or(audios.first()).map(|f| (*f).clone())
    }
}

pub fn download_format(
    source: SabrSource,
    target: &Format,
    dest: &Path,
    mut reload: Option<ReloadFn>,
) -> Result<usize, String> {
    let fid = FormatId::from_format(target);
    let tf = source
        .find(&fid)
        .cloned()
        .ok_or_else(|| format!("itag {} not in SABR source", fid.itag))?;
    let mut dl = Dl {
        url: source.url.clone(),
        config: source.ustreamer_config.clone(),
        other: None,
        source: source.clone(),
        target: tf,
        format_id: fid,
        claim_other: true,
        cookie: None,
        backoff_ms: 0,
        contexts: HashMap::new(),
        sending: HashSet::new(),
        protection_status: 1,
        end_sequence: None,
        next: 0,
        pending: BTreeMap::new(),
        pending_info: BTreeMap::new(),
        last_sequence: 0,
        buffered_start_ms: None,
        buffered_end_ms: 0,
        reloads: 0,
    };
    dl.other = dl.companion();
    let client = Client::new();
    let mut file = std::fs::File::create(dest).map_err(|e| format!("Write error: {}", e))?;
    dl.run(&client, &mut file, &mut reload)
}
