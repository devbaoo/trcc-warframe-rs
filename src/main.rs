//! `trcc-warframe-rs`: Ultra-lightweight Rust controller & system tray daemon
//! for Thermalright Frozen Warframe SE (`0416:5302`, 320x240 RGB565).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod media;
mod overlay;
mod protocol;
mod sensors;
mod webui;

use config::{clean_path_str, AppConfig, FitMode, OverlayStyle};
use media::MediaSource;
use overlay::OverlayRenderer;
use protocol::{encode_frame_into, WarframeLcd, FRAME_PACKET_LEN, RGB888_LEN};
use sensors::{spawn_sensor_thread, SensorSnapshot};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButton, TrayIconBuilder, TrayIconEvent};
use webui::{spawn_web_server, WebState};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut headless = false;
    let mut once = false;
    let mut cli_media: Option<String> = None;
    let mut cli_overlay: Option<OverlayStyle> = None;
    let mut cli_brightness: Option<u8> = None;
    let mut cli_rotation: Option<u16> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--headless" => headless = true,
            "--once" => {
                once = true;
                headless = true;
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
                    "trcc-warframe-rs — Ultra-lightweight Rust controller for Frozen Warframe SE (0416:5302)\n\n\
                     Options:\n\
                       --headless             Run without system tray icon\n\
                       --once                 Connect, render & send 1 frame, then exit\n\
                       --media <path>         Image / GIF / MP4 / TRCC Theme folder\n\
                       --overlay <style>      dashboard | minimal | cyber | off\n\
                       --brightness <5..100>  Screen brightness percentage\n\
                       --rotation <0|90|180|270>\n"
                );
                return;
            }
            _ => {}
        }
        i += 1;
    }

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
    let sensor_interval = Arc::new(AtomicU64::new(cfg.sensor_interval_ms));
    let config = Arc::new(RwLock::new(cfg));
    let config_dirty = Arc::new(AtomicBool::new(true));
    let sensors = Arc::new(RwLock::new(SensorSnapshot::default()));
    let last_canvas = Arc::new(RwLock::new(Box::new([0u8; RGB888_LEN])));
    let device_status = Arc::new(RwLock::new("Searching 0416:5302...".to_string()));
    let media_error = Arc::new(RwLock::new(None));
    let last_frame_ms = Arc::new(AtomicU64::new(0));
    let running = Arc::new(AtomicBool::new(true));

    {
        let running = Arc::clone(&running);
        let _ = ctrlc::set_handler(move || {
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
        let device_status = Arc::clone(&device_status);
        let media_error = Arc::clone(&media_error);
        let last_frame_ms = Arc::clone(&last_frame_ms);
        let running = Arc::clone(&running);
        let sensor_interval = Arc::clone(&sensor_interval);

        std::thread::spawn(move || {
            render_and_stream_loop(
                config,
                config_dirty,
                sensors,
                sensor_interval,
                last_canvas,
                device_status,
                media_error,
                last_frame_ms,
                running,
                once,
            );
        })
    };

    if headless {
        let _ = worker_handle.join();
    } else {
        run_tray_loop(
            Arc::clone(&config),
            Arc::clone(&config_dirty),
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
}

#[derive(PartialEq, Eq)]
struct MediaKey {
    media_path: String,
    mask_path: String,
    fit_mode: FitMode,
    fps: u32,
    ffmpeg_path: String,
}

#[allow(clippy::too_many_arguments)]
fn render_and_stream_loop(
    config: Arc<RwLock<AppConfig>>,
    config_dirty: Arc<AtomicBool>,
    sensors: Arc<RwLock<SensorSnapshot>>,
    sensor_interval: Arc<AtomicU64>,
    last_canvas: Arc<RwLock<Box<[u8; RGB888_LEN]>>>,
    device_status: Arc<RwLock<String>>,
    media_error: Arc<RwLock<Option<String>>>,
    last_frame_ms: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
    once: bool,
) {
    let renderer = OverlayRenderer::new();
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
                            eprintln!("[media] Loaded: {:?}", active_cfg.media_path);
                        }
                        Err(e) => {
                            eprintln!("[media] Error: {e}");
                            media_src = MediaSource::Gradient(media::make_gradient_bg());
                            mask_img = None;
                            if let Ok(mut err) = media_error.write() {
                                *err = Some(e);
                            }
                        }
                    }
                    loaded_key = Some(new_key);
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
                    eprintln!("[usb] {msg}");
                    if let Ok(mut st) = device_status.write() {
                        *st = msg;
                    }
                    lcd = Some(dev);
                    force_redraw = true;
                }
                Err(e) => {
                    eprintln!("[usb] {e}");
                    if let Ok(mut st) = device_status.write() {
                        *st = e;
                    }
                    if once {
                        return;
                    }
                }
            }
        }

        let (bg_rgb, anim_changed) = media_src.current_frame();
        let overlay_due = active_cfg.overlay != OverlayStyle::Off
            && last_overlay_draw.elapsed()
                >= Duration::from_millis(active_cfg.sensor_interval_ms.clamp(250, 5000));
        let keepalive_due =
            last_send.elapsed() >= Duration::from_millis(active_cfg.keepalive_ms.clamp(150, 1500));

        let need_compose = force_redraw || anim_changed || overlay_due;
        if need_compose {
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
            if let Ok(mut shared) = last_canvas.write() {
                shared.copy_from_slice(&canvas[..]);
            }
            last_overlay_draw = Instant::now();
        }

        if need_compose || keepalive_due {
            if let Some(ref dev) = lcd {
                let t0 = Instant::now();
                match dev.send_packet(&packet) {
                    Ok(()) => {
                        usb_errors = 0;
                        let ms = t0.elapsed().as_millis() as u64;
                        last_frame_ms.store(ms, Ordering::Relaxed);
                        last_send = Instant::now();
                        if once {
                            eprintln!("[usb] Sent 1 frame (154,112 bytes) in {ms} ms!");
                            return;
                        }
                    }
                    Err(e) => {
                        usb_errors += 1;
                        eprintln!("[usb] Send failed ({usb_errors}/3: {e})");
                        if usb_errors >= 3 || once {
                            if let Ok(mut st) = device_status.write() {
                                *st = format!("Reconnecting ({e})");
                            }
                            lcd = None;
                            usb_errors = 0;
                            if once {
                                return;
                            }
                        }
                    }
                }
            } else if once {
                return;
            }
        }

        let sleep_dur = if let Some(delay) = media_src.next_frame_delay() {
            delay.min(Duration::from_millis(40))
        } else {
            Duration::from_millis(40)
        };
        if !sleep_dur.is_zero() {
            std::thread::sleep(sleep_dur);
        }
    }
}

fn open_web_ui(web_port: u16) {
    if web_port > 0 {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", &format!("http://127.0.0.1:{web_port}")])
            .spawn();
    }
}

fn run_tray_loop(
    config: Arc<RwLock<AppConfig>>,
    config_dirty: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    web_port: u16,
) {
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

    let item_quit = MenuItem::new("Quit", true, None);

    let _ = menu.append(&item_open);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&sub_overlay);
    let _ = menu.append(&sub_bright);
    let _ = menu.append(&sub_rot);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&item_quit);

    let icon = make_tray_icon();
    let _tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("TRCC Warframe RS — Click đúp để mở Control Panel")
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
                set_overlay(&config, &config_dirty, OverlayStyle::Dashboard);
            } else if id == ov_min.id() {
                set_overlay(&config, &config_dirty, OverlayStyle::Minimal);
            } else if id == ov_cyber.id() {
                set_overlay(&config, &config_dirty, OverlayStyle::Cyber);
            } else if id == ov_off.id() {
                set_overlay(&config, &config_dirty, OverlayStyle::Off);
            } else if id == br_100.id() {
                set_brightness(&config, &config_dirty, 100);
            } else if id == br_75.id() {
                set_brightness(&config, &config_dirty, 75);
            } else if id == br_50.id() {
                set_brightness(&config, &config_dirty, 50);
            } else if id == br_25.id() {
                set_brightness(&config, &config_dirty, 25);
            } else if id == rot_0.id() {
                set_rotation(&config, &config_dirty, 0);
            } else if id == rot_90.id() {
                set_rotation(&config, &config_dirty, 90);
            } else if id == rot_180.id() {
                set_rotation(&config, &config_dirty, 180);
            } else if id == rot_270.id() {
                set_rotation(&config, &config_dirty, 270);
            } else if id == item_quit.id() {
                running.store(false, Ordering::SeqCst);
                break;
            }
        }

        std::thread::sleep(Duration::from_millis(30));
    }
}

fn set_overlay(config: &Arc<RwLock<AppConfig>>, dirty: &Arc<AtomicBool>, style: OverlayStyle) {
    if let Ok(mut c) = config.write() {
        c.overlay = style;
        let _ = c.save();
    }
    dirty.store(true, Ordering::SeqCst);
}

fn set_brightness(config: &Arc<RwLock<AppConfig>>, dirty: &Arc<AtomicBool>, br: u8) {
    if let Ok(mut c) = config.write() {
        c.brightness = br;
        let _ = c.save();
    }
    dirty.store(true, Ordering::SeqCst);
}

fn set_rotation(config: &Arc<RwLock<AppConfig>>, dirty: &Arc<AtomicBool>, rot: u16) {
    if let Ok(mut c) = config.write() {
        c.rotation = rot;
        let _ = c.save();
    }
    dirty.store(true, Ordering::SeqCst);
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
