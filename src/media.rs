//! Media decoder supporting static images, animated GIFs, animated WebPs, TRCC theme folders,
//! and streaming MP4/WebM/MKV/MOV/AVI videos via `ffmpeg.exe` into a single 230 KB buffer.
//!
//! v0.3.0 upgrades:
//! - Animated WebP support (`WebPDecoder::has_animation`)
//! - Drift-free frame scheduling (`next_at += delay` instead of `now + delay`)
//! - Zero-CPU pre-encoded Type-2 USB packet cache for GIF/WebP when overlay is off

use crate::config::{clean_path_str, FitMode};
use crate::protocol::{encode_frame_into, FRAME_PACKET_LEN, RGB888_LEN, SCREEN_H, SCREEN_W};
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, GenericImageView, ImageReader, RgbaImage};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct PreEncodedCache {
    pub brightness: u8,
    pub rotation: u16,
    pub packets: Vec<Box<[u8; FRAME_PACKET_LEN]>>,
}

pub enum MediaSource {
    /// Clean dark gradient fallback when no media path is configured.
    Gradient(Vec<u8>),
    /// Single decoded 320x240 RGB888 frame (230 KB).
    Static { rgb: Vec<u8> },
    /// Pre-decoded animated GIF or animated WebP frames with optional pre-encoded USB packets.
    Animated {
        frames: Vec<(Vec<u8>, Duration)>,
        index: usize,
        next_at: Instant,
        pre_encoded: Option<PreEncodedCache>,
    },
    /// Zero-bloat streaming video piped from ffmpeg.exe (1 single 230 KB buffer in RAM!).
    VideoStream {
        path: PathBuf,
        fit: FitMode,
        fps: u32,
        ffmpeg_exe: PathBuf,
        child: Option<Child>,
        stdout: Option<ChildStdout>,
        frame_buf: Vec<u8>,
        frame_interval: Duration,
        next_at: Instant,
        consecutive_failures: u32,
        failed: bool,
    },
}

impl MediaSource {
    pub fn open(
        media_path: &str,
        explicit_mask: &str,
        fit: FitMode,
        fps: u32,
        custom_ffmpeg: &str,
    ) -> Result<(Self, Option<RgbaImage>), String> {
        let cleaned_mask = clean_path_str(explicit_mask);
        let mut mask_img = load_mask_opt(&cleaned_mask);

        let cleaned = clean_path_str(media_path);
        if cleaned.is_empty() {
            return Ok((Self::Gradient(make_gradient_bg()), mask_img));
        }

        let path = Path::new(&cleaned);
        if !path.exists() {
            return Err(format!("Không tìm thấy đường dẫn: {cleaned}"));
        }

        if path.is_dir() {
            if mask_img.is_none() {
                let theme_mask = path.join("01.png");
                if theme_mask.exists() {
                    mask_img = load_mask_opt(&theme_mask.to_string_lossy());
                }
            }
            for candidate in [
                "00.png",
                "00.jpg",
                "Theme.png",
                "bg.png",
                "bg.jpg",
                "bg.gif",
                "bg.webp",
                "bg.mp4",
            ] {
                let p = path.join(candidate);
                if p.exists() {
                    return Self::open_file(&p, mask_img, fit, fps, custom_ffmpeg);
                }
            }
            return Ok((Self::Gradient(make_gradient_bg()), mask_img));
        }

        Self::open_file(path, mask_img, fit, fps, custom_ffmpeg)
    }

    fn open_file(
        path: &Path,
        mask_img: Option<RgbaImage>,
        fit: FitMode,
        fps: u32,
        custom_ffmpeg: &str,
    ) -> Result<(Self, Option<RgbaImage>), String> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        match ext.as_str() {
            "mp4" | "webm" | "mkv" | "mov" | "avi" | "m4v" | "flv" => {
                let ffmpeg_exe = find_ffmpeg(custom_ffmpeg).ok_or_else(|| {
                    "Không tìm thấy ffmpeg.exe (cần ffmpeg trên PATH hoặc C:\\Users\\Admin\\.local\\bin\\ffmpeg.exe)".to_string()
                })?;
                let mut stream = Self::VideoStream {
                    path: path.to_path_buf(),
                    fit,
                    fps: fps.clamp(1, 30),
                    ffmpeg_exe,
                    child: None,
                    stdout: None,
                    frame_buf: make_gradient_bg(),
                    frame_interval: Duration::from_millis(1000 / fps.clamp(1, 30) as u64),
                    next_at: Instant::now(),
                    consecutive_failures: 0,
                    failed: false,
                };
                stream.respawn_ffmpeg()?;
                if let Self::VideoStream {
                    stdout: Some(ref mut out),
                    ref mut frame_buf,
                    ..
                } = stream
                {
                    if out.read_exact(frame_buf).is_err() {
                        return Err(format!(
                            "ffmpeg không giải mã được video: {}",
                            path.display()
                        ));
                    }
                }
                Ok((stream, mask_img))
            }
            "gif" => {
                let file_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                if file_len > 8 * 1024 * 1024 {
                    if let Some(ffmpeg_exe) = find_ffmpeg(custom_ffmpeg) {
                        let mut stream = Self::VideoStream {
                            path: path.to_path_buf(),
                            fit,
                            fps: fps.clamp(1, 30),
                            ffmpeg_exe,
                            child: None,
                            stdout: None,
                            frame_buf: make_gradient_bg(),
                            frame_interval: Duration::from_millis(1000 / fps.clamp(1, 30) as u64),
                            next_at: Instant::now(),
                            consecutive_failures: 0,
                            failed: false,
                        };
                        if stream.respawn_ffmpeg().is_ok() {
                            return Ok((stream, mask_img));
                        }
                    }
                }
                let file = std::fs::File::open(path)
                    .map_err(|e| format!("Không mở được GIF {}: {e}", path.display()))?;
                let decoder = GifDecoder::new(std::io::BufReader::new(file))
                    .map_err(|e| format!("GIF không hợp lệ: {e}"))?;
                let mut decoded = Vec::new();
                for frame_res in decoder.into_frames().take(240) {
                    let frame = frame_res.map_err(|e| format!("Lỗi giải mã khung GIF: {e}"))?;
                    let (num, den) = frame.delay().numer_denom_ms();
                    let ms = if den == 0 || num == 0 {
                        100
                    } else {
                        (num / den).max(25)
                    };
                    let dyn_img = DynamicImage::ImageRgba8(frame.into_buffer());
                    let rgb = resize_to_canvas(&dyn_img, fit);
                    decoded.push((rgb, Duration::from_millis(ms as u64)));
                }
                Self::finish_animated(decoded, mask_img)
            }
            "webp" => {
                let file = std::fs::File::open(path)
                    .map_err(|e| format!("Không mở được WebP {}: {e}", path.display()))?;
                let decoder = WebPDecoder::new(std::io::BufReader::new(file))
                    .map_err(|e| format!("WebP không hợp lệ: {e}"))?;
                if decoder.has_animation() {
                    let mut decoded = Vec::new();
                    for frame_res in decoder.into_frames().take(240) {
                        let frame =
                            frame_res.map_err(|e| format!("Lỗi giải mã khung WebP: {e}"))?;
                        let (num, den) = frame.delay().numer_denom_ms();
                        let ms = if den == 0 || num == 0 {
                            100
                        } else {
                            (num / den).max(25)
                        };
                        let dyn_img = DynamicImage::ImageRgba8(frame.into_buffer());
                        let rgb = resize_to_canvas(&dyn_img, fit);
                        decoded.push((rgb, Duration::from_millis(ms as u64)));
                    }
                    return Self::finish_animated(decoded, mask_img);
                }
                let img = ImageReader::open(path)
                    .map_err(|e| format!("Không mở được ảnh {}: {e}", path.display()))?
                    .with_guessed_format()
                    .map_err(|e| format!("Không nhận diện được định dạng ảnh: {e}"))?
                    .decode()
                    .map_err(|e| format!("Lỗi giải mã ảnh: {e}"))?;
                let rgb = resize_to_canvas(&img, fit);
                Ok((Self::Static { rgb }, mask_img))
            }
            _ => {
                let img = ImageReader::open(path)
                    .map_err(|e| format!("Không mở được ảnh {}: {e}", path.display()))?
                    .with_guessed_format()
                    .map_err(|e| format!("Không nhận diện được định dạng ảnh: {e}"))?
                    .decode()
                    .map_err(|e| format!("Lỗi giải mã ảnh: {e}"))?;
                let rgb = resize_to_canvas(&img, fit);
                Ok((Self::Static { rgb }, mask_img))
            }
        }
    }

    fn finish_animated(
        mut decoded: Vec<(Vec<u8>, Duration)>,
        mask_img: Option<RgbaImage>,
    ) -> Result<(Self, Option<RgbaImage>), String> {
        if decoded.is_empty() {
            return Err("File ảnh động không có khung hình nào".to_string());
        }
        if decoded.len() == 1 {
            let (rgb, _) = decoded.remove(0);
            return Ok((Self::Static { rgb }, mask_img));
        }
        let first_delay = decoded[0].1;
        Ok((
            Self::Animated {
                frames: decoded,
                index: 0,
                next_at: Instant::now() + first_delay,
                pre_encoded: None,
            },
            mask_img,
        ))
    }

    pub fn is_animated(&self) -> bool {
        matches!(self, Self::Animated { .. } | Self::VideoStream { .. })
    }

    /// Pre-encode all frames of a compact Animated GIF/WebP into Type-2 USB packets
    /// so playback with `overlay == Off` costs 0% CPU per frame!
    pub fn ensure_pre_encoded(&mut self, brightness: u8, rotation: u16) {
        if let Self::Animated {
            frames,
            pre_encoded,
            ..
        } = self
        {
            if frames.len() > 140 {
                *pre_encoded = None;
                return;
            }
            if let Some(cache) = pre_encoded {
                if cache.brightness == brightness && cache.rotation == rotation {
                    return;
                }
            }
            let mut packets = Vec::with_capacity(frames.len());
            for (rgb, _) in frames.iter() {
                let mut pkt = Box::new([0u8; FRAME_PACKET_LEN]);
                encode_frame_into(rgb, brightness, rotation, &mut pkt);
                packets.push(pkt);
            }
            *pre_encoded = Some(PreEncodedCache {
                brightness,
                rotation,
                packets,
            });
        }
    }

    pub fn clear_pre_encoded(&mut self) {
        if let Self::Animated { pre_encoded, .. } = self {
            *pre_encoded = None;
        }
    }

    /// Return pre-encoded USB packet for the current animated frame if cached.
    pub fn current_pre_encoded(&self) -> Option<&[u8; FRAME_PACKET_LEN]> {
        if let Self::Animated {
            index,
            pre_encoded: Some(cache),
            ..
        } = self
        {
            cache.packets.get(*index).map(|b| &**b)
        } else {
            None
        }
    }

    /// Advance animation clock drift-free and return whether the frame changed.
    pub fn advance(&mut self) -> bool {
        let now = Instant::now();
        let mut changed = false;
        let mut need_respawn = false;

        match self {
            Self::Gradient(_) | Self::Static { .. } => {}
            Self::Animated {
                frames,
                index,
                next_at,
                ..
            } => {
                if now >= *next_at {
                    if now.saturating_duration_since(*next_at) > Duration::from_millis(250) {
                        *index = (*index + 1) % frames.len();
                        *next_at = now + frames[*index].1;
                    } else {
                        *index = (*index + 1) % frames.len();
                        *next_at += frames[*index].1;
                    }
                    changed = true;
                }
            }
            Self::VideoStream {
                stdout,
                frame_buf,
                frame_interval,
                next_at,
                consecutive_failures,
                failed,
                ..
            } => {
                if !*failed && now >= *next_at {
                    if now.saturating_duration_since(*next_at) > Duration::from_millis(250) {
                        *next_at = now + *frame_interval;
                    } else {
                        *next_at += *frame_interval;
                    }
                    if let Some(ref mut out) = stdout {
                        if out.read_exact(frame_buf).is_ok() {
                            *consecutive_failures = 0;
                            changed = true;
                        } else {
                            need_respawn = true;
                        }
                    } else {
                        need_respawn = true;
                    }
                }
            }
        }

        if need_respawn {
            if self.respawn_ffmpeg().is_ok() {
                if let Self::VideoStream {
                    stdout: Some(out),
                    frame_buf,
                    consecutive_failures,
                    failed,
                    ..
                } = self
                {
                    if out.read_exact(frame_buf).is_ok() {
                        *consecutive_failures = 0;
                        changed = true;
                    } else {
                        *consecutive_failures += 1;
                        if *consecutive_failures >= 3 {
                            *failed = true;
                        }
                    }
                }
            } else if let Self::VideoStream { failed, .. } = self {
                *failed = true;
            }
        }

        changed
    }

    pub fn current_rgb(&self) -> &[u8] {
        match self {
            Self::Gradient(buf) => buf.as_slice(),
            Self::Static { rgb } => rgb.as_slice(),
            Self::Animated { frames, index, .. } => frames[*index].0.as_slice(),
            Self::VideoStream { frame_buf, .. } => frame_buf.as_slice(),
        }
    }

    pub fn next_frame_delay(&self) -> Option<Duration> {
        let now = Instant::now();
        match self {
            Self::Animated { next_at, .. } => Some(next_at.saturating_duration_since(now)),
            Self::VideoStream {
                next_at, failed, ..
            } if !failed => Some(next_at.saturating_duration_since(now)),
            _ => None,
        }
    }

    fn respawn_ffmpeg(&mut self) -> Result<(), String> {
        if let Self::VideoStream {
            path,
            fit,
            fps,
            ffmpeg_exe,
            child,
            stdout,
            ..
        } = self
        {
            if let Some(mut old) = child.take() {
                let _ = old.kill();
                let _ = old.wait();
            }
            *stdout = None;

            let vf = match fit {
                FitMode::Cover => format!(
                    "scale={SCREEN_W}:{SCREEN_H}:force_original_aspect_ratio=increase,crop={SCREEN_W}:{SCREEN_H}"
                ),
                FitMode::Contain => format!(
                    "scale={SCREEN_W}:{SCREEN_H}:force_original_aspect_ratio=decrease,pad={SCREEN_W}:{SCREEN_H}:(ow-iw)/2:(oh-ih)/2:black"
                ),
            };

            let mut cmd = Command::new(&*ffmpeg_exe);
            cmd.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-stream_loop",
                "-1",
                "-i",
            ])
            .arg(&*path)
            .args([
                "-an",
                "-sn",
                "-vf",
                &vf,
                "-r",
                &fps.to_string(),
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);

            let mut proc = cmd
                .spawn()
                .map_err(|e| format!("Không chạy được ffmpeg ({}): {e}", ffmpeg_exe.display()))?;
            *stdout = proc.stdout.take();
            *child = Some(proc);
        }
        Ok(())
    }
}

impl Drop for MediaSource {
    fn drop(&mut self) {
        if let Self::VideoStream { child, .. } = self {
            if let Some(mut proc) = child.take() {
                let _ = proc.kill();
                let _ = proc.wait();
            }
        }
    }
}

fn find_ffmpeg(custom: &str) -> Option<PathBuf> {
    let cleaned = clean_path_str(custom);
    if !cleaned.is_empty() {
        let p = PathBuf::from(&cleaned);
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let local = dir.join("ffmpeg.exe");
            if local.exists() {
                return Some(local);
            }
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let p = PathBuf::from(profile).join(".local").join("bin").join("ffmpeg.exe");
        if p.exists() {
            return Some(p);
        }
    }
    let trcc_ffmpeg = PathBuf::from(r"C:\Program Files\TRCC\ffmpeg.exe");
    if trcc_ffmpeg.exists() {
        return Some(trcc_ffmpeg);
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let cand = dir.join("ffmpeg.exe");
            if cand.exists() {
                return Some(cand);
            }
        }
    }
    None
}

fn load_mask_opt(mask_path: &str) -> Option<RgbaImage> {
    let trimmed = mask_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let img = ImageReader::open(trimmed)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let resized = img.resize_exact(SCREEN_W as u32, SCREEN_H as u32, FilterType::Triangle);
    Some(resized.to_rgba8())
}

fn resize_to_canvas(img: &DynamicImage, fit: FitMode) -> Vec<u8> {
    let (iw, ih) = img.dimensions();
    if iw == SCREEN_W as u32 && ih == SCREEN_H as u32 {
        return img.to_rgb8().into_raw();
    }
    match fit {
        FitMode::Cover => {
            let scaled = img.resize_to_fill(SCREEN_W as u32, SCREEN_H as u32, FilterType::Triangle);
            scaled.to_rgb8().into_raw()
        }
        FitMode::Contain => {
            let scaled = img.resize(SCREEN_W as u32, SCREEN_H as u32, FilterType::Triangle);
            let rgb = scaled.to_rgb8();
            let mut canvas = vec![0u8; RGB888_LEN];
            let ox = (SCREEN_W - rgb.width() as usize) / 2;
            let oy = (SCREEN_H - rgb.height() as usize) / 2;
            for y in 0..rgb.height() as usize {
                for x in 0..rgb.width() as usize {
                    let p = rgb.get_pixel(x as u32, y as u32);
                    let dst = ((oy + y) * SCREEN_W + (ox + x)) * 3;
                    canvas[dst] = p[0];
                    canvas[dst + 1] = p[1];
                    canvas[dst + 2] = p[2];
                }
            }
            canvas
        }
    }
}

pub fn make_gradient_bg() -> Vec<u8> {
    let mut buf = vec![0u8; RGB888_LEN];
    for y in 0..SCREEN_H {
        for x in 0..SCREEN_W {
            let t = (x as f32 / SCREEN_W as f32) * 0.5 + (y as f32 / SCREEN_H as f32) * 0.5;
            let r = (10.0 + t * 18.0) as u8;
            let g = (14.0 + t * 24.0) as u8;
            let b = (28.0 + t * 38.0) as u8;
            let i = (y * SCREEN_W + x) * 3;
            buf[i] = r;
            buf[i + 1] = g;
            buf[i + 2] = b;
        }
    }
    buf
}
