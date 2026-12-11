//! Anti-aliased HUD overlay compositor for 320x240 LCD screens using `ab_glyph`.

use crate::config::OverlayStyle;
use crate::protocol::{RGB888_LEN, SCREEN_H, SCREEN_W};
use crate::sensors::SensorSnapshot;
use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use chrono::Local;
use image::RgbaImage;

pub struct OverlayRenderer {
    font_bold: Option<FontVec>,
    font_regular: Option<FontVec>,
}

impl OverlayRenderer {
    pub fn new() -> Self {
        let font_bold = load_first_font(&[
            r"C:\Windows\Fonts\bahnschrift.ttf",
            r"C:\Windows\Fonts\segoeuib.ttf",
            r"C:\Windows\Fonts\arialbd.ttf",
            r"C:\Windows\Fonts\consolab.ttf",
        ]);
        let font_regular = load_first_font(&[
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\bahnschrift.ttf",
            r"C:\Windows\Fonts\arial.ttf",
            r"C:\Windows\Fonts\consola.ttf",
        ]);
        Self {
            font_bold,
            font_regular,
        }
    }

    /// Composite background + optional PNG mask + HUD overlay into `canvas` (320x240 RGB888).
    pub fn composite(
        &self,
        bg_rgb: &[u8],
        mask: Option<&RgbaImage>,
        style: OverlayStyle,
        sensors: &SensorSnapshot,
        canvas: &mut [u8; RGB888_LEN],
    ) {
        canvas.copy_from_slice(bg_rgb);

        if let Some(m) = mask {
            blend_rgba_mask(canvas, m);
        }

        match style {
            OverlayStyle::Off => {}
            OverlayStyle::Dashboard => self.draw_dashboard(canvas, sensors),
            OverlayStyle::Minimal => self.draw_minimal(canvas, sensors),
            OverlayStyle::Cyber => self.draw_cyber(canvas, sensors),
        }
    }

    fn draw_dashboard(&self, canvas: &mut [u8; RGB888_LEN], s: &SensorSnapshot) {
        // Subtle dark scrim so cards pop over any background
        fill_rect_alpha(canvas, 0, 0, SCREEN_W, SCREEN_H, [6, 10, 18], 130);

        // Top header bar: Time + Date
        let now = Local::now();
        let time_str = now.format("%H:%M:%S").to_string();
        let date_str = now.format("%a %d %b").to_string();
        fill_rect_alpha(canvas, 10, 8, 300, 30, [14, 22, 36], 210);
        draw_rect_border(canvas, 10, 8, 300, 30, [56, 189, 248], 120);
        self.draw_text(canvas, 18, 13, 20.0, true, &time_str, [240, 248, 255]);
        self.draw_text(canvas, 200, 16, 15.0, false, &date_str, [148, 163, 184]);

        // Left card: CPU
        fill_rect_alpha(canvas, 10, 46, 146, 126, [12, 18, 32], 215);
        draw_rect_border(canvas, 10, 46, 146, 126, [56, 189, 248], 160);
        self.draw_text(canvas, 18, 52, 14.0, true, "CPU", [56, 189, 248]);
        let cpu_top_right = if s.cpu_temp_c.is_some() {
            format!("{:>2.0}%", s.cpu_usage.clamp(0.0, 100.0))
        } else {
            "LOAD".to_string()
        };
        self.draw_text(canvas, 104, 52, 14.0, true, &cpu_top_right, [148, 163, 184]);

        let cpu_big = match s.cpu_temp_c {
            Some(t) => format!("{t:.0}°C"),
            None => format!("{:.0}%", s.cpu_usage.clamp(0.0, 100.0)),
        };
        let cpu_color = temp_color(s.cpu_temp_c.unwrap_or(45.0));
        self.draw_text(canvas, 18, 76, 38.0, true, &cpu_big, cpu_color);

        draw_progress_bar(
            canvas,
            18,
            126,
            130,
            8,
            s.cpu_usage / 100.0,
            [56, 189, 248],
        );
        let cpu_sub = if let Some(w) = s.cpu_power_w {
            format!("{:.1}W  {:.1}GHz", w, s.cpu_freq_mhz as f32 / 1000.0)
        } else {
            let short_name = if s.cpu_name.len() > 11 {
                &s.cpu_name[..11]
            } else {
                &s.cpu_name
            };
            format!("{short_name} · {:.1}G", s.cpu_freq_mhz as f32 / 1000.0)
        };
        self.draw_text(canvas, 18, 144, 13.0, false, &cpu_sub, [148, 163, 184]);

        // Right card: GPU
        fill_rect_alpha(canvas, 164, 46, 146, 126, [12, 18, 32], 215);
        draw_rect_border(canvas, 164, 46, 146, 126, [34, 197, 94], 160);
        let gpu_title = if s.gpu_name.len() > 10 {
            &s.gpu_name[..10]
        } else {
            &s.gpu_name
        };
        self.draw_text(canvas, 172, 52, 14.0, true, gpu_title, [74, 222, 128]);
        let gpu_load = s.gpu_usage.unwrap_or(0.0);
        let gpu_load_str = format!("{:>2.0}%", gpu_load);
        self.draw_text(canvas, 264, 52, 14.0, true, &gpu_load_str, [226, 232, 240]);

        let gpu_temp_str = match s.gpu_temp_c {
            Some(t) => format!("{t:.0}°C"),
            None => "--°C".to_string(),
        };
        let gpu_color = temp_color(s.gpu_temp_c.unwrap_or(40.0));
        self.draw_text(canvas, 172, 76, 38.0, true, &gpu_temp_str, gpu_color);

        draw_progress_bar(canvas, 172, 126, 130, 8, gpu_load / 100.0, [74, 222, 128]);
        let gpu_sub = match (s.gpu_vram_used_gb, s.gpu_vram_total_gb, s.gpu_power_w) {
            (Some(u), Some(t), Some(w)) => format!("{u:.1}/{t:.0}G  {w:.0}W"),
            (Some(u), Some(t), None) => format!("VRAM {u:.1}/{t:.0} GB"),
            _ => "RTX Ready".to_string(),
        };
        self.draw_text(canvas, 172, 144, 13.0, false, &gpu_sub, [148, 163, 184]);

        // Bottom bar: RAM
        fill_rect_alpha(canvas, 10, 180, 300, 52, [12, 18, 32], 215);
        draw_rect_border(canvas, 10, 180, 300, 52, [168, 85, 247], 150);
        self.draw_text(canvas, 18, 187, 14.0, true, "RAM", [192, 132, 252]);
        let ram_txt = format!(
            "{:.1} / {:.0} GB  ({:.0}%)",
            s.ram_used_gb, s.ram_total_gb, s.ram_percent
        );
        self.draw_text(canvas, 124, 187, 14.0, true, &ram_txt, [226, 232, 240]);
        draw_progress_bar(
            canvas,
            18,
            212,
            284,
            10,
            s.ram_percent / 100.0,
            [192, 132, 252],
        );
    }

    fn draw_minimal(&self, canvas: &mut [u8; RGB888_LEN], s: &SensorSnapshot) {
        // Translucent bottom strip so user's wallpaper/GIF/MP4 shines!
        fill_rect_alpha(canvas, 0, 192, SCREEN_W, 48, [8, 12, 20], 185);
        fill_rect_alpha(canvas, 0, 192, SCREEN_W, 2, [56, 189, 248], 180);

        let cpu_txt = match s.cpu_temp_c {
            Some(t) => format!("CPU {t:.0}°C {:2.0}%", s.cpu_usage),
            None => format!("CPU {:2.0}%", s.cpu_usage),
        };
        let gpu_txt = match (s.gpu_temp_c, s.gpu_usage) {
            (Some(t), Some(u)) => format!("GPU {t:.0}°C {u:2.0}%"),
            (Some(t), None) => format!("GPU {t:.0}°C"),
            _ => "GPU --".to_string(),
        };
        let ram_txt = format!("RAM {:.0}%", s.ram_percent);
        let time_str = Local::now().format("%H:%M").to_string();

        self.draw_text(canvas, 10, 200, 16.0, true, &cpu_txt, [56, 189, 248]);
        self.draw_text(canvas, 10, 220, 15.0, true, &gpu_txt, [74, 222, 128]);
        self.draw_text(canvas, 178, 220, 15.0, false, &ram_txt, [192, 132, 252]);
        self.draw_text(canvas, 252, 198, 20.0, true, &time_str, [248, 250, 252]);
    }

    fn draw_cyber(&self, canvas: &mut [u8; RGB888_LEN], s: &SensorSnapshot) {
        fill_rect_alpha(canvas, 0, 0, SCREEN_W, SCREEN_H, [10, 4, 22], 145);

        // Top neon accent line
        fill_rect_alpha(canvas, 12, 10, 296, 3, [0, 245, 255], 230);
        let now = Local::now().format("%H:%M:%S").to_string();
        self.draw_text(canvas, 14, 18, 26.0, true, &now, [0, 245, 255]);
        self.draw_text(canvas, 196, 24, 14.0, true, "WARFRAME.RS", [255, 42, 133]);

        // CPU row
        let cpu_val = match s.cpu_temp_c {
            Some(t) => format!("CPU  {:>2.0}°C  |  {:>3.0}%", t, s.cpu_usage),
            None => format!("CPU  {:>3.0}%  |  {:.1}GHz", s.cpu_usage, s.cpu_freq_mhz as f32 / 1000.0),
        };
        self.draw_text(canvas, 16, 62, 20.0, true, &cpu_val, [240, 253, 255]);
        draw_progress_bar(canvas, 16, 88, 288, 12, s.cpu_usage / 100.0, [0, 245, 255]);

        // GPU row
        let gpu_val = match (s.gpu_temp_c, s.gpu_usage) {
            (Some(t), Some(u)) => format!("GPU  {:>2.0}°C  |  {:>3.0}%", t, u),
            (Some(t), None) => format!("GPU  {:>2.0}°C", t),
            _ => "GPU  --".to_string(),
        };
        self.draw_text(canvas, 16, 114, 20.0, true, &gpu_val, [255, 240, 250]);
        draw_progress_bar(
            canvas,
            16,
            140,
            288,
            12,
            s.gpu_usage.unwrap_or(0.0) / 100.0,
            [255, 42, 133],
        );

        // RAM row
        let ram_val = format!("RAM  {:.1}/{:.0} GB  ({:.0}%)", s.ram_used_gb, s.ram_total_gb, s.ram_percent);
        self.draw_text(canvas, 16, 168, 18.0, true, &ram_val, [245, 235, 255]);
        draw_progress_bar(canvas, 16, 194, 288, 12, s.ram_percent / 100.0, [192, 132, 252]);

        fill_rect_alpha(canvas, 12, 224, 296, 3, [255, 42, 133], 230);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &self,
        canvas: &mut [u8; RGB888_LEN],
        x: i32,
        y: i32,
        size: f32,
        bold: bool,
        text: &str,
        color: [u8; 3],
    ) {
        let font = if bold {
            self.font_bold.as_ref().or(self.font_regular.as_ref())
        } else {
            self.font_regular.as_ref().or(self.font_bold.as_ref())
        };
        let Some(font) = font else {
            return;
        };

        let scale = PxScale::from(size);
        let scaled = font.as_scaled(scale);
        let mut cursor_x = x as f32;
        let baseline_y = y as f32 + scaled.ascent();

        let mut prev_glyph = None;
        for ch in text.chars() {
            let gid = font.glyph_id(ch);
            if let Some(prev) = prev_glyph {
                cursor_x += scaled.kern(prev, gid);
            }
            prev_glyph = Some(gid);

            let glyph = gid.with_scale_and_position(scale, ab_glyph::point(cursor_x, baseline_y));
            if let Some(outlined) = font.outline_glyph(glyph) {
                let bounds = outlined.px_bounds();
                outlined.draw(|gx, gy, cov| {
                    let px = bounds.min.x as i32 + gx as i32;
                    let py = bounds.min.y as i32 + gy as i32;
                    if px >= 0 && px < SCREEN_W as i32 && py >= 0 && py < SCREEN_H as i32 {
                        let a = (cov.clamp(0.0, 1.0) * 255.0) as u16;
                        if a > 0 {
                            let idx = (py as usize * SCREEN_W + px as usize) * 3;
                            let inv = 255 - a;
                            canvas[idx] = ((canvas[idx] as u16 * inv + color[0] as u16 * a) / 255) as u8;
                            canvas[idx + 1] =
                                ((canvas[idx + 1] as u16 * inv + color[1] as u16 * a) / 255) as u8;
                            canvas[idx + 2] =
                                ((canvas[idx + 2] as u16 * inv + color[2] as u16 * a) / 255) as u8;
                        }
                    }
                });
            }
            cursor_x += scaled.h_advance(gid);
        }
    }
}

/// Encode a 320x240 RGB888 canvas as an uncompressed 24-bit BMP (~230 KB, instant, zero PNG encode CPU)
/// for the lightweight Web Control Panel live preview.
pub fn encode_preview_bmp(rgb: &[u8; RGB888_LEN]) -> Vec<u8> {
    let file_size = 54 + RGB888_LEN;
    let mut out = Vec::with_capacity(file_size);
    // BITMAPFILEHEADER (14 bytes)
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(SCREEN_W as i32).to_le_bytes());
    out.extend_from_slice(&(-(SCREEN_H as i32)).to_le_bytes()); // top-down
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(RGB888_LEN as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);
    // BGR pixel rows (320*3 = 960, already 4-byte aligned)
    for px in rgb.as_chunks::<3>().0 {
        out.push(px[2]);
        out.push(px[1]);
        out.push(px[0]);
    }
    out
}

fn load_first_font(paths: &[&str]) -> Option<FontVec> {
    for p in paths {
        if let Ok(bytes) = std::fs::read(p) {
            if let Ok(font) = FontVec::try_from_vec(bytes) {
                return Some(font);
            }
        }
    }
    None
}

fn blend_rgba_mask(canvas: &mut [u8; RGB888_LEN], mask: &RgbaImage) {
    for y in 0..SCREEN_H {
        for x in 0..SCREEN_W {
            let p = mask.get_pixel(x as u32, y as u32);
            let a = p[3] as u16;
            if a == 0 {
                continue;
            }
            let i = (y * SCREEN_W + x) * 3;
            let inv = 255 - a;
            canvas[i] = ((canvas[i] as u16 * inv + p[0] as u16 * a) / 255) as u8;
            canvas[i + 1] = ((canvas[i + 1] as u16 * inv + p[1] as u16 * a) / 255) as u8;
            canvas[i + 2] = ((canvas[i + 2] as u16 * inv + p[2] as u16 * a) / 255) as u8;
        }
    }
}

fn fill_rect_alpha(
    canvas: &mut [u8; RGB888_LEN],
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    color: [u8; 3],
    alpha: u8,
) {
    let a = alpha as u16;
    let inv = 255 - a;
    let x_end = (x + w).min(SCREEN_W);
    let y_end = (y + h).min(SCREEN_H);
    for py in y..y_end {
        for px in x..x_end {
            let i = (py * SCREEN_W + px) * 3;
            canvas[i] = ((canvas[i] as u16 * inv + color[0] as u16 * a) / 255) as u8;
            canvas[i + 1] = ((canvas[i + 1] as u16 * inv + color[1] as u16 * a) / 255) as u8;
            canvas[i + 2] = ((canvas[i + 2] as u16 * inv + color[2] as u16 * a) / 255) as u8;
        }
    }
}

fn draw_rect_border(
    canvas: &mut [u8; RGB888_LEN],
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    color: [u8; 3],
    alpha: u8,
) {
    fill_rect_alpha(canvas, x, y, w, 1, color, alpha);
    fill_rect_alpha(canvas, x, y + h.saturating_sub(1), w, 1, color, alpha);
    fill_rect_alpha(canvas, x, y, 1, h, color, alpha);
    fill_rect_alpha(canvas, x + w.saturating_sub(1), y, 1, h, color, alpha);
}

fn draw_progress_bar(
    canvas: &mut [u8; RGB888_LEN],
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    ratio: f32,
    color: [u8; 3],
) {
    fill_rect_alpha(canvas, x, y, w, h, [30, 41, 59], 220);
    let fill_w = ((w as f32) * ratio.clamp(0.0, 1.0)).round() as usize;
    if fill_w > 0 {
        fill_rect_alpha(canvas, x, y, fill_w, h, color, 240);
    }
}

fn temp_color(temp_c: f32) -> [u8; 3] {
    if temp_c >= 80.0 {
        [248, 113, 113] // red
    } else if temp_c >= 65.0 {
        [251, 191, 36] // amber
    } else {
        [248, 250, 252] // crisp white
    }
}
