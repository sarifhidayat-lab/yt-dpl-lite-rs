use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::fs;

use reqwest::blocking::Client;

// ---------- protocol message helpers ----------

fn send_msg(out_tx: &Sender<Value>, msg: Value) {
    let _ = out_tx.send(msg);
}

fn send_progress(out_tx: &Sender<Value>, task_id: &str, progress: f64) {
    let pct = if progress.is_finite() {
        progress.clamp(0.0, 100.0).round() as u64
    } else {
        0
    };
    send_msg(
        out_tx,
        json!({
            "type": "PROGRESS",
            "taskId": task_id,
            "progress": pct,
            "speedMBps": 0,
            "detail": "Downloading"
        }),
    );
}

fn send_done(out_tx: &Sender<Value>, task_id: &str, file_path: &str, filename: &str) {
    send_msg(
        out_tx,
        json!({
            "type": "DONE",
            "taskId": task_id,
            "filePath": file_path,
            "filename": filename
        }),
    );
}

fn send_error(out_tx: &Sender<Value>, task_id: &str, error: &str) {
    send_msg(
        out_tx,
        json!({
            "type": "ERROR",
            "taskId": task_id,
            "error": error
        }),
    );
}

// ---------- data structures for the YouTube innertube API ----------

#[allow(non_snake_case)]
#[derive(Deserialize, Clone)]
pub(crate) struct PlayerResponse {
    #[serde(default)]
    pub(crate) videoDetails: VideoDetails,
    #[serde(default)]
    pub(crate) streamingData: StreamingData,
    #[serde(rename = "playerConfig", default)]
    pub(crate) player_config: Option<Value>,
}

#[derive(Deserialize, Default, Clone)]
pub(crate) struct VideoDetails {
    #[serde(default)]
    title: String,
}

#[allow(non_snake_case)]
#[derive(Deserialize, Default, Clone)]
pub(crate) struct StreamingData {
    #[serde(default)]
    pub(crate) formats: Vec<Format>,
    #[serde(default, rename = "adaptiveFormats")]
    pub(crate) adaptiveFormats: Vec<Format>,
    #[serde(default, rename = "serverAbrStreamingUrl")]
    pub(crate) server_abr_streaming_url: Option<String>,
}

#[derive(Clone, Deserialize, Default)]
pub(crate) struct AudioTrack {
    #[serde(rename = "displayName", default)]
    pub(crate) display_name: Option<String>,
    #[serde(default)]
    pub(crate) id: Option<String>,
    #[serde(rename = "audioIsDefault", default)]
    pub(crate) audio_is_default: Option<bool>,
}

#[derive(Clone, Deserialize, Default)]
pub(crate) struct Format {
    #[serde(rename = "mimeType", default)]
    pub(crate) mime_type: String,
    #[serde(default)]
    pub(crate) itag: Option<i64>,
    #[serde(rename = "lastModified", default)]
    pub(crate) last_modified: Option<String>,
    #[serde(rename = "contentLength", default)]
    pub(crate) content_length: Option<String>,
    #[serde(default)]
    pub(crate) xtags: Option<String>,
    #[serde(rename = "audioTrack", default)]
    pub(crate) audio_track: Option<AudioTrack>,
    #[serde(rename = "approxDurationMs", default)]
    pub(crate) approx_duration_ms: Option<String>,
    #[serde(rename = "signatureCipher", default)]
    pub(crate) signature_cipher: Option<String>,
    #[serde(default)]
    bitrate: Option<i64>,
    #[serde(default)]
    height: Option<i64>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    length: Option<f64>,
}

fn extract_video_id(url: &str) -> Option<String> {
    // youtu.be/<id>
    if let Some(pos) = url.find("youtu.be/") {
        let rest = &url[pos + "youtu.be/".len()..];
        let id = rest.split('/').next().unwrap_or("");
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    // watch?v=<id> or youtu.be/<id> with query
    if let Some(pos) = url.find("v=") {
        let rest = &url[pos + 2..];
        let id = rest.split('&').next().unwrap_or("");
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    // /shorts/<id> or /embed/<id>
    if let Some(pos) = url.find("/shorts/") {
        let rest = &url[pos + "/shorts/".len()..];
        let id = rest.split('/').next().unwrap_or("");
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    if let Some(pos) = url.find("/embed/") {
        let rest = &url[pos + "/embed/".len()..];
        let id = rest.split('/').next().unwrap_or("");
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    None
}

fn cookie_header(cookies: &[(String, String)]) -> String {
    cookies
        .iter()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join("; ")
}

fn collect_text(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                if k == "text" || k == "simpleText" {
                    if let Some(s) = val.as_str() {
                        out.push(s.to_string());
                    }
                } else {
                    collect_text(val, out);
                }
            }
        }
        Value::Array(arr) => arr.iter().for_each(|x| collect_text(x, out)),
        _ => {}
    }
}

fn playability_error(v: &Value) -> Option<String> {
    let ps = v.get("playabilityStatus")?;
    let status = ps.get("status").and_then(|x| x.as_str())?;
    if status == "OK" {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(r) = ps.get("reason").and_then(|x| x.as_str()) {
        parts.push(r.to_string());
    }
    // errorScreen renderer carries human-readable runs (reason / subreason).
    let mut texts = Vec::new();
    if let Some(es) = ps.get("errorScreen") {
        collect_text(es, &mut texts);
    }
    for t in texts {
        if !parts.contains(&t) {
            parts.push(t);
        }
    }
    let detail = parts.join(" ");
    let hint = match status {
        "LOGIN_REQUIRED" => " Sign in to YouTube in the browser so cookies are sent.",
        "UNPLAYABLE" => " YouTube refused the request (bot/age check); retry while signed in to YouTube in the browser.",
        _ => "",
    };
    if detail.is_empty() {
        Some(format!("Video unavailable ({}){}", status, hint))
    } else {
        Some(format!("Video unavailable ({}): {}{}", status, detail, hint))
    }
}

fn player_attempt(
    client: &Client,
    api_key: &str,
    ua: &str,
    extra_headers: &[(String, String)],
    body: &Value,
    cookies: &[(String, String)],
) -> Result<Value, String> {
    let mut req = client
        .post(format!(
            "https://www.youtube.com/youtubei/v1/player?key={}&prettyPrint=false",
            api_key
        ))
        .header("Content-Type", "application/json")
        .header("User-Agent", ua)
        .header("Origin", "https://www.youtube.com")
        .header("Referer", "https://www.youtube.com/");
    for (k, v) in extra_headers {
        req = req.header(k.as_str(), v.as_str());
    }
    if !cookies.is_empty() {
        req = req.header("Cookie", cookie_header(cookies));
    }
    let resp = req.json(body).send().map_err(|e| format!("HTTP error: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("Player API status: {}", resp.status()));
    }
    let text = resp.text().map_err(|e| format!("Read error: {}", e))?;
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("Invalid JSON from YouTube: {}", e))?;
    if let Some(err) = playability_error(&value) {
        return Err(err);
    }
    if value.get("streamingData").is_none() {
        return Err("YouTube returned no streaming data for this video".to_string());
    }
    Ok(value)
}

fn resolve_video(url: &str, cookies: &[(String, String)]) -> Result<PlayerResponse, String> {
    let video_id = extract_video_id(url).ok_or("Invalid YouTube URL")?;
    let client = Client::new();

    // Primary: VISIONOS client — returns classic direct URLs that download
    // fully (no SABR cap, no PO token). Needs visitorData + API key fetched
    // from a watch page with the same UA, like yt-dlp does.
    let visionos_ua = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
    let visionos_result: Result<PlayerResponse, String> = (|| -> Result<PlayerResponse, String> {
        let mut req = client
            .get(format!("https://www.youtube.com/watch?v={}", video_id))
            .header("User-Agent", visionos_ua)
            .header("Accept-Language", "en-US,en;q=0.9");
        if !cookies.is_empty() {
            req = req.header("Cookie", cookie_header(cookies));
        }
        let page = req.send().map_err(|e| format!("config fetch: {}", e))?;
        let html = page.text().map_err(|e| format!("config read: {}", e))?;
        let extract = |marker: &str| -> Option<String> {
            let start = html.find(marker)? + marker.len();
            let rest = &html[start..];
            let end = rest.find('"')?;
            Some(rest[..end].to_string())
        };
        let api_key = extract("\"INNERTUBE_API_KEY\":\"")
            .unwrap_or_else(|| "AIzaSyAO_FJ2SlqU8Q4STEHLGCilw_Y9_11qcW8".to_string());
        let visitor = extract("\"VISITOR_DATA\":\"").unwrap_or_default();
        let mut client_obj = serde_json::json!({
            "hl": "en", "gl": "US",
            "clientName": "VISIONOS", "clientVersion": "1.02",
            "deviceMake": "Apple", "deviceModel": "RealityDevice17,1",
            "osName": "visionOS", "osVersion": "26.5.23O471"
        });
        if !visitor.is_empty() {
            client_obj["visitorData"] = Value::String(visitor);
        }
        let body = serde_json::json!({
            "context": { "client": client_obj },
            "videoId": video_id,
            "playbackContext": { "contentPlaybackContext": { "vis": 0, "splay": false, "lactMilliseconds": "-1" } },
            "racyCheckOk": true,
            "contentCheckOk": true
        });
        let value = player_attempt(
            &client,
            &api_key,
            visionos_ua,
            &[
                ("X-YouTube-Client-Name".to_string(), "101".to_string()),
                ("X-YouTube-Client-Version".to_string(), "1.02".to_string()),
            ],
            &body,
            cookies,
        )?;
        serde_json::from_value(value).map_err(|e| format!("Parse error: {}", e))
    })();
    let visionos_err = match visionos_result {
        Ok(p) => return Ok(p),
        Err(e) => e,
    };

    // Primary: ANDROID client (20.10.38) — returns plain stream URLs without
    // cookies/poToken. Older versions fail with FAILED_PRECONDITION.
    let android_body = serde_json::json!({
        "context": { "client": {
            "hl": "en", "gl": "US", "androidSdkVersion": 30,
            "clientName": "ANDROID", "clientVersion": "20.10.38",
            "deviceMake": "Samsung", "deviceModel": "SM-G981B",
            "osName": "Android", "osVersion": "11",
            "platform": "MOBILE", "utcOffsetMinutes": 0
        } },
        "videoId": video_id,
        "playbackContext": { "contentPlaybackContext": { "vis": 0, "splay": false, "lactMilliseconds": "-1" } },
        "racyCheckOk": true,
        "contentCheckOk": true
    });
    let android = player_attempt(
        &client,
        "AIzaSyA8eiZmM1FaDVjIC-dQg2lbEkUeIOAFoW8",
        "com.google.android.youtube/20.10.38 (Linux; U; Android 11) gzip",
        &[
            ("X-YouTube-Client-Name".to_string(), "3".to_string()),
            ("X-YouTube-Client-Version".to_string(), "20.10.38".to_string()),
        ],
        &android_body,
        cookies,
    );
    match android {
        Ok(value) => {
            return serde_json::from_value(value)
                .map_err(|e| format!("Parse error: {}", e));
        }
        Err(android_err) => {
            // Fall back to WEB with browser cookies (age-gate / login videos).
            let web_body = serde_json::json!({
                "context": { "client": {
                    "clientName": "WEB", "clientVersion": "2.20240304.00.00",
                    "hl": "en", "gl": "US", "platform": "DESKTOP"
                } },
                "videoId": video_id
            });
            match player_attempt(
                &client,
                "AIzaSyAO_FJ2SlqU8Q4STEHLGCilw_Y9_11qcW8",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
                &[],
                &web_body,
                cookies,
            ) {
                Ok(value) => serde_json::from_value(value)
                    .map_err(|e| format!("Parse error: {}", e)),
                Err(web_err) => Err(format!(
                    "VISIONOS: {} | ANDROID: {} | WEB: {}",
                    visionos_err, android_err, web_err
                )),
            }
        }
    }
}

fn xtag_value<'a>(xtags: Option<&'a str>, key: &str) -> Option<&'a str> {
    let prefix = format!("{}=", key);
    xtags?.split(':').find_map(|part| part.strip_prefix(&prefix))
}

/// Rank audio tracks so original audio is always preferred over dubbed,
/// auto-dubbed, and descriptive tracks (higher is better).
fn audio_track_rank(f: &Format) -> i32 {
    let acont = xtag_value(f.xtags.as_deref(), "acont");
    let id_suffix = f
        .audio_track
        .as_ref()
        .and_then(|t| t.id.as_deref())
        .and_then(|id| id.rsplit_once('.').map(|(_, suf)| suf));
    let display_lower = f
        .audio_track
        .as_ref()
        .and_then(|t| t.display_name.as_deref())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let is_default = f
        .audio_track
        .as_ref()
        .and_then(|t| t.audio_is_default)
        .unwrap_or(false);

    let is_original = acont == Some("original")
        || id_suffix == Some("4")
        || display_lower.contains("original");
    if is_original {
        return if is_default { 41 } else { 40 };
    }

    let is_descriptive = acont == Some("descriptive")
        || id_suffix == Some("2")
        || display_lower.contains("descriptive");
    if is_descriptive {
        return 5;
    }

    let is_auto_dub = acont == Some("dubbed-auto")
        || id_suffix == Some("10")
        || display_lower.contains("auto-dubbed");
    if is_auto_dub {
        return if is_default { 11 } else { 10 };
    }

    let is_dubbed = acont == Some("dubbed")
        || acont == Some("secondary")
        || id_suffix == Some("3");
    if is_dubbed {
        return if is_default { 20 } else { 15 };
    }

    if f.audio_track.is_none() && acont.is_none() {
        return 30;
    }
    if is_default {
        35
    } else {
        20
    }
}

fn sort_audio_formats(audios: &mut [Format]) {
    audios.sort_by(|a, b| {
        audio_track_rank(b)
            .cmp(&audio_track_rank(a))
            .then_with(|| b.bitrate.unwrap_or(0).cmp(&a.bitrate.unwrap_or(0)))
    });
}

fn select_formats(player: &PlayerResponse, quality: &str) -> Result<(Option<Format>, Option<Format>), String> {
    let mut videos: Vec<Format> = player
        .streamingData
        .formats
        .iter()
        .chain(player.streamingData.adaptiveFormats.iter())
        .filter(|f| f.mime_type.starts_with("video/"))
        .cloned()
        .collect();
    let mut audios: Vec<Format> = player
        .streamingData
        .formats
        .iter()
        .chain(player.streamingData.adaptiveFormats.iter())
        .filter(|f| f.mime_type.starts_with("audio/"))
        .cloned()
        .collect();

    if quality == "audio-m4a" {
        audios.retain(|f| f.mime_type.contains("mpeg4") || f.mime_type.contains("mp4"));
        if audios.is_empty() {
            return Err("No audio-m4a format available".to_string());
        }
        sort_audio_formats(&mut audios);
        let best = audios.remove(0);
        return Ok((None, Some(best)));
    }

    // choose video
    if !quality.chars().all(|c| c.is_ascii_digit()) {
        // best: pick max bitrate, tie-break by height
        videos.sort_by(|a, b| {
            b.bitrate
                .unwrap_or(0)
                .cmp(&a.bitrate.unwrap_or(0))
                .then(b.height.unwrap_or(0).cmp(&a.height.unwrap_or(0)))
        });
    } else {
        let q: i64 = quality.parse().map_err(|_| "bad quality".to_string())?;
        videos.retain(|f| f.height.map_or(true, |h| h <= q));
        if videos.is_empty() {
            return Err(format!("No video with height <= {}", q));
        }
        videos.sort_by(|a, b| {
            b.bitrate
                .unwrap_or(0)
                .cmp(&a.bitrate.unwrap_or(0))
                .then(b.height.unwrap_or(0).cmp(&a.height.unwrap_or(0)))
        });
    }
    let video = if videos.is_empty() { None } else { Some(videos.remove(0)) };

    // audio: prefer original/default track, then highest bitrate
    sort_audio_formats(&mut audios);
    let audio = if audios.is_empty() { None } else { Some(audios.remove(0)) };

    Ok((video, audio))
}

fn default_output_dir() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string());
    #[cfg(not(windows))]
    let base = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(base).join("Downloads")
}

fn sanitize_filename(title: &str, max: usize) -> String {
    let cleaned: String = title
        .chars()
        .take(max)
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*".contains(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    cleaned.trim().trim_end_matches(['.', ' ']).to_string()
}

fn parse_timestamp(s: &str) -> Option<f64> {
    if s == "inf" || s.trim().is_empty() {
        return None;
    }
    let parts: Vec<&str> = s.split(':').collect();
    let mut sec = 0.0;
    for (i, p) in parts.iter().enumerate() {
        let v: f64 = match p.trim().parse() {
            Ok(v) => v,
            Err(_) => return None,
        };
        sec += v * match i {
            0 => 1.0,
            1 => 60.0,
            _ => 3600.0,
        };
    }
    Some(sec)
}

fn run_ffmpeg(args: &[&str]) -> Result<(), String> {
    let status = std::process::Command::new("ffmpeg")
        .args(args)
        .output()
        .map_err(|e| format!("ffmpeg spawn: {}", e))?;
    if !status.status.success() {
        let stderr = String::from_utf8_lossy(&status.stderr).to_string();
        let tail: String = stderr.chars().rev().take(400).collect::<String>().chars().rev().collect();
        return Err(format!("ffmpeg failed: ...{}", tail.trim()));
    }
    Ok(())
}

pub fn run_download(
    task_id: String,
    out_tx: Sender<Value>,
    cancel: Arc<AtomicBool>,
    url: String,
    quality: String,
    start_time: Option<String>,
    end_time: Option<String>,
    cookies: Vec<(String, String)>,
    parallel_chunks: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }

    // Download selected streams to temp files
    let tmp_dir = std::env::temp_dir();
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in format!("{}|{}", url, quality).bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let uniq = format!("{:016x}", hash);
    let video_tmp = tmp_dir.join(format!("ytv_{}.part", uniq));
    let audio_tmp = tmp_dir.join(format!("yta_{}.part", uniq));

    let (video_fmt, audio_fmt) = match download_task_parallel(
        &url,
        &quality,
        start_time,
        end_time,
        &cookies,
        &out_tx,
        &task_id,
        parallel_chunks,
        &video_tmp,
        &audio_tmp,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            send_error(&out_tx, &task_id, &e);
            return Ok(());
        }
    };

    // Merge / finalize
    let is_audio_only = quality == "audio-m4a";
    let tag = if is_audio_only {
        "Audio".to_string()
    } else if quality == "best" {
        "Best".to_string()
    } else {
        format!("{}p", quality)
    };
    let ext = if is_audio_only { "m4a" } else { "mp4" };

    let mut filename = format!("{} [{}].{}", sanitize_filename(&video_fmt.format.mime_type.clone(), 80), tag, ext);
    let out_dir = default_output_dir();
    let mut final_path = out_dir.join(&filename);
    let mut n = 1;
    while final_path.exists() {
        filename = format!(
            "{} [{}] ({}).{}",
            sanitize_filename(&video_fmt.format.mime_type.clone(), 80),
            tag,
            n,
            ext
        );
        final_path = out_dir.join(&filename);
        n += 1;
    }

    if is_audio_only {
        fs::rename(&audio_tmp, &final_path).map_err(|e| format!("rename: {}", e))?;
    } else if audio_fmt.sabr_source.is_some() {
        // merge video + audio into mp4
        let args: Vec<&str> = vec![
            "-i", video_tmp.to_str().unwrap(),
            "-i", audio_tmp.to_str().unwrap(),
            "-c:v", "copy", "-c:a", "aac", "-map", "0:v:0", "-map", "1:a:0", "-y",
            final_path.to_str().unwrap(),
        ];
        run_ffmpeg(&args).map_err(|e| e)?;
    } else {
        // no audio: rename video to final path
        fs::rename(&video_tmp, &final_path)
            .map_err(|e| format!("rename: {}", e))?;
    }

    send_done(&out_tx, &task_id, &final_path.to_string_lossy(), &filename);

    // Cleanup
    let _ = fs::remove_file(&video_tmp);
    let _ = fs::remove_file(&audio_tmp);

    return Ok(());
}

fn download_task_parallel(
    url: &str,
    quality: &str,
    start_time: Option<String>,
    end_time: Option<String>,
    cookies: &[(String, String)],
    out_tx: &Sender<Value>,
    task_id: &str,
    parallel_chunks: usize,
    video_tmp: &std::path::Path,
    audio_tmp: &std::path::Path,
) -> Result<(VideoFmt, AudioFmt), String> {
    let player = resolve_video(url, cookies).map_err(|e| e)?;
    let title = player.videoDetails.title.clone();

    let (video_fmt_opt, audio_fmt_opt) = select_formats(&player, quality).map_err(|e| e)?;

    // Parallel-chunks download: split formats across threads
    // Collect all formats from both video and audio
    let formats: Vec<Format> = if let Some(vf) = &video_fmt_opt { vec![vf.clone()] } else { Vec::new() };
    let cancel = Arc::new(AtomicBool::new(false));

    if parallel_chunks == 1 {
        // Simple sequential download
        for fmt in &formats {
            if fmt.mime_type.contains("video") {
                if let Some(u) = &fmt.url {
                    download_bytes(u, video_tmp).map_err(|e| format!("video chunk: {}", e))?;
                }
            }
        }
        for fmt in &formats {
            if fmt.mime_type.contains("audio") {
                if let Some(u) = &fmt.url {
                    download_bytes(u, audio_tmp).map_err(|e| format!("audio chunk: {}", e))?;
                }
            }
        }
    } else {
        // Parallel-chunks: split formats across threads with cancel token
        let formats_clone = formats.clone();
        let client = Client::new();
        let api_key = "AIzaSyAO_FJ2SlqU8Q4STEHLGCilw_Y9_11qcW8";
        let ua = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";

        // Spawn std::thread for parallel-chunks (blocking download of format URLs)
        let mut handles = Vec::new();
        let step = formats_clone.len() / parallel_chunks;
        
        // Clone the paths so they have 'static lifetime for the thread
        let video_tmp_str = video_tmp.to_string_lossy().to_string();
        let audio_tmp_str = audio_tmp.to_string_lossy().to_string();

        for chunk_idx in 0..parallel_chunks {
            let (start, end) = if parallel_chunks == 1 {
                (0, formats_clone.len())
            } else {
                let s = chunk_idx * step;
                let e = (chunk_idx + 1) * step;
                (s, if e > formats_clone.len() { formats_clone.len() } else { e })
            };

            let tx_chunk = out_tx.clone();
            let cancel_clone_local = cancel.clone();
            let formats_chunk: Vec<Format> = formats_clone[start..end].to_vec();
            
            // Clone the paths for this thread so they don't get moved in the next iteration
            let video_tmp_str = video_tmp_str.clone();
            let audio_tmp_str = audio_tmp_str.clone();

            let h = std::thread::spawn(move || {
                if let Some(fmt) = formats_chunk.into_iter().next() {
                    if cancel_clone_local.load(Ordering::Relaxed) {
                        return Ok::<(), String>(());
                    }
                    if fmt.mime_type.contains("video") {
                        if let Some(u) = &fmt.url {
                            download_bytes(u, video_tmp_str.as_ref()).map_err(|e| format!("video chunk {}: {}", chunk_idx, e))?;
                        }
                    } else if fmt.mime_type.contains("audio") {
                        if let Some(u) = &fmt.url {
                            download_bytes(u, audio_tmp_str.as_ref()).map_err(|e| format!("audio chunk {}: {}", chunk_idx, e))?;
                        }
                    }
                }
                Ok::<(), String>(())
            });
            handles.push(h);
        }

        for h in handles {
            let e = h.join().unwrap_err();
            return Err(format!("thread join: {:?}", e));
        }

        // Progress update after parallel-chunks
        send_progress(out_tx, task_id, 50.0);
    }

    Ok((VideoFmt { title: video_fmt_opt.as_ref().map(|v| v.mime_type.clone()).unwrap_or_default(), format: video_fmt_opt.unwrap_or_default(), sabr_source: None }, AudioFmt { title: audio_fmt_opt.as_ref().map(|v| v.mime_type.clone()).unwrap_or_default(), format: audio_fmt_opt.unwrap_or_default(), sabr_source: None }))
}

struct VideoFmt {
    title: String,
    format: Format,
    sabr_source: Option<Box<dyn Fn() -> Result<crate::sabr::SabrSource, String> + Send>>,
}

struct AudioFmt {
    title: String,
    format: Format,
    sabr_source: Option<Box<dyn Fn() -> Result<crate::sabr::SabrSource, String> + Send>>,
}

fn make_reload(url: &str, cookies: &[(String, String)]) -> Box<dyn Fn() -> Result<crate::sabr::SabrSource, String> + Send> {
    let u = url.to_string();
    let c = cookies.to_vec();
    Box::new(move || -> Result<crate::sabr::SabrSource, String> {
        let p = resolve_video(&u, &c)?;
        crate::sabr::SabrSource::from_player(&p)
            .ok_or_else(|| "SABR URL missing after reload".to_string())
    }) as Box<dyn Fn() -> Result<crate::sabr::SabrSource, String> + Send>
}

fn download_task(
    url: &str,
    quality: &str,
    start_time: Option<String>,
    end_time: Option<String>,
    cookies: &[(String, String)],
    out_tx: &Sender<Value>,
    task_id: &str,
) -> Result<(PathBuf, String), String> {
    let player = resolve_video(url, cookies).map_err(|e| e)?;
    let title = player.videoDetails.title.clone();

    let (mut video_fmt, mut audio_fmt) = select_formats(&player, quality).map_err(|e| e)?;

    // Signature deciphering for WEB-fallback formats that carry only a
    // signatureCipher (no plain url). Best-effort: derive the signed URL
    // from the player JS; the `n` throttling parameter is left as-is.
    {
        let mut js_cache: Option<String> = None;
        let mut js_tried = false;
        for fmt_opt in [&mut video_fmt, &mut audio_fmt] {
            if let Some(fmt) = fmt_opt.as_mut() {
                if fmt.url.is_none() {
                    if let Some(cipher) = fmt.signature_cipher.clone() {
                        if !js_tried {
                            js_tried = true;
                            js_cache = fetch_player_js(url, cookies);
                        }
                        if let Some(js) = &js_cache {
                            if let Some(signed) = decipher_format_url(&cipher, js) {
                                fmt.url = Some(signed);
                            }
                        }
                    }
                }
            }
        }
    }

    // Determine tag and extension
    let is_audio_only = quality == "audio-m4a";
    let tag = if is_audio_only {
        "Audio".to_string()
    } else if quality == "best" {
        "Best".to_string()
    } else {
        format!("{}p", quality)
    };
    let ext = if is_audio_only { "m4a" } else { "mp4" };

    let mut filename = format!("{} [{}].{}", sanitize_filename(&title, 80), tag, ext);
    let out_dir = default_output_dir();
    // Avoid two downloads (repeat or concurrent) writing the same output.
    let mut final_path = out_dir.join(&filename);
    let mut n = 1;
    while final_path.exists() {
        filename = format!(
            "{} [{}] ({}).{}",
            sanitize_filename(&title, 80),
            tag,
            n,
            ext
        );
        final_path = out_dir.join(&filename);
        n += 1;
    }

    // Total bytes (best effort, from format contentLength / length fields)
    let fmt_len = |f: &Option<Format>| -> f64 {
        f.as_ref()
            .and_then(|fmt| {
                fmt.content_length
                    .as_deref()
                    .and_then(|s| s.parse::<f64>().ok())
                    .or(fmt.length)
            })
            .unwrap_or(0.0)
    };
    let total: f64 = fmt_len(&video_fmt) + fmt_len(&audio_fmt);

    // Download selected streams to temp files
    let tmp_dir = std::env::temp_dir();
    // Temp names keyed by URL+quality (not PID/task) so a restarted download
    // of the same video resumes the partial file instead of starting over.
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in format!("{}|{}", url, quality).bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let uniq = format!("{:016x}", hash);
    let video_tmp = tmp_dir.join(format!("ytv_{}.part", uniq));
    let audio_tmp = tmp_dir.join(format!("yta_{}.part", uniq));

    // SABR streaming (serverAbrStreamingUrl) when the player response offers it.
    let sabr_source = crate::sabr::SabrSource::from_player(&player);
    let make_reload = |url: &str, cookies: &[(String, String)]| {
        let u = url.to_string();
        let c = cookies.to_vec();
        Box::new(move || -> Result<crate::sabr::SabrSource, String> {
            let p = resolve_video(&u, &c)?;
            crate::sabr::SabrSource::from_player(&p)
                .ok_or_else(|| "SABR URL missing after reload".to_string())
        }) as Box<dyn Fn() -> Result<crate::sabr::SabrSource, String> + Send>
    };

    // Download video (if any)
    if let Some(video_fmt) = &video_fmt {
        let mut done = false;
        if let Some(src) = &sabr_source {
            if video_fmt.itag.is_some() && video_fmt.url.is_none() {
                crate::sabr::download_format(src.clone(), video_fmt, &video_tmp, Some(make_reload(url, cookies)))
                    .map_err(|e| format!("video download failed: {}", e))?;
                done = true;
            }
        }
        if !done {
            if let Some(u) = &video_fmt.url {
                download_bytes(u, &video_tmp).map_err(|e| format!("video download failed: {}", e))?;
            }
        }
    }
    // Download audio (if any)
    if let Some(audio_fmt) = &audio_fmt {
        let mut done = false;
        if let Some(src) = &sabr_source {
            if audio_fmt.itag.is_some() && audio_fmt.url.is_none() {
                crate::sabr::download_format(src.clone(), audio_fmt, &audio_tmp, Some(make_reload(url, cookies)))
                    .map_err(|e| format!("audio download failed: {}", e))?;
                done = true;
            }
        }
        if !done {
            if let Some(u) = &audio_fmt.url {
                download_bytes(u, &audio_tmp).map_err(|e| format!("audio download failed: {}", e))?;
            }
        }
    }

    // Progress update (after all streams are downloaded)
    let downloaded: f64 = video_tmp
        .metadata()
        .map(|m| m.len() as f64)
        .unwrap_or(0.0)
        + audio_tmp
            .metadata()
            .map(|m| m.len() as f64)
            .unwrap_or(0.0);
    if total > 0.0 {
        let p = (downloaded / total * 100.0).min(100.0);
        send_progress(out_tx, task_id, p);
    } else {
        send_progress(out_tx, task_id, 100.0);
    }

    // Merge / finalize
    if is_audio_only {
        // just move audio file to final path
        fs::rename(&audio_tmp, &final_path)
            .map_err(|e| format!("rename: {}", e))?;
    } else if let Some(_audio_fmt) = audio_fmt {
        // merge video + audio into mp4
        let args: Vec<&str> = vec![
            "-i",
            video_tmp.to_str().unwrap(),
            "-i",
            audio_tmp.to_str().unwrap(),
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-y",
            final_path.to_str().unwrap(),
        ];
        run_ffmpeg(&args).map_err(|e| e)?;
    } else if !is_audio_only {
        // no audio: rename video to final path
        fs::rename(&video_tmp, &final_path)
            .map_err(|e| format!("rename: {}", e))?;
    }

    // Clip in/out (simple: re-encode via -ss/-to with -c copy)
    if let (Some(st), Some(et)) = (start_time.as_deref(), end_time.as_deref()) {
        if !st.is_empty() && !et.is_empty() && st != "inf" && et != "inf" {
            let start = parse_timestamp(st).unwrap_or(0.0);
            let end = parse_timestamp(et).unwrap_or(f64::INFINITY);
            if end > start {
                let tmp_trim = final_path.with_extension("trimmed.mp4");
                let start_str = start.to_string();
                let end_str = end.to_string();
                let args: Vec<&str> = vec![
                    "-i",
                    final_path.to_str().unwrap(),
                    "-ss",
                    &start_str,
                    "-to",
                    &end_str,
                    "-c",
                    "copy",
                    "-y",
                    tmp_trim.to_str().unwrap(),
                ];
                run_ffmpeg(&args).map_err(|e| e)?;
                fs::rename(&tmp_trim, &final_path)
                    .map_err(|e| format!("rename: {}", e))?;
            }
        }
    }

    // Clean up stream temp files (renames above already moved them in the
    // no-merge paths; removing a missing path is ignored).
    let _ = fs::remove_file(&video_tmp);
    let _ = fs::remove_file(&audio_tmp);

    Ok((final_path, filename))
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn fetch_player_js(url: &str, cookies: &[(String, String)]) -> Option<String> {
    let client = Client::new();
    let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
    let mut req = client.get(url).header("User-Agent", ua);
    if !cookies.is_empty() {
        req = req.header("Cookie", cookie_header(cookies));
    }
    let html = req.send().ok()?.text().ok()?;
    // Find a base.js path like /s/player/<id>/player_ias.vflset/<lang>/base.js
    let marker = "/s/player/";
    let pos = html.find(marker)?;
    let rest = &html[pos..];
    let end = rest.find("base.js")? + "base.js".len();
    let path = &rest[..end];
    let mut req2 = client
        .get(format!("https://www.youtube.com{}", path))
        .header("User-Agent", ua);
    if !cookies.is_empty() {
        req2 = req2.header("Cookie", cookie_header(cookies));
    }
    req2.send().ok()?.text().ok()
}

#[derive(Clone, Copy)]
enum SigOp {
    Reverse,
    Slice(usize),
    Swap(usize),
}

/// Extract and apply the signature transform from player JS (best-effort,
/// covering the standard reverse/slice/swap helper objects).
fn decipher_signature(js: &str, sig: &str) -> Option<String> {
    // Locate the sig function: NAME=function(a){a=a.split("") ... }
    let split_pat = "a=a.split(\"\")";
    let mut search_from = 0usize;
    let (mut sig_body, mut obj_name) = (None::<String>, None::<String>);
    while let Some(rel) = js[search_from..].find(split_pat) {
        let at = search_from + rel;
        let body_start = at;
        let body_end_rel = js[body_start..].find("return a.join")?;
        let body = &js[body_start..body_start + body_end_rel];
        if body.len() > 2000 || body.contains("function") && body.matches('.').count() > 40 {
            search_from = at + split_pat.len();
            continue;
        }
        // Object name = identifier before the first '.' in the body.
        let dot = body.find('.')?;
        let before = &body[..dot];
        let obj = before
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
            .next()?
            .to_string();
        if obj.is_empty() {
            search_from = at + split_pat.len();
            continue;
        }
        sig_body = Some(body.to_string());
        obj_name = Some(obj);
        break;
    }
    let (body, obj) = (sig_body?, obj_name?);

    // Parse helper object entries: name:function(a[,b]){...}
    let obj_def = format!("{}={{", obj);
    let obj_at = js.find(&obj_def)?;
    let obj_region = &js[obj_at..];
    let obj_end = obj_region.find("};")?;
    let obj_region = &obj_region[..obj_end];
    let mut helps: std::collections::HashMap<String, SigOp> = std::collections::HashMap::new();
    let mut rest = obj_region;
    while let Some(fpos) = rest.find(":function(") {
        let name_start = rest[..fpos]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
            .map(|i| i + 1)
            .unwrap_or(0);
        let name = rest[name_start..fpos].to_string();
        let after = &rest[fpos..];
        let brace = after.find('{')?;
        let close = after[brace..].find('}')? + brace;
        let fbody = &after[brace..close];
        let op = if fbody.contains(".reverse()") {
            Some(SigOp::Reverse)
        } else if fbody.contains(".slice(") {
            Some(SigOp::Slice(0)) // arg supplied at call site
        } else if fbody.contains("splice") || (fbody.contains("a[0]") && fbody.contains('%')) {
            Some(SigOp::Swap(0)) // arg supplied at call site
        } else {
            None
        };
        if let Some(op) = op {
            helps.insert(name, op);
        }
        rest = &after[close..];
        if rest.is_empty() {
            break;
        }
    }
    if helps.is_empty() {
        return None;
    }

    // Collect ops in order from the sig body: obj.name(a[,N])
    let mut ops: Vec<SigOp> = Vec::new();
    let mut scan: &str = &body;
    while let Some(dot) = scan.find('.') {
        let after = &scan[dot + 1..];
        let name_end = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
            .unwrap_or(after.len());
        let name = &after[..name_end];
        if let Some(op) = helps.get(name) {
            // Optional numeric argument after ","
            let tail = &after[name_end..];
            let arg = tail
                .find(',')
                .and_then(|ci| {
                    let num_str: String = tail[ci + 1..]
                        .trim_start()
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect();
                    num_str.parse::<usize>().ok()
                })
                .unwrap_or(0);
            ops.push(match op {
                SigOp::Reverse => SigOp::Reverse,
                SigOp::Slice(_) => SigOp::Slice(arg),
                SigOp::Swap(_) => SigOp::Swap(arg),
            });
        }
        scan = after;
    }
    if ops.is_empty() || ops.len() > 16 {
        return None;
    }

    let mut chars: Vec<char> = sig.chars().collect();
    for op in ops {
        match op {
            SigOp::Reverse => chars.reverse(),
            SigOp::Slice(n) => {
                if n < chars.len() {
                    chars.drain(..n);
                }
            }
            SigOp::Swap(n) => {
                if !chars.is_empty() {
                    let idx = n % chars.len();
                    chars.swap(0, idx);
                }
            }
        }
    }
    if chars.is_empty() {
        None
    } else {
        Some(chars.into_iter().collect())
    }
}

fn decipher_format_url(cipher: &str, js: &str) -> Option<String> {
    let mut base: Option<String> = None;
    let mut s_val: Option<String> = None;
    let mut sp: Option<String> = None;
    for part in cipher.split('&') {
        if let Some(eq) = part.find('=') {
            match &part[..eq] {
                "url" => base = Some(pct_decode(&part[eq + 1..])),
                "s" => s_val = Some(pct_decode(&part[eq + 1..])),
                "sp" => sp = Some(pct_decode(&part[eq + 1..])),
                _ => {}
            }
        }
    }
    let base = base?;
    let s_val = s_val?;
    let signed = decipher_signature(js, &s_val)?;
    let param = sp.unwrap_or_else(|| "sig".to_string());
    let sep = if base.contains('?') { "&" } else { "?" };
    Some(format!("{}{}{}={}", base, sep, param, signed))
}

fn download_bytes(url: &str, dest: &std::path::Path) -> Result<usize, String> {
    download_bytes_retry(url, dest, 3)
}

fn download_bytes_retry(url: &str, dest: &std::path::Path, attempts: u32) -> Result<usize, String> {
    match download_bytes_chunks(url, dest) {
        Ok(n) => Ok(n),
        Err(e) => {
            if attempts <= 1 {
                Err(e)
            } else {
                std::thread::sleep(std::time::Duration::from_secs(2));
                download_bytes_retry(url, dest, attempts - 1)
            }
        }
    }
}

fn download_bytes_chunks(url: &str, dest: &std::path::Path) -> Result<usize, String> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let client = Client::new();
    // 8 MiB bounded ranges measured fastest; larger ranges get throttled.
    const CHUNK: u64 = 8 * 1024 * 1024;
    // Resumable: append to any partial file from a previous attempt.
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(dest)
        .map_err(|e| format!("Write error: {}", e))?;
    let mut written: u64 = file.metadata().map(|m| m.len()).unwrap_or(0);
    file.seek(SeekFrom::Start(written)).map_err(|e| format!("Write error: {}", e))?;
    let mut total: Option<u64> = None;
    loop {
        if let Some(t) = total {
            if written >= t {
                break;
            }
        }
        let end = written + CHUNK - 1;
        let mut last_err = String::new();
        let mut chunk_done = false;
        let mut chunk_bytes: u64 = 0;
        for attempt in 0..3 {
            let resp = client
                .get(url)
                .header("Range", format!("bytes={}-{}", written, end))
                .send();
            let mut resp = match resp {
                Ok(r) => r,
                Err(e) => {
                    last_err = format!("HTTP error: {}", e);
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    continue;
                }
            };
            if !resp.status().is_success() {
                // 416 = range not satisfiable: already at/past EOF.
                if resp.status().as_u16() == 416 && written > 0 {
                    chunk_done = true;
                    break;
                }
                last_err = format!("HTTP status: {}", resp.status());
                std::thread::sleep(std::time::Duration::from_secs(1));
                continue;
            }
            if resp.status().as_u16() == 200 && written > 0 {
                // Server ignored Range on a resume: restart from scratch.
                file.set_len(0).map_err(|e| format!("Write error: {}", e))?;
                file.seek(SeekFrom::Start(0)).map_err(|e| format!("Write error: {}", e))?;
                written = 0;
            }
            if total.is_none() {
                if let Some(cr) = resp.headers().get("content-range").and_then(|v| v.to_str().ok()) {
                    if let Some(t) = cr.rsplit('/').next() {
                        total = t.parse::<u64>().ok();
                    }
                }
            }
            if total.is_none() {
                if let Some(cl) = resp.headers().get("content-length") {
                    if let Ok(cl) = cl.to_str().unwrap_or("").parse::<u64>() {
                        total = Some(cl);
                    }
                }
            }
            let mut buf = vec![0u8; CHUNK as usize];
            let n = resp
                .copy_to(&mut buf)
                .map_err(|e| format!("Read error: {}", e))?;
            if n == 0 {
                chunk_done = true;
                break;
            }
            file.seek(SeekFrom::Current(0)).map_err(|e| format!("Write error: {}", e))?;
            file.write_all(&buf[..n as usize]).map_err(|e| format!("Write error: {}", e))?;
            chunk_bytes += n as u64;
            written += n as u64;
            chunk_done = true;
            break;
        }
        if chunk_done {
            break;
        }
        if last_err.is_empty() {
            return Err("Unknown download error".to_string());
        }
    }
    Ok(written as usize)
}
