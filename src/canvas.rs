use crate::theme::Color;
use fontdue::{Font, FontSettings, Metrics};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(self) -> f32 {
        self.y + self.h
    }
    pub fn cx(self) -> f32 {
        self.x + self.w * 0.5
    }
    pub fn cy(self) -> f32 {
        self.y + self.h * 0.5
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }

    pub fn shrink(self, d: f32) -> Self {
        Self {
            x: self.x + d,
            y: self.y + d,
            w: (self.w - d * 2.0).max(0.0),
            h: (self.h - d * 2.0).max(0.0),
        }
    }

    pub fn expand(self, d: f32) -> Self {
        Self {
            x: self.x - d,
            y: self.y - d,
            w: self.w + d * 2.0,
            h: self.h + d * 2.0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ClipBox {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl ClipBox {
    pub fn intersect(self, r: Rect) -> Self {
        Self {
            x0: self.x0.max(r.x.floor() as i32),
            y0: self.y0.max(r.y.floor() as i32),
            x1: self.x1.min(r.right().ceil() as i32),
            y1: self.y1.min(r.bottom().ceil() as i32),
        }
    }
}

/// Zero-allocation software canvas borrowing softbuffer's pixel slice directly.
pub struct Canvas<'a> {
    pub pixels: &'a mut [u32],
    pub width: usize,
    pub clip: ClipBox,
}

impl<'a> Canvas<'a> {
    pub fn new(pixels: &'a mut [u32], width: usize, height: usize) -> Self {
        Self {
            pixels,
            width,
            clip: ClipBox {
                x0: 0,
                y0: 0,
                x1: width as i32,
                y1: height as i32,
            },
        }
    }

    pub fn with_clip(&mut self, rect: Rect, f: impl FnOnce(&mut Canvas<'_>)) {
        let prev = self.clip;
        self.clip = prev.intersect(rect);
        f(self);
        self.clip = prev;
    }

    #[inline]
    fn blend_px(&mut self, x: i32, y: i32, color: Color, cov: u8) {
        if cov == 0
            || x < self.clip.x0
            || x >= self.clip.x1
            || y < self.clip.y0
            || y >= self.clip.y1
        {
            return;
        }
        let idx = y as usize * self.width + x as usize;
        if let Some(p) = self.pixels.get_mut(idx) {
            *p = Color::blend_over(*p, color, cov);
        }
    }

    pub fn clear(&mut self, color: Color) {
        self.pixels.fill(color.to_xrgb());
    }

    pub fn fill_rect(&mut self, rect: Rect, color: Color) {
        if color.a == 0 {
            return;
        }
        let x0 = (rect.x.round() as i32).max(self.clip.x0);
        let y0 = (rect.y.round() as i32).max(self.clip.y0);
        let x1 = (rect.right().round() as i32).min(self.clip.x1);
        let y1 = (rect.bottom().round() as i32).min(self.clip.y1);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        if color.a == 255 {
            let val = color.to_xrgb();
            for y in y0..y1 {
                let row = y as usize * self.width;
                self.pixels[row + x0 as usize..row + x1 as usize].fill(val);
            }
        } else {
            for y in y0..y1 {
                let row = y as usize * self.width;
                for x in x0..x1 {
                    let idx = row + x as usize;
                    self.pixels[idx] = Color::blend_over(self.pixels[idx], color, 255);
                }
            }
        }
    }

    /// Vertical gradient column fill for the EQ response curve and live spectrum.
    pub fn fill_vertical_gradient_col(
        &mut self,
        x: i32,
        y_top: i32,
        y_bot: i32,
        color_top: Color,
        color_bot: Color,
    ) {
        if x < self.clip.x0 || x >= self.clip.x1 {
            return;
        }
        let (start, end, flip) = if y_top <= y_bot {
            (y_top, y_bot, false)
        } else {
            (y_bot, y_top, true)
        };
        let span = (end - start).max(1) as f32;
        let cy0 = start.max(self.clip.y0);
        let cy1 = end.min(self.clip.y1);
        for y in cy0..cy1 {
            let raw_t = (y - start) as f32 / span;
            let t = if flip { 1.0 - raw_t } else { raw_t };
            let col = color_top.lerp(color_bot, t);
            if col.a > 0 {
                let idx = y as usize * self.width + x as usize;
                self.pixels[idx] = Color::blend_over(self.pixels[idx], col, 255);
            }
        }
    }

    pub fn draw_dashed_hline(
        &mut self,
        x0: f32,
        x1: f32,
        y: f32,
        dash: f32,
        gap: f32,
        color: Color,
    ) {
        if color.a == 0 || x1 <= x0 {
            return;
        }
        let step = (dash + gap).max(1.0);
        let mut x = x0;
        while x < x1 {
            let end = (x + dash).min(x1);
            self.fill_rect(Rect::new(x, y.round(), (end - x).max(1.0), 1.0), color);
            x += step;
        }
    }

    pub fn fill_rounded_rect(&mut self, rect: Rect, radius: f32, color: Color) {
        if color.a == 0 || rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let r = radius.min(rect.w * 0.5).min(rect.h * 0.5).max(0.0);
        let x0 = (rect.x.floor() as i32).max(self.clip.x0);
        let y0 = (rect.y.floor() as i32).max(self.clip.y0);
        let x1 = (rect.right().ceil() as i32).min(self.clip.x1);
        let y1 = (rect.bottom().ceil() as i32).min(self.clip.y1);
        let hw = rect.w * 0.5;
        let hh = rect.h * 0.5;
        let cx = rect.cx();
        let cy = rect.cy();

        for y in y0..y1 {
            let dy = (y as f32 + 0.5 - cy).abs() - (hh - r);
            let row = y as usize * self.width;
            for x in x0..x1 {
                let dx = (x as f32 + 0.5 - cx).abs() - (hw - r);
                let dist = if dx > 0.0 && dy > 0.0 {
                    (dx * dx + dy * dy).sqrt() - r
                } else {
                    dx.max(dy) - r
                };
                if dist <= -0.5 {
                    let idx = row + x as usize;
                    self.pixels[idx] = Color::blend_over(self.pixels[idx], color, 255);
                } else if dist < 0.5 {
                    let cov = ((0.5 - dist) * 255.0) as u8;
                    let idx = row + x as usize;
                    self.pixels[idx] = Color::blend_over(self.pixels[idx], color, cov);
                }
            }
        }
    }

    pub fn stroke_rounded_rect(&mut self, rect: Rect, radius: f32, thickness: f32, color: Color) {
        if color.a == 0 || rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        let r = radius.min(rect.w * 0.5).min(rect.h * 0.5).max(0.0);
        let half_t = thickness * 0.5;
        let x0 = ((rect.x - half_t - 1.0).floor() as i32).max(self.clip.x0);
        let y0 = ((rect.y - half_t - 1.0).floor() as i32).max(self.clip.y0);
        let x1 = ((rect.right() + half_t + 1.0).ceil() as i32).min(self.clip.x1);
        let y1 = ((rect.bottom() + half_t + 1.0).ceil() as i32).min(self.clip.y1);
        let hw = rect.w * 0.5;
        let hh = rect.h * 0.5;
        let cx = rect.cx();
        let cy = rect.cy();

        for y in y0..y1 {
            let dy = (y as f32 + 0.5 - cy).abs() - (hh - r);
            let row = y as usize * self.width;
            for x in x0..x1 {
                let dx = (x as f32 + 0.5 - cx).abs() - (hw - r);
                let dist = if dx > 0.0 && dy > 0.0 {
                    (dx * dx + dy * dy).sqrt() - r
                } else {
                    dx.max(dy) - r
                };
                let edge_d = (dist + half_t).abs() - half_t;
                if edge_d < 0.5 {
                    let cov = ((0.5 - edge_d).clamp(0.0, 1.0) * 255.0) as u8;
                    let idx = row + x as usize;
                    self.pixels[idx] = Color::blend_over(self.pixels[idx], color, cov);
                }
            }
        }
    }

    pub fn draw_soft_glow(&mut self, rect: Rect, radius: f32, color: Color, spread: f32) {
        let layers = 5;
        for i in 1..=layers {
            let frac = i as f32 / layers as f32;
            let expand = spread * frac;
            let alpha = ((1.0 - frac) * (1.0 - frac) * color.a as f32) as u8;
            if alpha > 0 {
                self.stroke_rounded_rect(
                    rect.expand(expand),
                    radius + expand,
                    2.2,
                    color.with_alpha(alpha),
                );
            }
        }
    }

    pub fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, color: Color) {
        if color.a == 0 || radius <= 0.0 {
            return;
        }
        let x0 = ((cx - radius - 1.0).floor() as i32).max(self.clip.x0);
        let y0 = ((cy - radius - 1.0).floor() as i32).max(self.clip.y0);
        let x1 = ((cx + radius + 1.0).ceil() as i32).min(self.clip.x1);
        let y1 = ((cy + radius + 1.0).ceil() as i32).min(self.clip.y1);
        for y in y0..y1 {
            let dy = y as f32 + 0.5 - cy;
            let row = y as usize * self.width;
            for x in x0..x1 {
                let dx = x as f32 + 0.5 - cx;
                let dist = (dx * dx + dy * dy).sqrt() - radius;
                if dist < 0.5 {
                    let cov = ((0.5 - dist).clamp(0.0, 1.0) * 255.0) as u8;
                    let idx = row + x as usize;
                    self.pixels[idx] = Color::blend_over(self.pixels[idx], color, cov);
                }
            }
        }
    }

    pub fn stroke_circle(&mut self, cx: f32, cy: f32, radius: f32, thickness: f32, color: Color) {
        if color.a == 0 || radius <= 0.0 {
            return;
        }
        let half_t = thickness * 0.5;
        let bound = radius + half_t + 1.0;
        let x0 = ((cx - bound).floor() as i32).max(self.clip.x0);
        let y0 = ((cy - bound).floor() as i32).max(self.clip.y0);
        let x1 = ((cx + bound).ceil() as i32).min(self.clip.x1);
        let y1 = ((cy + bound).ceil() as i32).min(self.clip.y1);
        for y in y0..y1 {
            let dy = y as f32 + 0.5 - cy;
            let row = y as usize * self.width;
            for x in x0..x1 {
                let dx = x as f32 + 0.5 - cx;
                let edge_d = ((dx * dx + dy * dy).sqrt() - radius).abs() - half_t;
                if edge_d < 0.5 {
                    let cov = ((0.5 - edge_d).clamp(0.0, 1.0) * 255.0) as u8;
                    let idx = row + x as usize;
                    self.pixels[idx] = Color::blend_over(self.pixels[idx], color, cov);
                }
            }
        }
    }

    pub fn draw_line_aa(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        thickness: f32,
        color: Color,
    ) {
        if color.a == 0 {
            return;
        }
        let half_t = thickness * 0.5;
        let min_x = (x0.min(x1) - half_t - 1.0).floor() as i32;
        let max_x = (x0.max(x1) + half_t + 1.0).ceil() as i32;
        let min_y = (y0.min(y1) - half_t - 1.0).floor() as i32;
        let max_y = (y0.max(y1) + half_t + 1.0).ceil() as i32;
        let vx = x1 - x0;
        let vy = y1 - y0;
        let len_sq = (vx * vx + vy * vy).max(1e-6);

        for y in min_y.max(self.clip.y0)..max_y.min(self.clip.y1) {
            for x in min_x.max(self.clip.x0)..max_x.min(self.clip.x1) {
                let px = x as f32 + 0.5 - x0;
                let py = y as f32 + 0.5 - y0;
                let t = ((px * vx + py * vy) / len_sq).clamp(0.0, 1.0);
                let dx = px - vx * t;
                let dy = py - vy * t;
                let dist = (dx * dx + dy * dy).sqrt() - half_t;
                if dist < 0.5 {
                    let cov = ((0.5 - dist).clamp(0.0, 1.0) * 255.0) as u8;
                    self.blend_px(x, y, color, cov);
                }
            }
        }
    }

    pub fn fill_triangle(&mut self, p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), color: Color) {
        if color.a == 0 {
            return;
        }
        let min_x = p0.0.min(p1.0).min(p2.0).floor() as i32;
        let max_x = p0.0.max(p1.0).max(p2.0).ceil() as i32;
        let min_y = p0.1.min(p1.1).min(p2.1).floor() as i32;
        let max_y = p0.1.max(p1.1).max(p2.1).ceil() as i32;
        let edge = |a: (f32, f32), b: (f32, f32), c: (f32, f32)| -> f32 {
            (c.0 - a.0) * (b.1 - a.1) - (c.1 - a.1) * (b.0 - a.0)
        };
        let area = edge(p0, p1, p2);
        if area.abs() < 1e-4 {
            return;
        }
        let sign = if area > 0.0 { 1.0 } else { -1.0 };

        for y in min_y.max(self.clip.y0)..max_y.min(self.clip.y1) {
            for x in min_x.max(self.clip.x0)..max_x.min(self.clip.x1) {
                let mut inside = 0u8;
                for sy in [0.25_f32, 0.75] {
                    for sx in [0.25_f32, 0.75] {
                        let p = (x as f32 + sx, y as f32 + sy);
                        if edge(p0, p1, p) * sign >= 0.0
                            && edge(p1, p2, p) * sign >= 0.0
                            && edge(p2, p0, p) * sign >= 0.0
                        {
                            inside += 1;
                        }
                    }
                }
                if inside > 0 {
                    self.blend_px(x, y, color, inside * 64 - if inside == 4 { 1 } else { 0 });
                }
            }
        }
    }
}

struct CachedGlyph {
    metrics: Metrics,
    bitmap: Vec<u8>,
}

const MAX_GLYPH_CACHE: usize = 384;

pub struct FontEngine {
    regular: Option<Font>,
    semibold: Option<Font>,
    cache: HashMap<(bool, u16, char), CachedGlyph>,
}

impl FontEngine {
    pub fn new() -> Self {
        Self {
            regular: None,
            semibold: None,
            cache: HashMap::new(),
        }
    }

    fn font(&mut self, bold: bool) -> &Font {
        if bold {
            self.semibold.get_or_insert_with(|| {
                Font::from_bytes(
                    include_bytes!("../res/fonts/Poppins-SemiBold.ttf") as &[u8],
                    FontSettings::default(),
                )
                .expect("Embedded Poppins-SemiBold.ttf is valid")
            })
        } else {
            self.regular.get_or_insert_with(|| {
                Font::from_bytes(
                    include_bytes!("../res/fonts/Poppins-Regular.ttf") as &[u8],
                    FontSettings::default(),
                )
                .expect("Embedded Poppins-Regular.ttf is valid")
            })
        }
    }

    /// Drops parsed fonts and cached glyph bitmaps when hidden to tray to minimize idle RAM.
    pub fn clear_cache(&mut self) {
        self.cache.clear();
        self.cache.shrink_to_fit();
        self.regular = None;
        self.semibold = None;
    }

    fn glyph(&mut self, ch: char, size: f32, bold: bool) -> &CachedGlyph {
        let key_size = (size * 2.0).round() as u16;
        let key = (bold, key_size, ch);
        if self.cache.len() >= MAX_GLYPH_CACHE && !self.cache.contains_key(&key) {
            self.cache.clear();
        }
        if !self.cache.contains_key(&key) {
            let (metrics, bitmap) = self.font(bold).rasterize(ch, key_size as f32 * 0.5);
            self.cache.insert(key, CachedGlyph { metrics, bitmap });
        }
        &self.cache[&key]
    }

    pub fn cap_height(&mut self, size: f32, bold: bool) -> f32 {
        let h = self.glyph('H', size, bold).metrics.height as f32;
        if h > 1.0 {
            h
        } else {
            size * 0.72
        }
    }

    pub fn measure(&mut self, text: &str, size: f32, bold: bool) -> f32 {
        let mut w = 0.0_f32;
        for ch in text.chars() {
            w += self.glyph(ch, size, bold).metrics.advance_width;
        }
        w
    }

    /// Returns `(first_xmin, ink_width)` so horizontal centering aligns visual ink, not advance boxes.
    pub fn measure_visual(&mut self, text: &str, size: f32, bold: bool) -> (f32, f32) {
        let mut pen_x = 0.0_f32;
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        for ch in text.chars() {
            let m = self.glyph(ch, size, bold).metrics;
            if m.width > 0 {
                let x0 = pen_x + m.xmin as f32;
                let x1 = x0 + m.width as f32;
                min_x = min_x.min(x0);
                max_x = max_x.max(x1);
            }
            pen_x += m.advance_width;
        }
        if min_x.is_finite() && max_x >= min_x {
            (min_x, max_x - min_x)
        } else {
            (0.0, pen_x)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_at_baseline(
        &mut self,
        canvas: &mut Canvas<'_>,
        x: f32,
        baseline: f32,
        text: &str,
        size: f32,
        bold: bool,
        color: Color,
    ) -> f32 {
        let mut pen_x = x;
        for ch in text.chars() {
            let g = self.glyph(ch, size, bold);
            let gx0 = (pen_x + g.metrics.xmin as f32).round() as i32;
            let gy0 = (baseline - g.metrics.height as f32 - g.metrics.ymin as f32).round() as i32;
            let gw = g.metrics.width;
            let gh = g.metrics.height;
            for row in 0..gh {
                let py = gy0 + row as i32;
                if py < canvas.clip.y0 || py >= canvas.clip.y1 {
                    continue;
                }
                let src_row = row * gw;
                let dst_row = py as usize * canvas.width;
                for col in 0..gw {
                    let px = gx0 + col as i32;
                    if px < canvas.clip.x0 || px >= canvas.clip.x1 {
                        continue;
                    }
                    let cov = g.bitmap[src_row + col];
                    if cov > 0 {
                        let idx = dst_row + px as usize;
                        canvas.pixels[idx] = Color::blend_over(canvas.pixels[idx], color, cov);
                    }
                }
            }
            pen_x += g.metrics.advance_width;
        }
        pen_x - x
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_centered_y(
        &mut self,
        canvas: &mut Canvas<'_>,
        x: f32,
        cy: f32,
        text: &str,
        size: f32,
        bold: bool,
        color: Color,
    ) -> f32 {
        let cap_h = self.cap_height(size, bold);
        let baseline = (cy + cap_h * 0.5).round();
        self.draw_text_at_baseline(canvas, x, baseline, text, size, bold, color)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_centered(
        &mut self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        text: &str,
        size: f32,
        bold: bool,
        color: Color,
    ) {
        let (first_xmin, ink_w) = self.measure_visual(text, size, bold);
        let cap_h = self.cap_height(size, bold);
        let x = (rect.cx() - ink_w * 0.5 - first_xmin).round();
        let baseline = (rect.cy() + cap_h * 0.5).round();
        self.draw_text_at_baseline(canvas, x, baseline, text, size, bold, color);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_right_centered_y(
        &mut self,
        canvas: &mut Canvas<'_>,
        right_x: f32,
        cy: f32,
        text: &str,
        size: f32,
        bold: bool,
        color: Color,
    ) {
        let w = self.measure(text, size, bold);
        self.draw_text_centered_y(canvas, (right_x - w).round(), cy, text, size, bold, color);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_ellipsis_centered_y(
        &mut self,
        canvas: &mut Canvas<'_>,
        x: f32,
        cy: f32,
        max_w: f32,
        text: &str,
        size: f32,
        bold: bool,
        color: Color,
    ) {
        if self.measure(text, size, bold) <= max_w {
            self.draw_text_centered_y(canvas, x, cy, text, size, bold, color);
            return;
        }
        let ell = "...";
        let ell_w = self.measure(ell, size, bold);
        let mut out = String::new();
        let mut used = 0.0_f32;
        for ch in text.chars() {
            let cw = self.glyph(ch, size, bold).metrics.advance_width;
            if used + cw + ell_w > max_w {
                break;
            }
            out.push(ch);
            used += cw;
        }
        out.push_str(ell);
        self.draw_text_centered_y(canvas, x, cy, &out, size, bold, color);
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Icon {
    BrandWave,
    Power,
    Mic,
    Headphones,
    Sliders,
    Sparkles,
    Shield,
    Gauge,
    Bookmark,
    Settings,
    Refresh,
    Trash,
    Edit,
    Close,
    Check,
    ChevronDown,
    Folder,
    Revert,
    ExternalLink,
}

pub fn draw_icon(canvas: &mut Canvas<'_>, rect: Rect, icon: Icon, color: Color) {
    let cx = rect.cx();
    let cy = rect.cy();
    let r = rect.w.min(rect.h) * 0.5;
    match icon {
        Icon::BrandWave => {
            for (dx, fh) in [
                (-0.72_f32, 0.28_f32),
                (-0.36, 0.62),
                (0.0, 0.90),
                (0.36, 0.62),
                (0.72, 0.28),
            ] {
                let x = cx + dx * r;
                let h = fh * r;
                canvas.draw_line_aa(x, cy - h, x, cy + h, (r * 0.20).max(1.5), color);
            }
        }
        Icon::Power => {
            canvas.stroke_circle(cx, cy + r * 0.08, r * 0.62, 1.7, color);
            canvas.draw_line_aa(cx, cy - r * 0.78, cx, cy - r * 0.05, 1.9, color);
        }
        Icon::Mic => {
            canvas.fill_rounded_rect(
                Rect::new(cx - r * 0.3, cy - r * 0.76, r * 0.6, r * 0.96),
                r * 0.3,
                color,
            );
            canvas.draw_line_aa(cx, cy + r * 0.28, cx, cy + r * 0.74, 1.5, color);
            canvas.draw_line_aa(
                cx - r * 0.36,
                cy + r * 0.74,
                cx + r * 0.36,
                cy + r * 0.74,
                1.5,
                color,
            );
        }
        Icon::Headphones => {
            canvas.stroke_circle(cx, cy - r * 0.06, r * 0.62, 1.5, color);
            canvas.fill_rounded_rect(
                Rect::new(cx - r * 0.76, cy + r * 0.05, r * 0.34, r * 0.64),
                2.0,
                color,
            );
            canvas.fill_rounded_rect(
                Rect::new(cx + r * 0.42, cy + r * 0.05, r * 0.34, r * 0.64),
                2.0,
                color,
            );
        }
        Icon::Sliders => {
            for (dy, kx) in [(-0.48_f32, -0.25_f32), (0.0, 0.3), (0.48, -0.1)] {
                let y = cy + dy * r;
                canvas.draw_line_aa(cx - r * 0.72, y, cx + r * 0.72, y, 1.3, color);
                canvas.fill_circle(cx + kx * r, y, (r * 0.22).max(1.8), color);
            }
        }
        Icon::Sparkles => {
            canvas.fill_triangle(
                (cx, cy - r * 0.8),
                (cx - r * 0.22, cy),
                (cx + r * 0.22, cy),
                color,
            );
            canvas.fill_triangle(
                (cx, cy + r * 0.8),
                (cx - r * 0.22, cy),
                (cx + r * 0.22, cy),
                color,
            );
            canvas.fill_triangle(
                (cx - r * 0.8, cy),
                (cx, cy - r * 0.22),
                (cx, cy + r * 0.22),
                color,
            );
            canvas.fill_triangle(
                (cx + r * 0.8, cy),
                (cx, cy - r * 0.22),
                (cx, cy + r * 0.22),
                color,
            );
        }
        Icon::Shield => {
            let p0 = (cx, cy - r * 0.82);
            let p1 = (cx + r * 0.68, cy - r * 0.45);
            let p2 = (cx + r * 0.56, cy + r * 0.25);
            let p3 = (cx, cy + r * 0.82);
            let p4 = (cx - r * 0.56, cy + r * 0.25);
            let p5 = (cx - r * 0.68, cy - r * 0.45);
            for (a, b) in [(p0, p1), (p1, p2), (p2, p3), (p3, p4), (p4, p5), (p5, p0)] {
                canvas.draw_line_aa(a.0, a.1, b.0, b.1, 1.5, color);
            }
        }
        Icon::Gauge => {
            canvas.stroke_circle(cx, cy + r * 0.08, r * 0.66, 1.5, color);
            canvas.draw_line_aa(cx, cy + r * 0.14, cx + r * 0.36, cy - r * 0.34, 1.8, color);
            canvas.fill_circle(cx, cy + r * 0.14, (r * 0.16).max(1.5), color);
        }
        Icon::Bookmark => {
            let x0 = cx - r * 0.48;
            let x1 = cx + r * 0.48;
            let y0 = cy - r * 0.72;
            let y1 = cy + r * 0.72;
            canvas.draw_line_aa(x0, y0, x1, y0, 1.5, color);
            canvas.draw_line_aa(x0, y0, x0, y1, 1.5, color);
            canvas.draw_line_aa(x1, y0, x1, y1, 1.5, color);
            canvas.draw_line_aa(x0, y1, cx, cy + r * 0.26, 1.5, color);
            canvas.draw_line_aa(x1, y1, cx, cy + r * 0.26, 1.5, color);
        }
        Icon::Settings => {
            canvas.stroke_circle(cx, cy, r * 0.42, 1.7, color);
            for i in 0..6 {
                let a = i as f32 * std::f32::consts::TAU / 6.0;
                canvas.draw_line_aa(
                    cx + a.cos() * r * 0.56,
                    cy + a.sin() * r * 0.56,
                    cx + a.cos() * r * 0.8,
                    cy + a.sin() * r * 0.8,
                    1.9,
                    color,
                );
            }
        }
        Icon::Refresh | Icon::Revert => {
            canvas.stroke_circle(cx, cy, r * 0.6, 1.5, color);
            let dir = if matches!(icon, Icon::Revert) {
                -1.0
            } else {
                1.0
            };
            canvas.fill_triangle(
                (cx + dir * r * 0.35, cy - r * 0.72),
                (cx + dir * r * 0.8, cy - r * 0.24),
                (cx + dir * r * 0.2, cy - r * 0.2),
                color,
            );
        }
        Icon::Trash => {
            canvas.draw_line_aa(
                cx - r * 0.6,
                cy - r * 0.45,
                cx + r * 0.6,
                cy - r * 0.45,
                1.5,
                color,
            );
            canvas.draw_line_aa(
                cx - r * 0.25,
                cy - r * 0.68,
                cx + r * 0.25,
                cy - r * 0.68,
                1.5,
                color,
            );
            canvas.stroke_rounded_rect(
                Rect::new(cx - r * 0.45, cy - r * 0.36, r * 0.9, r * 1.04),
                1.5,
                1.3,
                color,
            );
        }
        Icon::Edit => {
            canvas.draw_line_aa(
                cx - r * 0.48,
                cy + r * 0.48,
                cx + r * 0.45,
                cy - r * 0.45,
                2.3,
                color,
            );
            canvas.fill_triangle(
                (cx - r * 0.68, cy + r * 0.68),
                (cx - r * 0.34, cy + r * 0.56),
                (cx - r * 0.56, cy + r * 0.34),
                color,
            );
        }
        Icon::Close => {
            let d = r * 0.56;
            canvas.draw_line_aa(cx - d, cy - d, cx + d, cy + d, 1.7, color);
            canvas.draw_line_aa(cx + d, cy - d, cx - d, cy + d, 1.7, color);
        }
        Icon::Check => {
            canvas.draw_line_aa(
                cx - r * 0.58,
                cy + r * 0.05,
                cx - r * 0.14,
                cy + r * 0.48,
                2.0,
                color,
            );
            canvas.draw_line_aa(
                cx - r * 0.14,
                cy + r * 0.48,
                cx + r * 0.62,
                cy - r * 0.44,
                2.0,
                color,
            );
        }
        Icon::ChevronDown => {
            canvas.draw_line_aa(cx - r * 0.48, cy - r * 0.2, cx, cy + r * 0.28, 1.6, color);
            canvas.draw_line_aa(cx, cy + r * 0.28, cx + r * 0.48, cy - r * 0.2, 1.6, color);
        }
        Icon::Folder => {
            canvas.fill_rounded_rect(
                Rect::new(cx - r * 0.76, cy - r * 0.6, r * 0.62, r * 0.34),
                1.5,
                color,
            );
            canvas.stroke_rounded_rect(
                Rect::new(cx - r * 0.76, cy - r * 0.36, r * 1.52, r * 0.98),
                2.0,
                1.4,
                color,
            );
        }
        Icon::ExternalLink => {
            canvas.stroke_rounded_rect(
                Rect::new(cx - r * 0.68, cy - r * 0.25, r * 0.95, r * 0.95),
                2.0,
                1.3,
                color,
            );
            canvas.draw_line_aa(
                cx - r * 0.05,
                cy + r * 0.05,
                cx + r * 0.66,
                cy - r * 0.66,
                1.6,
                color,
            );
            canvas.draw_line_aa(
                cx + r * 0.2,
                cy - r * 0.66,
                cx + r * 0.66,
                cy - r * 0.66,
                1.5,
                color,
            );
            canvas.draw_line_aa(
                cx + r * 0.66,
                cy - r * 0.66,
                cx + r * 0.66,
                cy - r * 0.2,
                1.5,
                color,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_font_engine_measures_poppins_and_clears_cache() {
        let mut fonts = FontEngine::new();
        let w = fonts.measure("Dynamicx Mic Processor", 14.0, true);
        assert!(w > 80.0 && w < 300.0, "unexpected Poppins width: {w}");
        fonts.clear_cache();
        assert!(fonts.cache.is_empty());
    }

    #[test]
    fn test_canvas_clipped_draw_stays_in_bounds() {
        let mut buf = vec![0u32; 64 * 64];
        let mut canvas = Canvas::new(&mut buf, 64, 64);
        canvas.clear(Color::rgb(13, 15, 20));
        canvas.with_clip(Rect::new(10.0, 10.0, 20.0, 20.0), |c| {
            c.fill_rect(Rect::new(0.0, 0.0, 64.0, 64.0), Color::rgb(79, 124, 255));
        });
        assert_eq!(buf[0], Color::rgb(13, 15, 20).to_xrgb());
        assert_eq!(buf[15 * 64 + 15], Color::rgb(79, 124, 255).to_xrgb());
    }

    #[test]
    fn test_font_engine_centered_text_ink_bounds_are_centered() {
        let mut fonts = FontEngine::new();
        let (w, h) = (120usize, 40usize);
        let mut buf = vec![0u32; w * h];
        let mut canvas = Canvas::new(&mut buf, w, h);
        fonts.draw_text_centered(
            &mut canvas,
            Rect::new(0.0, 0.0, w as f32, h as f32),
            "BOOST",
            12.0,
            true,
            Color::WHITE,
        );
        let (mut min_x, mut max_x, mut min_y, mut max_y) = (w, 0, h, 0);
        for y in 0..h {
            for x in 0..w {
                if buf[y * w + x] != 0 {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        assert!(max_x > min_x && max_y > min_y);
        let cx = (min_x + max_x) as f32 * 0.5;
        let cy = (min_y + max_y) as f32 * 0.5;
        assert!((cx - 60.0).abs() <= 1.5, "horizontal center off: {cx}");
        assert!((cy - 20.0).abs() <= 1.5, "vertical center off: {cy}");
    }
}
