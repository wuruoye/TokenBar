//! Direct2D + DirectWrite high-DPI taskbar capsule renderer on a premultiplied-alpha DIB surface.
use crate::taskbar::{segment_gap, Rect, Segment};
use std::{
    collections::HashMap,
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
    sync::{Mutex, OnceLock},
};
use windows::{
    core::w,
    Win32::{
        Foundation::RECT as WRect,
        Graphics::{
            Direct2D::{
                Common::{
                    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F,
                },
                D2D1CreateFactory, ID2D1Factory, ID2D1RenderTarget, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_FACTORY_TYPE_MULTI_THREADED,
                D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
                D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
                D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
            },
            DirectWrite::{
                DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
                DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
                DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_WEIGHT_REGULAR,
                DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                DWRITE_WORD_WRAPPING_NO_WRAP,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::HDC as WHdc,
        },
    },
};
use windows_sys::Win32::{
    Foundation::{HWND, POINT, SIZE},
    Graphics::Gdi::*,
    UI::WindowsAndMessaging::{UpdateLayeredWindow, ULW_ALPHA},
};

struct SendTextFormat(IDWriteTextFormat);
// DirectWrite text formats created by a shared factory are immutable after setup.
unsafe impl Send for SendTextFormat {}
unsafe impl Sync for SendTextFormat {}

struct D2DContext {
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    formats: Mutex<HashMap<(u32, i32), SendTextFormat>>,
    width_cache: Mutex<HashMap<(u32, String, String), i32>>,
}
// Direct2D multi-threaded factory and DirectWrite shared factory are thread-safe COM singletons.
unsafe impl Send for D2DContext {}
unsafe impl Sync for D2DContext {}

const MAX_TEXT_FORMAT_CACHE: usize = 32;
const MAX_LABEL_WIDTH_CACHE: usize = 256;

fn context() -> Option<&'static D2DContext> {
    static CTX: OnceLock<Option<D2DContext>> = OnceLock::new();
    CTX.get_or_init(|| unsafe {
        let d2d: ID2D1Factory =
            D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None).ok()?;
        let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
        Some(D2DContext {
            d2d,
            dwrite,
            formats: Mutex::new(HashMap::new()),
            width_cache: Mutex::new(HashMap::new()),
        })
    })
    .as_ref()
}

unsafe fn cached_text_format(
    ctx: &D2DContext,
    font_px: f32,
    weight: DWRITE_FONT_WEIGHT,
) -> Option<IDWriteTextFormat> {
    let px = font_px.max(10.0).round();
    let key = (px as u32, weight.0);
    if let Ok(cache) = ctx.formats.lock() {
        if let Some(found) = cache.get(&key) {
            return Some(found.0.clone());
        }
    }
    let created = make_text_format(&ctx.dwrite, px, weight)?;
    if let Ok(mut cache) = ctx.formats.lock() {
        if cache.len() >= MAX_TEXT_FORMAT_CACHE {
            cache.clear();
        }
        cache.insert(key, SendTextFormat(created.clone()));
    }
    Some(created)
}

fn px_dpi(value: i32, dpi: u32) -> i32 {
    ((value as i64 * dpi as i64 + 48) / 96) as i32
}

fn rgba(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a,
    }
}

unsafe fn make_text_format(
    dwrite: &IDWriteFactory,
    font_px: f32,
    weight: DWRITE_FONT_WEIGHT,
) -> Option<IDWriteTextFormat> {
    let format = dwrite
        .CreateTextFormat(
            w!("Segoe UI Variable Text"),
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            font_px.max(10.0),
            w!("zh-CN"),
        )
        .or_else(|_| {
            dwrite.CreateTextFormat(
                w!("Microsoft YaHei UI"),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font_px.max(10.0),
                w!("zh-CN"),
            )
        })
        .ok()?;
    let _ = format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
    let _ = format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    let _ = format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
    if let Ok(ellipsis) = dwrite.CreateEllipsisTrimmingSign(&format) {
        let trimming = DWRITE_TRIMMING {
            granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
            delimiter: 0,
            delimiterCount: 0,
        };
        let _ = format.SetTrimming(&trimming, &ellipsis);
    }
    Some(format)
}

unsafe fn measure_text_width(
    dwrite: &IDWriteFactory,
    format: &IDWriteTextFormat,
    text: &str,
) -> f32 {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if utf16.is_empty() {
        return 0.0;
    }
    let Ok(layout) = dwrite.CreateTextLayout(&utf16, format, 4096.0, 256.0) else {
        return 0.0;
    };
    let mut metrics = DWRITE_TEXT_METRICS::default();
    if layout.GetMetrics(&mut metrics).is_ok() {
        metrics.widthIncludingTrailingWhitespace.ceil()
    } else {
        0.0
    }
}

pub unsafe fn label_width(segment: &Segment, dpi: u32) -> i32 {
    let scale = dpi as f32 / 96.0;
    let Some(ctx) = context() else {
        return px_dpi(96, dpi);
    };
    let key = (dpi, segment.line1.clone(), segment.line2.clone());
    if let Ok(cache) = ctx.width_cache.lock() {
        if let Some(&width) = cache.get(&key) {
            return width;
        }
    }
    let size1 = (12.0 * scale).round();
    let size2 = (11.0 * scale).round();
    let Some(fmt1) = cached_text_format(ctx, size1, DWRITE_FONT_WEIGHT_SEMI_BOLD) else {
        return px_dpi(96, dpi);
    };
    // Measure line 2 with MEDIUM (500) so light/dark mode switches never clip glyphs.
    let Some(fmt2) = cached_text_format(ctx, size2, DWRITE_FONT_WEIGHT_MEDIUM) else {
        return px_dpi(96, dpi);
    };
    let w1 = measure_text_width(&ctx.dwrite, &fmt1, &segment.line1);
    let w2 = measure_text_width(&ctx.dwrite, &fmt2, &segment.line2);
    // Left dot column (21px) + right padding (10px) + 2px slack.
    let width = (w1.max(w2) + (33.0 * scale).round()) as i32;
    if let Ok(mut cache) = ctx.width_cache.lock() {
        if cache.len() >= MAX_LABEL_WIDTH_CACHE {
            cache.clear();
        }
        cache.insert(key, width);
    }
    width
}

struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
}
impl Surface {
    unsafe fn new(width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 || width > 8192 || height > 2048 {
            return None;
        }
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return None;
        }
        let mut info: BITMAPINFO = zeroed();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..zeroed()
        };
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() || bits.is_null() {
            if !bitmap.is_null() {
                DeleteObject(bitmap);
            }
            DeleteDC(dc);
            return None;
        }
        let previous = SelectObject(dc, bitmap);
        let length = width as usize * height as usize * 4;
        std::ptr::write_bytes(bits.cast::<u8>(), 0, length);
        Some(Self {
            dc,
            bitmap,
            previous,
        })
    }
}
impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

unsafe fn draw_capsule(
    rt: &ID2D1RenderTarget,
    fmt1: &IDWriteTextFormat,
    fmt2: &IDWriteTextFormat,
    segment: &Segment,
    bounds: (i32, i32, i32, i32),
    dpi: u32,
    light: bool,
) {
    let (rx, ry, rw, rh) = bounds;
    if rw <= 2 || rh <= 2 {
        return;
    }
    let scale = dpi as f32 / 96.0;
    let left = rx as f32;
    let top = ry as f32;
    let right = (rx + rw) as f32;
    let bottom = (ry + rh) as f32;
    let radius = (6.0 * scale)
        .round()
        .min(rw as f32 * 0.5)
        .min(rh as f32 * 0.5);

    let (fill_color, border_color) = match (light, segment.highlight) {
        (false, None) => (
            rgba(255, 255, 255, 18.0 / 255.0),
            rgba(255, 255, 255, 32.0 / 255.0),
        ),
        (true, None) => (
            rgba(15, 23, 42, 14.0 / 255.0),
            rgba(15, 23, 42, 28.0 / 255.0),
        ),
        (false, Some((hr, hg, hb))) => (
            rgba(hr, hg, hb, 26.0 / 255.0),
            rgba(hr, hg, hb, 150.0 / 255.0),
        ),
        (true, Some((hr, hg, hb))) => (
            rgba(hr, hg, hb, 20.0 / 255.0),
            rgba(hr, hg, hb, 155.0 / 255.0),
        ),
    };

    if let Ok(fill_brush) = rt.CreateSolidColorBrush(&fill_color, None) {
        let outer = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left,
                top,
                right,
                bottom,
            },
            radiusX: radius,
            radiusY: radius,
        };
        rt.FillRoundedRectangle(&outer, &fill_brush);
    }

    // Integer physical stroke width with exact 0.5 * stroke_w inset aligns to physical pixel edges.
    let stroke_w = (scale * 0.8).round().max(1.0);
    let inset = 0.5 * stroke_w;
    if let Ok(border_brush) = rt.CreateSolidColorBrush(&border_color, None) {
        let stroke_rect = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: left + inset,
                top: top + inset,
                right: (right - inset).max(left + inset),
                bottom: (bottom - inset).max(top + inset),
            },
            radiusX: (radius - inset).max(1.0),
            radiusY: (radius - inset).max(1.0),
        };
        rt.DrawRoundedRectangle(&stroke_rect, &border_brush, stroke_w, None);
    }

    let dot_cx = (left + 11.0 * scale).round();
    let dot_cy = (top + rh as f32 * 0.5).round();
    let dot_r = (3.5 * scale).round().max(3.0);
    let (dr, dg, db) = segment.dot_rgb;

    if segment.highlight.is_some() {
        let halo_r = dot_r + (2.5 * scale).round();
        if let Ok(halo_brush) = rt.CreateSolidColorBrush(&rgba(dr, dg, db, 44.0 / 255.0), None) {
            let halo = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: dot_cx - halo_r,
                    top: dot_cy - halo_r,
                    right: dot_cx + halo_r,
                    bottom: dot_cy + halo_r,
                },
                radiusX: halo_r,
                radiusY: halo_r,
            };
            rt.FillRoundedRectangle(&halo, &halo_brush);
        }
    }

    let dot_alpha = if segment.stale { 0.65 } else { 0.98 };
    if let Ok(dot_brush) = rt.CreateSolidColorBrush(&rgba(dr, dg, db, dot_alpha), None) {
        let dot = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: dot_cx - dot_r,
                top: dot_cy - dot_r,
                right: dot_cx + dot_r,
                bottom: dot_cy + dot_r,
            },
            radiusX: dot_r,
            radiusY: dot_r,
        };
        rt.FillRoundedRectangle(&dot, &dot_brush);
    }

    let text_left = (left + (21.0 * scale).round()).min(right - 2.0);
    let text_right = (right - (8.0 * scale).round()).max(text_left + 1.0);
    let vpad = (2.5 * scale).round();
    let mid = (top + rh as f32 * 0.5).round();
    let overlap = (1.0 * scale).round();

    let primary_color = if light {
        rgba(15, 23, 42, if segment.stale { 0.72 } else { 0.96 })
    } else {
        rgba(248, 250, 252, if segment.stale { 0.72 } else { 0.98 })
    };
    let secondary_color = if light {
        rgba(51, 65, 85, if segment.stale { 0.58 } else { 0.86 })
    } else {
        rgba(203, 213, 225, if segment.stale { 0.58 } else { 0.84 })
    };

    let u1: Vec<u16> = segment.line1.encode_utf16().collect();
    if !u1.is_empty() {
        if let Ok(brush1) = rt.CreateSolidColorBrush(&primary_color, None) {
            let r1 = D2D_RECT_F {
                left: text_left,
                top: top + vpad,
                right: text_right,
                bottom: mid + overlap,
            };
            rt.DrawText(
                &u1,
                fmt1,
                &r1,
                &brush1,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    let u2: Vec<u16> = segment.line2.encode_utf16().collect();
    if !u2.is_empty() {
        if let Ok(brush2) = rt.CreateSolidColorBrush(&secondary_color, None) {
            let r2 = D2D_RECT_F {
                left: text_left,
                top: mid - overlap,
                right: text_right,
                bottom: bottom - vpad,
            };
            rt.DrawText(
                &u2,
                fmt2,
                &r2,
                &brush2,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}

pub unsafe fn render(
    hwnd: HWND,
    segments: &[Segment],
    widths: &[i32],
    area: Rect,
    vertical: bool,
    dpi: u32,
    light: bool,
) -> bool {
    let Some(ctx) = context() else {
        return false;
    };
    let Some(surface) = Surface::new(area.width(), area.height()) else {
        return false;
    };
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        // 96 DPI maps 1.0 D2D unit directly to 1.0 physical pixel on the DIB surface.
        dpiX: 96.0,
        dpiY: 96.0,
        usage: D2D1_RENDER_TARGET_USAGE_NONE,
        minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
    };
    let Ok(dc_rt) = ctx.d2d.CreateDCRenderTarget(&props) else {
        return false;
    };
    let bind_rect = WRect {
        left: 0,
        top: 0,
        right: area.width(),
        bottom: area.height(),
    };
    if dc_rt.BindDC(WHdc(surface.dc as _), &bind_rect).is_err() {
        return false;
    }
    let scale = dpi as f32 / 96.0;
    let Some(fmt1) = cached_text_format(ctx, (12.0 * scale).round(), DWRITE_FONT_WEIGHT_SEMI_BOLD)
    else {
        return false;
    };
    let line2_weight = if light {
        DWRITE_FONT_WEIGHT_MEDIUM
    } else {
        DWRITE_FONT_WEIGHT_REGULAR
    };
    let Some(fmt2) = cached_text_format(ctx, (11.0 * scale).round(), line2_weight) else {
        return false;
    };

    let rt: ID2D1RenderTarget = match windows::core::Interface::cast(&dc_rt) {
        Ok(rt) => rt,
        Err(_) => return false,
    };

    let gap = segment_gap(dpi);
    let count = segments.len().max(1) as i32;

    rt.BeginDraw();
    rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
    rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    // Alpha = 1/255 in inter-capsule gaps prevents mouse click-through holes.
    rt.Clear(Some(&D2D1_COLOR_F {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0 / 255.0,
    }));

    for (index, segment) in segments.iter().enumerate() {
        let bounds = if vertical {
            let slot_h = area.height() / count;
            let pill_h = (slot_h - px_dpi(3, dpi)).max(px_dpi(28, dpi)).min(slot_h);
            (
                0,
                index as i32 * slot_h + (slot_h - pill_h) / 2,
                area.width(),
                pill_h,
            )
        } else {
            (
                widths[..index].iter().sum::<i32>() + gap * index as i32,
                0,
                widths[index],
                area.height(),
            )
        };
        draw_capsule(&rt, &fmt1, &fmt2, segment, bounds, dpi, light);
    }

    if rt.EndDraw(None, None).is_err() {
        return false;
    }
    GdiFlush();

    let size = SIZE {
        cx: area.width(),
        cy: area.height(),
    };
    let origin = POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    UpdateLayeredWindow(
        hwnd,
        null_mut(),
        null(),
        &size,
        surface.dc,
        &origin,
        0,
        &blend,
        ULW_ALPHA,
    ) != 0
}
