//! Ultra-lightweight embedded Web Control Panel (`tiny_http`) on 127.0.0.1.
//!
//! Features:
//! - Non-blocking multi-threaded request dispatch (uploads never freeze live preview)
//! - Direct browser file upload (`POST /api/upload?name=...`) + Drag & Drop
//! - Built-in library of TRCC themes & uploaded media (`GET /api/library`)
//! - Live 320x240 LCD preview (`GET /api/preview.bmp`) and real-time sensor telemetry

use crate::config::{clean_path_str, AppConfig, FitMode, OverlayStyle};
use crate::logger::{log_err, log_info, read_recent_logs};
use crate::overlay::encode_preview_bmp;
use crate::protocol::RGB888_LEN;
use crate::sensors::SensorSnapshot;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const MAX_UPLOAD_BYTES: u64 = 150 * 1024 * 1024; // 150 MB

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub struct WebState {
    pub config: Arc<RwLock<AppConfig>>,
    pub config_dirty: Arc<AtomicBool>,
    pub sensors: Arc<RwLock<SensorSnapshot>>,
    pub last_canvas: Arc<RwLock<Box<[u8; RGB888_LEN]>>>,
    pub last_preview_ts: Arc<AtomicU64>,
    pub device_status: Arc<RwLock<String>>,
    pub media_error: Arc<RwLock<Option<String>>>,
    pub last_frame_ms: Arc<AtomicU64>,
    pub running: Arc<AtomicBool>,
}

#[derive(Serialize)]
struct StatusDto {
    version: &'static str,
    device: String,
    media_error: Option<String>,
    frame_ms: u64,
    config: AppConfig,
    sensors: SensorSnapshot,
}

#[derive(Serialize)]
struct LibraryItem {
    name: String,
    kind: String,
    path: String,
    deletable: bool,
}

#[derive(Deserialize)]
struct UpdateDto {
    media_path: Option<String>,
    mask_path: Option<String>,
    fit_mode: Option<FitMode>,
    fps: Option<u32>,
    brightness: Option<u8>,
    rotation: Option<u16>,
    overlay: Option<OverlayStyle>,
    sensor_interval_ms: Option<u64>,
}

#[derive(Deserialize)]
struct DeleteDto {
    path: String,
}

pub fn spawn_web_server(port: u16, state: Arc<WebState>) -> Option<std::thread::JoinHandle<()>> {
    if port == 0 {
        return None;
    }
    let addr = format!("127.0.0.1:{port}");
    let server = match Server::http(&addr) {
        Ok(s) => s,
        Err(e) => {
            log_err(&format!("[webui] Failed to bind {addr}: {e}"));
            return None;
        }
    };
    log_info(&format!("[webui] Control panel listening on http://{addr}"));

    Some(std::thread::spawn(move || {
        while state.running.load(Ordering::Relaxed) {
            let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(250)) else {
                continue;
            };
            let st = Arc::clone(&state);
            // Spawn per-request handler so large uploads never stall preview/status polling
            let _ = std::thread::Builder::new()
                .name("webui-req".to_string())
                .spawn(move || handle_request(req, &st));
        }
    }))
}

fn handle_request(mut req: Request, state: &WebState) {
    let full_url = req.url().to_string();
    let (path, query) = match full_url.split_once('?') {
        Some((p, q)) => (p, q),
        None => (full_url.as_str(), ""),
    };

    match (req.method(), path) {
        (&Method::Get, "/") => {
            let resp = Response::from_string(INDEX_HTML)
                .with_header(Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap())
                .with_header(Header::from_bytes("Cache-Control", "no-store").unwrap());
            let _ = req.respond(resp);
        }
        (&Method::Get, "/api/status") => {
            let dto = StatusDto {
                version: env!("CARGO_PKG_VERSION"),
                device: state
                    .device_status
                    .read()
                    .map(|s| s.clone())
                    .unwrap_or_default(),
                media_error: state.media_error.read().ok().and_then(|e| e.clone()),
                frame_ms: state.last_frame_ms.load(Ordering::Relaxed),
                config: state
                    .config
                    .read()
                    .map(|c| c.clone())
                    .unwrap_or_default(),
                sensors: state
                    .sensors
                    .read()
                    .map(|s| s.clone())
                    .unwrap_or_default(),
            };
            respond_json(req, 200, &dto);
        }
        (&Method::Get, "/api/preview.bmp") => {
            state
                .last_preview_ts
                .store(now_unix_secs(), Ordering::Relaxed);
            let bmp = state
                .last_canvas
                .read()
                .map(|c| encode_preview_bmp(&c))
                .unwrap_or_default();
            let resp = Response::from_data(bmp)
                .with_header(Header::from_bytes("Content-Type", "image/bmp").unwrap())
                .with_header(Header::from_bytes("Cache-Control", "no-store").unwrap());
            let _ = req.respond(resp);
        }
        (&Method::Get, "/api/logs") => {
            let lines = read_recent_logs(80);
            respond_json(req, 200, &serde_json::json!({ "lines": lines }));
        }
        (&Method::Get, "/api/library") => {
            let items = scan_library();
            respond_json(req, 200, &serde_json::json!({ "items": items }));
        }
        (&Method::Post, "/api/config") => {
            let mut body = String::new();
            let _ = req.as_reader().take(1024 * 1024).read_to_string(&mut body);
            match serde_json::from_str::<UpdateDto>(&body) {
                Ok(upd) => {
                    if let Ok(mut cfg) = state.config.write() {
                        if let Some(v) = upd.media_path {
                            cfg.media_path = clean_path_str(&v);
                        }
                        if let Some(v) = upd.mask_path {
                            cfg.mask_path = clean_path_str(&v);
                        }
                        if let Some(v) = upd.fit_mode {
                            cfg.fit_mode = v;
                        }
                        if let Some(v) = upd.fps {
                            cfg.fps = v.clamp(1, 30);
                        }
                        if let Some(v) = upd.brightness {
                            cfg.brightness = v.clamp(5, 100);
                        }
                        if let Some(v) = upd.rotation {
                            cfg.rotation = match v % 360 {
                                90 => 90,
                                180 => 180,
                                270 => 270,
                                _ => 0,
                            };
                        }
                        if let Some(v) = upd.overlay {
                            cfg.overlay = v;
                        }
                        if let Some(v) = upd.sensor_interval_ms {
                            cfg.sensor_interval_ms = v.clamp(250, 10_000);
                        }
                        if let Err(e) = cfg.save() {
                            respond_json(req, 500, &serde_json::json!({ "ok": false, "error": e }));
                            return;
                        }
                    }
                    state.config_dirty.store(true, Ordering::SeqCst);
                    respond_json(req, 200, &serde_json::json!({ "ok": true }));
                }
                Err(e) => {
                    respond_json(
                        req,
                        400,
                        &serde_json::json!({ "ok": false, "error": format!("JSON không hợp lệ: {e}") }),
                    );
                }
            }
        }
        (&Method::Post, "/api/upload") => {
            let raw_name = extract_query_param(query, "name")
                .map(|s| percent_decode(&s))
                .unwrap_or_else(|| "upload.png".to_string());
            let safe_name = sanitize_filename(&raw_name);
            let media_dir = AppConfig::media_dir();
            let dest = media_dir.join(&safe_name);

            let mut file = match std::fs::File::create(&dest) {
                Ok(f) => f,
                Err(e) => {
                    respond_json(
                        req,
                        500,
                        &serde_json::json!({ "ok": false, "error": format!("Không tạo được file: {e}") }),
                    );
                    return;
                }
            };

            let copied = std::io::copy(&mut req.as_reader().take(MAX_UPLOAD_BYTES + 1), &mut file);
            match copied {
                Ok(0) => {
                    let _ = std::fs::remove_file(&dest);
                    respond_json(
                        req,
                        400,
                        &serde_json::json!({ "ok": false, "error": "File tải lên bị rỗng (0 byte)" }),
                    );
                }
                Ok(n) if n > MAX_UPLOAD_BYTES => {
                    drop(file);
                    let _ = std::fs::remove_file(&dest);
                    respond_json(
                        req,
                        413,
                        &serde_json::json!({ "ok": false, "error": "File vượt quá giới hạn 150 MB" }),
                    );
                }
                Ok(bytes) => {
                    drop(file);
                    let dest_str = dest.to_string_lossy().into_owned();
                    if let Ok(mut cfg) = state.config.write() {
                        cfg.media_path = dest_str.clone();
                        let _ = cfg.save();
                    }
                    state.config_dirty.store(true, Ordering::SeqCst);
                    respond_json(
                        req,
                        200,
                        &serde_json::json!({
                            "ok": true,
                            "name": safe_name,
                            "path": dest_str,
                            "bytes": bytes
                        }),
                    );
                }
                Err(e) => {
                    drop(file);
                    let _ = std::fs::remove_file(&dest);
                    respond_json(
                        req,
                        500,
                        &serde_json::json!({ "ok": false, "error": format!("Lỗi ghi file: {e}") }),
                    );
                }
            }
        }
        (&Method::Post, "/api/library/delete") => {
            let mut body = String::new();
            let _ = req.as_reader().take(64 * 1024).read_to_string(&mut body);
            let Ok(del) = serde_json::from_str::<DeleteDto>(&body) else {
                respond_json(req, 400, &serde_json::json!({ "ok": false, "error": "Invalid JSON" }));
                return;
            };
            let allowed_dir = std::fs::canonicalize(AppConfig::media_dir()).ok();
            let target = std::fs::canonicalize(&del.path).ok();
            match (allowed_dir, target) {
                (Some(dir), Some(t)) if t.starts_with(&dir) && t.is_file() => {
                    if let Err(e) = std::fs::remove_file(&t) {
                        respond_json(
                            req,
                            500,
                            &serde_json::json!({ "ok": false, "error": format!("Không xóa được: {e}") }),
                        );
                    } else {
                        // If deleting the active media, fall back to gradient
                        if let Ok(mut cfg) = state.config.write() {
                            if std::fs::canonicalize(&cfg.media_path).ok().as_ref() == Some(&t)
                                || cfg.media_path == del.path
                            {
                                cfg.media_path.clear();
                                let _ = cfg.save();
                                state.config_dirty.store(true, Ordering::SeqCst);
                            }
                        }
                        respond_json(req, 200, &serde_json::json!({ "ok": true }));
                    }
                }
                _ => {
                    respond_json(
                        req,
                        403,
                        &serde_json::json!({ "ok": false, "error": "Chỉ được xóa file trong thư mục media đã tải lên" }),
                    );
                }
            }
        }
        _ => {
            let _ = req.respond(Response::from_string("Not Found").with_status_code(StatusCode(404)));
        }
    }
}

fn respond_json<T: Serialize>(req: Request, status: u16, val: &T) {
    let body = serde_json::to_string(val).unwrap_or_else(|_| "{}".to_string());
    let resp = Response::from_string(body)
        .with_status_code(StatusCode(status))
        .with_header(Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap())
        .with_header(Header::from_bytes("Cache-Control", "no-store").unwrap());
    let _ = req.respond(resp);
}

fn scan_library() -> Vec<LibraryItem> {
    let mut items = Vec::new();

    // 1. User-uploaded media in %APPDATA%\trcc-warframe-rs\media
    let media_dir = AppConfig::media_dir();
    if let Ok(entries) = std::fs::read_dir(&media_dir) {
        let mut uploaded: Vec<_> = entries.filter_map(|e| e.ok()).collect();
        uploaded.sort_by_key(|e| e.file_name());
        for entry in uploaded {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let kind = match ext.as_str() {
                "mp4" | "webm" | "mkv" | "mov" | "avi" | "m4v" => "video",
                "gif" => "gif",
                _ => "image",
            };
            items.push(LibraryItem {
                name,
                kind: kind.to_string(),
                path: p.to_string_lossy().into_owned(),
                deletable: true,
            });
        }
    }

    // 2. Existing TRCC 320x240 themes
    if let Ok(appdata) = std::env::var("APPDATA") {
        let themes_dir = PathBuf::from(appdata)
            .join("trcc")
            .join("data")
            .join("theme320240");
        if let Ok(entries) = std::fs::read_dir(&themes_dir) {
            let mut dirs: Vec<_> = entries
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .collect();
            dirs.sort_by_key(|e| e.file_name());
            for d in dirs {
                let p = d.path();
                if p.join("00.png").exists() || p.join("Theme.png").exists() {
                    items.push(LibraryItem {
                        name: format!("TRCC {}", d.file_name().to_string_lossy()),
                        kind: "theme".to_string(),
                        path: p.to_string_lossy().into_owned(),
                        deletable: false,
                    });
                }
            }
        }
    }

    items
}

fn extract_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn sanitize_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("upload.png")
        .trim();
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .collect();
    let cleaned = cleaned.trim_matches('.').trim();
    if cleaned.is_empty() {
        "upload.png".to_string()
    } else {
        cleaned.to_string()
    }
}

const INDEX_HTML: &str = r#"<!DOCTYPE html>
<html lang="vi">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>TRCC Warframe RS — Ultra-Light LCD Controller</title>
<style>
  :root { --bg:#0b1120; --card:#131c31; --accent:#38bdf8; --ok:#4ade80; --err:#f87171; --text:#e2e8f0; --muted:#94a3b8; }
  * { box-sizing:border-box; font-family:'Segoe UI',system-ui,sans-serif; }
  body { margin:0; background:var(--bg); color:var(--text); padding:20px; }
  .wrap { max-width:900px; margin:0 auto; display:grid; gap:16px; }
  header { display:flex; justify-content:space-between; align-items:center; flex-wrap:wrap; gap:10px; }
  h1 { margin:0; font-size:20px; color:#f8fafc; }
  .badges { display:flex; gap:8px; flex-wrap:wrap; align-items:center; }
  .badge { background:#1e293b; border:1px solid #334155; padding:5px 11px; border-radius:99px; font-size:12px; color:var(--ok); }
  .badge.info { color:var(--accent); }
  .grid { display:grid; grid-template-columns:352px 1fr; gap:16px; align-items:start; }
  @media(max-width:780px){ .grid{ grid-template-columns:1fr; } }
  .card { background:var(--card); border:1px solid #1e293b; border-radius:14px; padding:16px; }
  .preview-box { width:320px; height:240px; border-radius:10px; overflow:hidden; border:2px solid #334155; background:#000; margin:0 auto; }
  .preview-box img { width:320px; height:240px; display:block; }
  .stats { display:grid; grid-template-columns:repeat(3,1fr); gap:8px; margin-top:12px; text-align:center; }
  .stat { background:#0f172a; padding:9px 6px; border-radius:10px; }
  .stat b { display:block; font-size:15px; margin-top:2px; color:#f8fafc; }
  .stat span { font-size:11px; color:var(--muted); }
  .dropzone { border:2px dashed #334155; border-radius:10px; padding:14px; text-align:center; background:#0f172a; cursor:pointer; transition:.15s; margin-top:4px; }
  .dropzone:hover, .dropzone.drag { border-color:var(--accent); background:#11223a; }
  .dropzone b { color:var(--accent); font-size:14px; }
  .dropzone small { display:block; color:var(--muted); margin-top:4px; font-size:12px; }
  label { display:block; font-size:11px; color:var(--muted); margin:12px 0 6px; text-transform:uppercase; letter-spacing:.05em; }
  input[type=text], select { width:100%; background:#0f172a; color:var(--text); border:1px solid #334155; border-radius:8px; padding:8px 10px; font-size:13px; }
  input[type=range] { width:100%; accent-color:var(--accent); }
  .row { display:flex; gap:8px; align-items:center; }
  button { background:var(--accent); color:#082f49; border:none; border-radius:8px; padding:8px 13px; font-weight:600; cursor:pointer; font-size:13px; }
  button.sec { background:#1e293b; color:var(--text); border:1px solid #334155; }
  button:hover { opacity:.9; }
  .chips { display:flex; gap:6px; flex-wrap:wrap; }
  .chip { background:#0f172a; color:var(--text); border:1px solid #334155; padding:6px 11px; border-radius:8px; cursor:pointer; font-size:12px; display:inline-flex; align-items:center; gap:6px; }
  .chip.active { background:var(--accent); color:#082f49; border-color:var(--accent); font-weight:600; }
  .chip .x { color:var(--err); font-weight:700; padding:0 2px; }
  .hint { font-size:12px; color:var(--muted); margin-top:10px; line-height:1.45; }
  .toast { padding:9px 12px; border-radius:8px; font-size:13px; display:none; margin-top:10px; }
  .toast.ok { display:block; background:#052e16; border:1px solid #166534; color:#86efac; }
  .toast.err { display:block; background:#450a0a; border:1px solid #991b1b; color:#fca5a5; }
</style>
</head>
<body>
<div class="wrap">
  <header>
    <h1>TRCC Warframe RS <span id="ver" style="font-weight:400;color:#64748b;font-size:13px">0416:5302 · 320×240</span></h1>
    <div class="badges">
      <div id="usb-ms" class="badge info">USB: -- ms</div>
      <div id="dev" class="badge">Connecting...</div>
    </div>
  </header>

  <div class="grid">
    <div class="card">
      <div class="preview-box"><img id="prev" src="/api/preview.bmp" alt="LCD Preview" /></div>
      <div class="stats">
        <div class="stat"><span>CPU</span><b id="s-cpu">--</b></div>
        <div class="stat"><span>GPU</span><b id="s-gpu">--</b></div>
        <div class="stat"><span>RAM</span><b id="s-ram">--</b></div>
      </div>
      <div id="temp-hint" class="hint"></div>
      <div id="media-err" class="toast"></div>
    </div>

    <div class="card">
      <label style="margin-top:0">Tải ảnh / GIF / Video lên LCD</label>
      <input id="file-input" type="file" accept="image/*,video/*,.gif,.mp4,.webm,.mkv,.mov,.avi,.webp" style="display:none" />
      <div id="dropzone" class="dropzone" onclick="document.getElementById('file-input').click()">
        <b>+ Chọn ảnh, GIF hoặc Video (MP4/WebM) từ máy</b>
        <small>hoặc kéo thả file trực tiếp vào đây (tối đa 150 MB)</small>
      </div>

      <label>Thư viện nhanh (Theme có sẵn & File đã tải lên)</label>
      <div id="library" class="chips"><span class="hint" style="margin:0">Đang tải...</span></div>

      <label>Hoặc nhập đường dẫn trực tiếp (Ảnh / GIF / Video / Thư mục Theme)</label>
      <div class="row">
        <input id="media" type="text" placeholder="Để trống = nền tối gradient" />
        <button class="sec" onclick="save()">Áp dụng</button>
      </div>

      <label>Kiểu Overlay thông số</label>
      <div class="chips" id="ov-chips">
        <div class="chip" data-v="dashboard">Dashboard</div>
        <div class="chip" data-v="minimal">Minimal</div>
        <div class="chip" data-v="cyber">Cyber</div>
        <div class="chip" data-v="off">Tắt (Chỉ nền)</div>
      </div>

      <label>Độ sáng: <span id="br-val">100</span>%</label>
      <input id="br" type="range" min="5" max="100" value="100" oninput="document.getElementById('br-val').textContent=this.value" onchange="save()" />

      <div class="row" style="margin-top:4px">
        <div style="flex:1">
          <label>Xoay màn hình</label>
          <select id="rot" onchange="save()">
            <option value="0">0°</option>
            <option value="90">90°</option>
            <option value="180">180°</option>
            <option value="270">270°</option>
          </select>
        </div>
        <div style="flex:1">
          <label>Tỉ lệ khung</label>
          <select id="fit" onchange="save()">
            <option value="cover">Cover (lấp đầy)</option>
            <option value="contain">Contain (giữ nguyên)</option>
          </select>
        </div>
        <div style="flex:1">
          <label>Video FPS</label>
          <select id="fps" onchange="save()">
            <option value="10">10 FPS</option>
            <option value="15">15 FPS</option>
            <option value="20">20 FPS</option>
            <option value="24">24 FPS</option>
            <option value="30">30 FPS</option>
          </select>
        </div>
      </div>

      <div class="row" style="margin-top:14px">
        <button onclick="save()">Lưu cấu hình</button>
        <button class="sec" onclick="document.getElementById('media').value=''; save()">Về nền tối mặc định</button>
      </div>
      <div id="toast" class="toast"></div>
    </div>
  </div>
</div>

<script>
let currentOverlay = 'dashboard';
let activeMediaPath = '';
let initialized = false;
let polling = false;

function showToast(msg, isErr) {
  const t = document.getElementById('toast');
  t.textContent = msg;
  t.className = 'toast ' + (isErr ? 'err' : 'ok');
  clearTimeout(t._timer);
  if (!isErr) t._timer = setTimeout(() => { t.className = 'toast'; }, 2600);
}

document.querySelectorAll('#ov-chips .chip').forEach(el => {
  el.onclick = () => {
    currentOverlay = el.dataset.v;
    syncChips();
    save();
  };
});

function syncChips() {
  document.querySelectorAll('#ov-chips .chip').forEach(el => {
    el.classList.toggle('active', el.dataset.v === currentOverlay);
  });
}

// Direct browser upload (never freezes server or opens hidden OS dialogs)
const fileInput = document.getElementById('file-input');
fileInput.onchange = () => {
  if (fileInput.files && fileInput.files[0]) {
    uploadFile(fileInput.files[0]);
    fileInput.value = '';
  }
};

const dz = document.getElementById('dropzone');
dz.ondragover = (e) => { e.preventDefault(); dz.classList.add('drag'); };
dz.ondragleave = () => dz.classList.remove('drag');
dz.ondrop = (e) => {
  e.preventDefault();
  dz.classList.remove('drag');
  if (e.dataTransfer.files && e.dataTransfer.files[0]) {
    uploadFile(e.dataTransfer.files[0]);
  }
};

async function uploadFile(file) {
  showToast(`Đang tải lên "${file.name}" (${(file.size/1048576).toFixed(2)} MB)...`, false);
  try {
    const r = await fetch('/api/upload?name=' + encodeURIComponent(file.name), {
      method: 'POST',
      body: file
    });
    const d = await r.json();
    if (!r.ok || !d.ok) {
      showToast(d.error || 'Tải file thất bại', true);
      return;
    }
    document.getElementById('media').value = d.path;
    activeMediaPath = d.path;
    showToast(`Đã áp dụng "${d.name}" lên màn hình!`, false);
    loadLibrary();
    setTimeout(() => { document.getElementById('prev').src = '/api/preview.bmp?t=' + Date.now(); }, 300);
  } catch (e) {
    showToast('Lỗi kết nối khi tải file: ' + e, true);
  }
}

async function loadLibrary() {
  try {
    const r = await fetch('/api/library');
    const d = await r.json();
    const box = document.getElementById('library');
    box.innerHTML = '';
    if (!d.items || d.items.length === 0) {
      box.innerHTML = '<span class="hint" style="margin:0">Chưa có file nào. Hãy tải ảnh/GIF/MP4 ở trên!</span>';
      return;
    }
    for (const item of d.items) {
      const el = document.createElement('div');
      el.className = 'chip' + (item.path === activeMediaPath ? ' active' : '');
      const icon = item.kind === 'video' ? '🎬 ' : item.kind === 'gif' ? '🎞 ' : item.kind === 'theme' ? '🎨 ' : '🖼 ';
      const span = document.createElement('span');
      span.textContent = icon + item.name;
      el.appendChild(span);
      el.onclick = () => {
        document.getElementById('media').value = item.path;
        activeMediaPath = item.path;
        save();
        loadLibrary();
      };
      if (item.deletable) {
        const x = document.createElement('span');
        x.className = 'x';
        x.textContent = '×';
        x.title = 'Xóa file này';
        x.onclick = async (ev) => {
          ev.stopPropagation();
          await fetch('/api/library/delete', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ path: item.path })
          });
          loadLibrary();
          showToast('Đã xóa ' + item.name, false);
        };
        el.appendChild(x);
      }
      box.appendChild(el);
    }
  } catch {}
}

async function poll() {
  if (polling) return;
  polling = true;
  try {
    const r = await fetch('/api/status');
    const d = await r.json();
    document.getElementById('dev').textContent = d.device;
    if (d.version) document.getElementById('ver').textContent = `v${d.version} · 0416:5302 · 320×240`;
    document.getElementById('usb-ms').textContent = `USB: ${d.frame_ms} ms/frame`;

    const s = d.sensors;
    const cpuT = s.cpu_temp_c != null ? `${Math.round(s.cpu_temp_c)}°C · ` : '';
    document.getElementById('s-cpu').textContent = `${cpuT}${Math.round(s.cpu_usage)}%`;
    const gpuT = s.gpu_temp_c != null ? `${Math.round(s.gpu_temp_c)}°C` : '--';
    const gpuU = s.gpu_usage != null ? ` · ${Math.round(s.gpu_usage)}%` : '';
    document.getElementById('s-gpu').textContent = `${gpuT}${gpuU}`;
    document.getElementById('s-ram').textContent = `${s.ram_used_gb.toFixed(1)}/${Math.round(s.ram_total_gb)}G`;

    document.getElementById('temp-hint').textContent = s.cpu_temp_c == null
      ? 'Mẹo: Chạy quyền Administrator (PawnIO) hoặc bật HWiNFO64 để đọc nhiệt độ CPU Intel.'
      : `Nguồn nhiệt CPU: ${s.cpu_temp_source}`;

    const errBox = document.getElementById('media-err');
    if (d.media_error) {
      errBox.textContent = 'Lỗi media: ' + d.media_error;
      errBox.className = 'toast err';
    } else {
      errBox.className = 'toast';
    }

    if (!initialized) {
      initialized = true;
      activeMediaPath = d.config.media_path || '';
      document.getElementById('media').value = activeMediaPath;
      document.getElementById('br').value = d.config.brightness;
      document.getElementById('br-val').textContent = d.config.brightness;
      document.getElementById('rot').value = d.config.rotation;
      document.getElementById('fit').value = d.config.fit_mode;
      document.getElementById('fps').value = d.config.fps;
      currentOverlay = d.config.overlay;
      syncChips();
      loadLibrary();
    }
    document.getElementById('prev').src = '/api/preview.bmp?t=' + Date.now();
  } catch {
    document.getElementById('dev').textContent = 'Mất kết nối daemon...';
  } finally {
    polling = false;
  }
}

async function save() {
  const mediaVal = document.getElementById('media').value;
  activeMediaPath = mediaVal;
  try {
    const r = await fetch('/api/config', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        media_path: mediaVal,
        brightness: parseInt(document.getElementById('br').value, 10),
        rotation: parseInt(document.getElementById('rot').value, 10),
        fit_mode: document.getElementById('fit').value,
        fps: parseInt(document.getElementById('fps').value, 10),
        overlay: currentOverlay
      })
    });
    const d = await r.json();
    if (!r.ok || !d.ok) {
      showToast(d.error || 'Lưu cấu hình thất bại', true);
    } else {
      showToast('Đã áp dụng cấu hình!', false);
      setTimeout(() => { document.getElementById('prev').src = '/api/preview.bmp?t=' + Date.now(); }, 250);
    }
  } catch (e) {
    showToast('Lỗi lưu cấu hình: ' + e, true);
  }
}

poll();
setInterval(poll, 1000);
</script>
</body>
</html>
"#;
