//! `trcc-warframe-rs`: Ultra-lightweight Rust controller & system tray daemon
//! for Thermalright Frozen Warframe SE (`0416:5302`, 320x240 RGB565).
//!
//! v0.3.0:
//! - Async 16-URB USB bulk pipeline + elevated thread priority + 1ms timer during playback
//! - Zero-CPU pre-encoded GIF/WebP frame cache when overlay is off
//! - Animated WebP support + rolling `trcc.log` + panic recovery
//! - `--data-dir <path>` for pre-login Windows Boot Task (runs as SYSTEM before login!)
//! - Smart Tray Remote mode: if the Boot Daemon is already running on :18420,
//!   launching the tray icon connects remotely instead of conflicting over WinUSB.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod logger;
mod media;
mod overlay;
mod protocol;
mod sensors;
mod webui;

use config::{clean_path_str, set_data_dir, AppConfig, FitMode, OverlayStyle};
use libloading::Library;
use logger::{init_logging, log_err, log_info};
use media::MediaSource;
use overlay::OverlayRenderer;
use protocol::{encode_frame_into, SendError, WarframeLcd, FRAME_PACKET_LEN, RGB888_LEN};
use sensors::{spawn_sensor_thread, SensorSnapshot};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButton, TrayIconBuilder, TrayIconEvent};
use webui::{now_unix_secs, spawn_web_server, WebState};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut headless = false;
    let mut watchdog = false;
    let mut once = false;
    let mut cli_data_dir: Option<String> = None;
    let mut cli_media: Option<String> = None;
    let mut cli_overlay: Option<OverlayStyle> = None;
    let mut cli_brightness: Option<u8> = None;
    let mut cli_rotation: Option<u16> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--headless" => headless = true,
            "--watchdog" => {
                watchdog = true;
                headless = true;
            }
            "--once" => {
                once = true;
                headless = true;
            }
            "--data-dir" if i + 1 < args.len() => {
                i += 1;
                let dir = clean_path_str(&args[i]);
                if !dir.is_empty() {
                    cli_data_dir = Some(dir.clone());
                    set_data_dir(PathBuf::from(dir));
                }
            }
            "--media" if i + 1 < args.len() => {
                i += 1;
                cli_media = Some(clean_path_str(&args[i]));
            }
            "--overlay" if i + 1 < args.len() => {
                i += 1;
                cli_overlay = Some(OverlayStyle::from_str_loose(&args[i]));
            }
            "--brightness" if i + 1 < args.len() => {
                i += 1;
                cli_brightness = args[i].parse::<u8>().ok();
            }
            "--rotation" if i + 1 < args.len() => {
                i += 1;
                cli_rotation = args[i].parse::<u16>().ok();
            }
            "--help" | "-h" => {
                println!(
                    "trcc-warframe-rs v{} — Ultra-lightweight Rust controller for Frozen Warframe SE (0416:5302)\n\n\
                     Options:\n\
                       --headless             Run without system tray icon (for Boot Task / service)\n\
                       --data-dir <dir>       Custom config/media/log directory\n\
                       --once                 Connect, render & send 1 frame, then exit\n\
                       --media <path>         Image / GIF / WebP / MP4 / TRCC Theme folder\n\
                       --overlay <style>      dashboard | minimal | cyber | off\n\
                       --brightness <5..100>  Screen brightness percentage\n\
                       --rotation <0|90|180|270>\n",
                    env!("CARGO_PKG_VERSION")
                );
                return;
            }
            _ => {}
        }
        i += 1;
    }

    init_logging();

    // Supervising watchdog mode (used by Boot Task): spawns a `--headless` child process
    // and automatically respawns it in 3 seconds if a Windows/USB driver fault ever kills it.
    if watchdog {
        configure_realtime_process_qos();
        run_watchdog(cli_data_dir.as_deref());
        return;
    }

    configure_realtime_process_qos();

    log_info(&format!(
        "Starting trcc-warframe-rs v{} (headless={}, data_dir={})",
        env!("CARGO_PKG_VERSION"),
        headless,
        AppConfig::app_dir().display()
    ));

    let mut cfg = AppConfig::load();
    if let Some(m) = cli_media {
        cfg.media_path = m;
    }
    if let Some(o) = cli_overlay {
        cfg.overlay = o;
    }
    if let Some(b) = cli_brightness {
        cfg.brightness = b.clamp(5, 100);
    }
    if let Some(r) = cli_rotation {
        cfg.rotation = r % 360;
    }

    let web_port = if once { 0 } else { cfg.web_port };

    // If launched with UI/Tray while the pre-login Boot Daemon is ALREADY running on web_port,
    // act as a lightweight Tray Remote controlling the Boot Daemon instead of fighting over WinUSB!
    if !headless && !once && web_port > 0 && is_daemon_alive(web_port) {
        log_info(&format!(
            "Existing daemon detected on 127.0.0.1:{web_port} — starting in Tray Remote mode"
        ));
        let running = Arc::new(AtomicBool::new(true));
        run_tray_loop(None, None, running, web_port);
        return;
    }

    let sensor_interval = Arc::new(AtomicU64::new(cfg.sensor_interval_ms));
    let config = Arc::new(RwLock::new(cfg));
    let config_dirty = Arc::new(AtomicBool::new(true));
    let sensors = Arc::new(RwLock::new(SensorSnapshot::default()));
    let last_canvas = Arc::new(RwLock::new(Box::new([0u8; RGB888_LEN])));
    let last_preview_ts = Arc::new(AtomicU64::new(now_unix_secs()));
    let device_status = Arc::new(RwLock::new("Searching 0416:5302...".to_string()));
    let media_error = Arc::new(RwLock::new(None));
    let last_frame_ms = Arc::new(AtomicU64::new(0));
    let running = Arc::new(AtomicBool::new(true));

    {
        let running = Arc::clone(&running);
        let _ = ctrlc::set_handler(move || {
            log_info("Received Ctrl+C / stop signal");
            running.store(false, Ordering::SeqCst);
        });
    }

    let sensor_handle = spawn_sensor_thread(
        Arc::clone(&sensors),
        Arc::clone(&sensor_interval),
        Arc::clone(&running),
    );
    if once {
        std::thread::sleep(Duration::from_millis(350));
    }

    let web_state = Arc::new(WebState {
        config: Arc::clone(&config),
        config_dirty: Arc::clone(&config_dirty),
        sensors: Arc::clone(&sensors),
        last_canvas: Arc::clone(&last_canvas),
        last_preview_ts: Arc::clone(&last_preview_ts),
        device_status: Arc::clone(&device_status),
        media_error: Arc::clone(&media_error),
        last_frame_ms: Arc::clone(&last_frame_ms),
        running: Arc::clone(&running),
    });
    let web_handle = spawn_web_server(web_port, web_state);

    let worker_handle = {
        let config = Arc::clone(&config);
        let config_dirty = Arc::clone(&config_dirty);
        let sensors = Arc::clone(&sensors);
        let last_canvas = Arc::clone(&last_canvas);
        let last_preview_ts = Arc::clone(&last_preview_ts);
        let device_status = Arc::clone(&device_status);
        let media_error = Arc::clone(&media_error);
        let last_frame_ms = Arc::clone(&last_frame_ms);
        let running = Arc::clone(&running);
        let sensor_interval = Arc::clone(&sensor_interval);

        std::thread::spawn(move || {
            boost_current_thread_priority();
            while running.load(Ordering::Relaxed) {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    render_and_stream_loop(
                        Arc::clone(&config),
                        Arc::clone(&config_dirty),
                        Arc::clone(&sensors),
                        Arc::clone(&sensor_interval),
                        Arc::clone(&last_canvas),
                        Arc::clone(&last_preview_ts),
                        Arc::clone(&device_status),
                        Arc::clone(&media_error),
                        Arc::clone(&last_frame_ms),
                        Arc::clone(&running),
                        once,
                    );
                }));
                if res.is_err() {
                    log_err("[worker] Recovered from panic in render loop; restarting in 2s...");
                    config_dirty.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_secs(2));
                } else {
                    break;
                }
            }
        })
    };

    if headless {
        let _ = worker_handle.join();
    } else {
        run_tray_loop(
            Some(Arc::clone(&config)),
            Some(Arc::clone(&config_dirty)),
            Arc::clone(&running),
            web_port,
        );
        running.store(false, Ordering::SeqCst);
        let _ = worker_handle.join();
    }

    running.store(false, Ordering::SeqCst);
    let _ = sensor_handle.join();
    if let Some(h) = web_handle {
        let _ = h.join();
    }
    log_info("trcc-warframe-rs exited cleanly");
}

#[derive(PartialEq, Eq)]
struct MediaKey {
    media_path: String,
    mask_path: String,
    fit_mode: FitMode,
    fps: u32,
    ffmpeg_path: String,
}

/// RAII guard for Windows 1ms multimedia timer precision (`winmm.dll!timeBeginPeriod(1)`).
/// Enabled ONLY while playing animated GIF/WebP/Video so sleep jitter drops from 15.6ms to 1ms.
struct HiResTimer {
    _lib: Option<Library>,
    fn_begin: Option<unsafe extern "system" fn(u32) -> u32>,
    fn_end: Option<unsafe extern "system" fn(u32) -> u32>,
    active: bool,
}

impl HiResTimer {
    fn new() -> Self {
        let lib = unsafe { Library::new("winmm.dll").ok() };
        let (fn_begin, fn_end) = if let Some(ref l) = lib {
            unsafe {
                (
                    l.get::<unsafe extern "system" fn(u32) -> u32>(b"timeBeginPeriod\0")
                        .ok()
                        .map(|s| *s),
                    l.get::<unsafe extern "system" fn(u32) -> u32>(b"timeEndPeriod\0")
                        .ok()
                        .map(|s| *s),
                )
            }
        } else {
            (None, None)
        };
        Self {
            _lib: lib,
            fn_begin,
            fn_end,
            active: false,
        }
    }

    fn set_active(&mut self, enable: bool) {
        if enable == self.active {
            return;
        }
        if enable {
            if let Some(f) = self.fn_begin {
                unsafe { f(1) };
                self.active = true;
            }
        } else if let Some(f) = self.fn_end {
            unsafe { f(1) };
            self.active = false;
        }
    }
}

impl Drop for HiResTimer {
    fn drop(&mut self) {
        self.set_active(false);
    }
}

fn boost_current_thread_priority() {
    unsafe {
        let h = windows_sys::Win32::System::Threading::GetCurrentThread();
        // THREAD_PRIORITY_ABOVE_NORMAL = 1
        windows_sys::Win32::System::Threading::SetThreadPriority(h, 1);
    }
}

/// Escape Windows Task Scheduler's default Priority 7 throttling:
/// - Elevates process class from BELOW_NORMAL (6) to ABOVE_NORMAL (10)
/// - Disables Windows 11 EcoQoS / Efficiency Mode (`ProcessPowerThrottling`)
/// - Restores `MEMORY_PRIORITY_NORMAL` (5) so Windows stops paging out GIF frames
fn configure_realtime_process_qos() {
    use std::ffi::c_void;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, SetPriorityClass, SetProcessInformation, ABOVE_NORMAL_PRIORITY_CLASS,
        MEMORY_PRIORITY_NORMAL, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    };

    #[repr(C)]
    struct PowerThrottlingState {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }

    #[repr(C)]
    struct MemoryPriorityInfo {
        memory_priority: u32,
    }

    unsafe {
        let proc = GetCurrentProcess();
        let prio_ok = SetPriorityClass(proc, ABOVE_NORMAL_PRIORITY_CLASS) != 0;

        // ProcessPowerThrottling = 4: explicitly opt OUT of EcoQoS / E-core throttling
        let mut pwr = PowerThrottlingState {
            version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            control_mask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            state_mask: 0,
        };
        let pwr_ok = SetProcessInformation(
            proc,
            4, // ProcessPowerThrottling
            &mut pwr as *mut _ as *const c_void,
            std::mem::size_of::<PowerThrottlingState>() as u32,
        ) != 0;

        // ProcessMemoryPriority = 0: prevent aggressive working-set trimming / page faults
        let mut mem = MemoryPriorityInfo {
            memory_priority: MEMORY_PRIORITY_NORMAL,
        };
        let mem_ok = SetProcessInformation(
            proc,
            0, // ProcessMemoryPriority
            &mut mem as *mut _ as *const c_void,
            std::mem::size_of::<MemoryPriorityInfo>() as u32,
        ) != 0;

        log_info(&format!(
            "[qos] Configured process QoS: AboveNormal={prio_ok}, EcoQoS_Off={pwr_ok}, MemNormal={mem_ok}"
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn render_and_stream_loop(
    config: Arc<RwLock<AppConfig>>,
    config_dirty: Arc<AtomicBool>,
    sensors: Arc<RwLock<SensorSnapshot>>,
    sensor_interval: Arc<AtomicU64>,
    last_canvas: Arc<RwLock<Box<[u8; RGB888_LEN]>>>,
    last_preview_ts: Arc<AtomicU64>,
    device_status: Arc<RwLock<String>>,
    media_error: Arc<RwLock<Option<String>>>,
    last_frame_ms: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
    once: bool,
) {
    let renderer = OverlayRenderer::new();
    let mut timer = HiResTimer::new();
    let mut canvas = Box::new([0u8; RGB888_LEN]);
    let mut packet = Box::new([0u8; FRAME_PACKET_LEN]);

    let mut media_src = MediaSource::Gradient(media::make_gradient_bg());
    let mut mask_img = None;
    let mut loaded_key: Option<MediaKey> = None;
    let mut lcd: Option<WarframeLcd> = None;
    let mut usb_errors: u32 = 0;
    let mut last_send = Instant::now() - Duration::from_secs(60);
    let mut last_overlay_draw = Instant::now() - Duration::from_secs(60);
    let mut last_connect_try = Instant::now() - Duration::from_secs(60);
    let mut active_cfg = config.read().map(|c| c.clone()).unwrap_or_default();

    while running.load(Ordering::Relaxed) {
        let mut force_redraw = false;

        if config_dirty.swap(false, Ordering::SeqCst) {
            if let Ok(c) = config.read() {
                active_cfg = c.clone();
                sensor_interval.store(active_cfg.sensor_interval_ms, Ordering::Relaxed);
                let new_key = MediaKey {
                    media_path: active_cfg.media_path.clone(),
                    mask_path: active_cfg.mask_path.clone(),
                    fit_mode: active_cfg.fit_mode,
                    fps: active_cfg.fps,
                    ffmpeg_path: active_cfg.ffmpeg_path.clone(),
                };
                if loaded_key.as_ref() != Some(&new_key) {
                    match MediaSource::open(
                        &active_cfg.media_path,
                        &active_cfg.mask_path,
                        active_cfg.fit_mode,
                        active_cfg.fps,
                        &active_cfg.ffmpeg_path,
                    ) {
                        Ok((src, mask)) => {
                            media_src = src;
                            mask_img = mask;
                            if let Ok(mut err) = media_error.write() {
                                *err = None;
                            }
                            log_info(&format!("[media] Loaded: {:?}", active_cfg.media_path));
                        }
                        Err(e) => {
                            log_err(&format!("[media] Error: {e}"));
                            media_src = MediaSource::Gradient(media::make_gradient_bg());
                            mask_img = None;
                            if let Ok(mut err) = media_error.write() {
                                *err = Some(e);
                            }
                        }
                    }
                    loaded_key = Some(new_key);
                }

                // Enable 1ms precision timer only for animated media (GIF/WebP/Video)
                timer.set_active(media_src.is_animated());

                // Pre-encode GIF/WebP frames into ready-to-send 154 KB USB packets when overlay is off!
                if active_cfg.overlay == OverlayStyle::Off && mask_img.is_none() {
                    media_src.ensure_pre_encoded(active_cfg.brightness, active_cfg.rotation);
                } else {
                    media_src.clear_pre_encoded();
                }

                force_redraw = true;
            }
        }

        if lcd.is_none() && last_connect_try.elapsed() >= Duration::from_secs(2) {
            last_connect_try = Instant::now();
            match WarframeLcd::connect() {
                Ok(dev) => {
                    let msg = format!(
                        "Connected: Frozen Warframe SE (PM={}, SUB={}, {}x{})",
                        dev.info.pm, dev.info.sub, dev.info.width, dev.info.height
                    );
                    log_info(&format!("[usb] {msg}"));
                    if let Ok(mut st) = device_status.write() {
                        *st = msg;
                    }
                    lcd = Some(dev);
                    usb_errors = 0;
                    force_redraw = true;
                }
                Err(e) => {
                    log_err(&format!("[usb] {e}"));
                    if let Ok(mut st) = device_status.write() {
                        *st = e;
                    }
                    if once {
                        return;
                    }
                }
            }
        }

        let anim_changed = media_src.advance();
        let bg_rgb = media_src.current_rgb();
        let overlay_due = active_cfg.overlay != OverlayStyle::Off
            && last_overlay_draw.elapsed()
                >= Duration::from_millis(active_cfg.sensor_interval_ms.clamp(250, 5000));
        let keepalive_due =
            last_send.elapsed() >= Duration::from_millis(active_cfg.keepalive_ms.clamp(150, 1500));

        let need_compose = force_redraw || anim_changed || overlay_due;

        // Fast zero-CPU path: pre-encoded animated GIF/WebP with overlay == Off!
        let pre_pkt = media_src.current_pre_encoded();
        let preview_active = now_unix_secs()
            .saturating_sub(last_preview_ts.load(Ordering::Relaxed))
            <= 5;

        if need_compose {
            if pre_pkt.is_some() {
                // Only copy preview RGB when Web UI is actually open!
                if (preview_active || force_redraw) && bg_rgb.len() == RGB888_LEN {
                    if let Ok(mut shared) = last_canvas.try_write() {
                        shared.copy_from_slice(bg_rgb);
                    }
                }
            } else {
                let snap = sensors.read().map(|s| s.clone()).unwrap_or_default();
                renderer.composite(
                    bg_rgb,
                    mask_img.as_ref(),
                    active_cfg.overlay,
                    &snap,
                    &mut canvas,
                );
                encode_frame_into(
                    &canvas[..],
                    active_cfg.brightness,
                    active_cfg.rotation,
                    &mut packet,
                );
                if preview_active || force_redraw {
                    if let Ok(mut shared) = last_canvas.try_write() {
                        shared.copy_from_slice(&canvas[..]);
                    }
                }
            }
            last_overlay_draw = Instant::now();
        }

        if need_compose || keepalive_due {
            let mut drop_lcd = false;
            if let Some(ref mut dev) = lcd {
                let pkt_to_send: &[u8; FRAME_PACKET_LEN] = pre_pkt.unwrap_or(&packet);
                let t0 = Instant::now();
                match dev.send_packet(pkt_to_send) {
                    Ok(()) => {
                        usb_errors = 0;
                        let ms = t0.elapsed().as_millis() as u64;
                        last_frame_ms.store(ms, Ordering::Relaxed);
                        last_send = Instant::now();
                        if once {
                            log_info(&format!("[usb] Sent 1 frame (154,112 bytes) in {ms} ms!"));
                            return;
                        }
                    }
                    Err(SendError::Fatal(e)) => {
                        log_err(&format!("[usb] Fatal send error: {e}"));
                        if let Ok(mut st) = device_status.write() {
                            *st = format!("Reconnecting ({e})");
                        }
                        drop_lcd = true;
                    }
                    Err(SendError::Transient(e)) => {
                        usb_errors += 1;
                        log_err(&format!("[usb] Send failed ({usb_errors}/3: {e})"));
                        if usb_errors >= 3 || once {
                            if let Ok(mut st) = device_status.write() {
                                *st = format!("Reconnecting ({e})");
                            }
                            drop_lcd = true;
                        } else {
                            std::thread::sleep(Duration::from_millis(120));
                        }
                    }
                }
            } else if once {
                return;
            }
            if drop_lcd {
                lcd = None;
                usb_errors = 0;
                if once {
                    return;
                }
            }
        }

        let sleep_dur = if let Some(delay) = media_src.next_frame_delay() {
            delay.min(Duration::from_millis(16))
        } else {
            Duration::from_millis(40)
        };
        if !sleep_dur.is_zero() {
            std::thread::sleep(sleep_dur);
        }
    }
}

fn run_watchdog(data_dir: Option<&str>) {
    log_info(&format!(
        "[watchdog] Starting supervisor v{} (data_dir={})",
        env!("CARGO_PKG_VERSION"),
        AppConfig::app_dir().display()
    ));

    let running = Arc::new(AtomicBool::new(true));
    {
        let running = Arc::clone(&running);
        let _ = ctrlc::set_handler(move || {
            running.store(false, Ordering::SeqCst);
        });
    }

    let Ok(exe) = std::env::current_exe() else {
        log_err("[watchdog] Could not resolve current_exe");
        return;
    };

    while running.load(Ordering::Relaxed) {
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("--headless");
        if let Some(dir) = data_dir {
            cmd.arg("--data-dir").arg(dir);
        }
        match cmd.spawn() {
            Ok(mut child) => {
                log_info(&format!("[watchdog] Spawned worker PID={}", child.id()));
                loop {
                    if !running.load(Ordering::Relaxed) {
                        let _ = child.kill();
                        let _ = child.wait();
                        log_info("[watchdog] Supervisor stopped cleanly");
                        return;
                    }
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            log_err(&format!(
                                "[watchdog] Worker exited with {status} — restarting in 3s..."
                            ));
                            break;
                        }
                        Ok(None) => std::thread::sleep(Duration::from_millis(500)),
                        Err(e) => {
                            log_err(&format!("[watchdog] try_wait error: {e}"));
                            break;
                        }
                    }
                }
            }
            Err(e) => {
                log_err(&format!("[watchdog] Failed to spawn worker: {e}"));
            }
        }
        for _ in 0..30 {
            if !running.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn is_daemon_alive(port: u16) -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(250)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
    let req = format!(
        "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    matches!(stream.read(&mut buf), Ok(n) if n > 12 && buf[..n].starts_with(b"HTTP/1.1 200"))
}

fn remote_post_config(port: u16, json_body: &str) {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(400)) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));
    let req = format!(
        "POST /api/config HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
        json_body.len()
    );
    let _ = stream.write_all(req.as_bytes());
}

fn open_web_ui(web_port: u16) {
    if web_port > 0 {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", &format!("http://127.0.0.1:{web_port}")])
            .spawn();
    }
}

fn run_tray_loop(
    config: Option<Arc<RwLock<AppConfig>>>,
    config_dirty: Option<Arc<AtomicBool>>,
    running: Arc<AtomicBool>,
    web_port: u16,
) {
    let is_remote = config.is_none();
    let menu = Menu::new();
    let item_open = MenuItem::new(format!("Open Control Panel (:{web_port})"), true, None);

    let ov_dash = MenuItem::new("Dashboard", true, None);
    let ov_min = MenuItem::new("Minimal", true, None);
    let ov_cyber = MenuItem::new("Cyber", true, None);
    let ov_off = MenuItem::new("Off (Background only)", true, None);
    let sub_overlay = Submenu::with_items(
        "Overlay Style",
        true,
        &[&ov_dash, &ov_min, &ov_cyber, &ov_off],
    )
    .unwrap();

    let br_100 = MenuItem::new("100%", true, None);
    let br_75 = MenuItem::new("75%", true, None);
    let br_50 = MenuItem::new("50%", true, None);
    let br_25 = MenuItem::new("25%", true, None);
    let sub_bright =
        Submenu::with_items("Brightness", true, &[&br_100, &br_75, &br_50, &br_25]).unwrap();

    let rot_0 = MenuItem::new("0°", true, None);
    let rot_90 = MenuItem::new("90°", true, None);
    let rot_180 = MenuItem::new("180°", true, None);
    let rot_270 = MenuItem::new("270°", true, None);
    let sub_rot =
        Submenu::with_items("Rotation", true, &[&rot_0, &rot_90, &rot_180, &rot_270]).unwrap();

    let quit_label = if is_remote {
        "Close Tray Icon (Daemon keeps running)"
    } else {
        "Quit"
    };
    let item_quit = MenuItem::new(quit_label, true, None);

    let _ = menu.append(&item_open);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&sub_overlay);
    let _ = menu.append(&sub_bright);
    let _ = menu.append(&sub_rot);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&item_quit);

    let icon = make_tray_icon();
    let tooltip = if is_remote {
        "TRCC Warframe RS (Connected to Boot Daemon) — Click đúp mở Control Panel"
    } else {
        "TRCC Warframe RS — Click đúp mở Control Panel"
    };
    let _tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(tooltip)
        .with_icon(icon)
        .build();

    let menu_rx = MenuEvent::receiver();
    let tray_rx = TrayIconEvent::receiver();

    while running.load(Ordering::Relaxed) {
        unsafe {
            let mut msg: windows_sys::Win32::UI::WindowsAndMessaging::MSG = std::mem::zeroed();
            while windows_sys::Win32::UI::WindowsAndMessaging::PeekMessageW(
                &mut msg,
                std::ptr::null_mut(),
                0,
                0,
                windows_sys::Win32::UI::WindowsAndMessaging::PM_REMOVE,
            ) != 0
            {
                windows_sys::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                windows_sys::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
            }
        }

        while let Ok(ev) = tray_rx.try_recv() {
            if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = ev
            {
                open_web_ui(web_port);
            }
        }

        while let Ok(ev) = menu_rx.try_recv() {
            let id = ev.id;
            if id == item_open.id() {
                open_web_ui(web_port);
            } else if id == ov_dash.id() {
                apply_overlay(&config, &config_dirty, web_port, OverlayStyle::Dashboard, "dashboard");
            } else if id == ov_min.id() {
                apply_overlay(&config, &config_dirty, web_port, OverlayStyle::Minimal, "minimal");
            } else if id == ov_cyber.id() {
                apply_overlay(&config, &config_dirty, web_port, OverlayStyle::Cyber, "cyber");
            } else if id == ov_off.id() {
                apply_overlay(&config, &config_dirty, web_port, OverlayStyle::Off, "off");
            } else if id == br_100.id() {
                apply_brightness(&config, &config_dirty, web_port, 100);
            } else if id == br_75.id() {
                apply_brightness(&config, &config_dirty, web_port, 75);
            } else if id == br_50.id() {
                apply_brightness(&config, &config_dirty, web_port, 50);
            } else if id == br_25.id() {
                apply_brightness(&config, &config_dirty, web_port, 25);
            } else if id == rot_0.id() {
                apply_rotation(&config, &config_dirty, web_port, 0);
            } else if id == rot_90.id() {
                apply_rotation(&config, &config_dirty, web_port, 90);
            } else if id == rot_180.id() {
                apply_rotation(&config, &config_dirty, web_port, 180);
            } else if id == rot_270.id() {
                apply_rotation(&config, &config_dirty, web_port, 270);
            } else if id == item_quit.id() {
                running.store(false, Ordering::SeqCst);
                break;
            }
        }

        std::thread::sleep(Duration::from_millis(30));
    }
}

fn apply_overlay(
    config: &Option<Arc<RwLock<AppConfig>>>,
    dirty: &Option<Arc<AtomicBool>>,
    web_port: u16,
    style: OverlayStyle,
    name: &str,
) {
    if let (Some(cfg), Some(d)) = (config, dirty) {
        if let Ok(mut c) = cfg.write() {
            c.overlay = style;
            let _ = c.save();
        }
        d.store(true, Ordering::SeqCst);
    } else {
        remote_post_config(web_port, &format!(r#"{{"overlay":"{name}"}}"#));
    }
}

fn apply_brightness(
    config: &Option<Arc<RwLock<AppConfig>>>,
    dirty: &Option<Arc<AtomicBool>>,
    web_port: u16,
    br: u8,
) {
    if let (Some(cfg), Some(d)) = (config, dirty) {
        if let Ok(mut c) = cfg.write() {
            c.brightness = br;
            let _ = c.save();
        }
        d.store(true, Ordering::SeqCst);
    } else {
        remote_post_config(web_port, &format!(r#"{{"brightness":{br}}}"#));
    }
}

fn apply_rotation(
    config: &Option<Arc<RwLock<AppConfig>>>,
    dirty: &Option<Arc<AtomicBool>>,
    web_port: u16,
    rot: u16,
) {
    if let (Some(cfg), Some(d)) = (config, dirty) {
        if let Ok(mut c) = cfg.write() {
            c.rotation = rot;
            let _ = c.save();
        }
        d.store(true, Ordering::SeqCst);
    } else {
        remote_post_config(web_port, &format!(r#"{{"rotation":{rot}}}"#));
    }
}

fn make_tray_icon() -> Icon {
    const W: usize = 32;
    let mut rgba = vec![0u8; W * W * 4];
    for y in 0..W {
        for x in 0..W {
            let i = (y * W + x) * 4;
            let border = !(3..W - 3).contains(&x) || !(3..W - 3).contains(&y);
            let inner = (6..W - 6).contains(&x) && (6..W - 6).contains(&y);
            if border {
                rgba[i..i + 4].copy_from_slice(&[56, 189, 248, 255]);
            } else if inner
                && (y == 12 || y == 13 || y == 19 || y == 20)
                && (8..W - 8).contains(&x)
            {
                rgba[i..i + 4].copy_from_slice(&[74, 222, 128, 255]);
            } else {
                rgba[i..i + 4].copy_from_slice(&[15, 23, 42, 255]);
            }
        }
    }
    Icon::from_rgba(rgba, W as u32, W as u32).expect("valid 32x32 icon")
}
