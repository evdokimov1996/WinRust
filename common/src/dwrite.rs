//! Shared DirectWrite + Direct2D text rendering onto GDI device contexts.
//!
//! Callers keep their existing `HFONT` selection (`SelectObject(dc, f)`); `draw_text`,
//! `draw_text_clipped`, and `measure_text` read the active `LOGFONTW` from `dc`, render via
//! `ID2D1DCRenderTarget` + `IDWriteFactory`, and fall back cleanly to GDI `DrawTextW` if
//! Direct2D/DirectWrite is unavailable or fails.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::null_mut;
use std::sync::OnceLock;

use windows::Win32::Foundation::RECT as WRECT;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE, D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
    D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory,
    ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_ITALIC,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_FAR,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::HDC as WHDC;
use windows::core::{PCWSTR, w};
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, AlphaBlend, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DT_CALCRECT, DeleteDC, DeleteObject, DrawTextW, GetCurrentObject, GetObjectW,
    HBITMAP, HDC, HGDIOBJ, LOGFONTW, OBJ_FONT, SelectObject, SetTextColor,
};
use windows_sys::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};

const MAX_CACHED_FORMATS: usize = 128;

// Win32 DT_* bit values used for flag parsing (kept as constants so pure tests stay platform-neutral).
const FLAG_CENTER: u32 = 0x0001;
const FLAG_RIGHT: u32 = 0x0002;
const FLAG_VCENTER: u32 = 0x0004;
const FLAG_BOTTOM: u32 = 0x0008;
const FLAG_WORDBREAK: u32 = 0x0010;
const FLAG_SINGLELINE: u32 = 0x0020;
const FLAG_NOCLIP: u32 = 0x0100;
const FLAG_END_ELLIPSIS: u32 = 0x8000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ParsedFlags {
    pub(crate) h_align: u8,
    pub(crate) v_align: u8,
    pub(crate) word_break: bool,
    pub(crate) ellipsis: bool,
    pub(crate) no_clip: bool,
}

pub(crate) fn parse_flags(flags: u32) -> ParsedFlags {
    let h_align = match flags & (FLAG_CENTER | FLAG_RIGHT) {
        FLAG_CENTER => 1,
        FLAG_RIGHT => 2,
        _ => 0,
    };
    let single = flags & FLAG_SINGLELINE != 0;
    // Matches GDI DrawTextW: DT_VCENTER and DT_BOTTOM apply only with DT_SINGLELINE.
    let v_align = if single {
        match flags & (FLAG_VCENTER | FLAG_BOTTOM) {
            FLAG_VCENTER => 1,
            FLAG_BOTTOM => 2,
            _ => 0,
        }
    } else {
        0
    };
    let word_break = !single && (flags & FLAG_WORDBREAK != 0);
    ParsedFlags {
        h_align,
        v_align,
        word_break,
        ellipsis: flags & FLAG_END_ELLIPSIS != 0,
        no_clip: flags & FLAG_NOCLIP != 0,
    }
}

/// Maps `Segoe UI Variable` to its Display optical sub-family at large sizes (`>= 24` px).
pub fn optical_face(face: &str, px: i32) -> &str {
    if px >= 24 && (face == "Segoe UI Variable Text" || face == "Segoe UI Variable") {
        "Segoe UI Variable Display"
    } else {
        face
    }
}

/// Converts a Win32 `COLORREF` (`0x00BBGGRR`) to normalized `(r, g, b)` channels.
pub(crate) fn colorref_to_rgb(color: u32) -> (f32, f32, f32) {
    (
        (color & 0xFF) as f32 / 255.0,
        ((color >> 8) & 0xFF) as f32 / 255.0,
        ((color >> 16) & 0xFF) as f32 / 255.0,
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FontSpec {
    face: String,
    px: i32,
    weight: i32,
    italic: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FormatKey {
    spec: FontSpec,
    h_align: u8,
    v_align: u8,
    word_break: bool,
    ellipsis: bool,
}

impl FormatKey {
    fn new(spec: FontSpec, flags: ParsedFlags) -> Self {
        let face = optical_face(&spec.face, spec.px).to_string();
        Self {
            spec: FontSpec { face, ..spec },
            h_align: flags.h_align,
            v_align: flags.v_align,
            word_break: flags.word_break,
            ellipsis: flags.ellipsis,
        }
    }
}

fn dwrite_dlls_present() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        let has = |dll: &str| {
            let w: Vec<u16> = dll.encode_utf16().chain([0]).collect();
            !unsafe { LoadLibraryExW(w.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) }.is_null()
        };
        has("d2d1.dll") && has("dwrite.dll")
    })
}

struct Engine {
    rt_opaque: ID2D1DCRenderTarget,
    brush_opaque: ID2D1SolidColorBrush,
    rt_alpha: Option<ID2D1DCRenderTarget>,
    brush_alpha: Option<ID2D1SolidColorBrush>,
    dw: IDWriteFactory,
    formats: HashMap<FormatKey, IDWriteTextFormat>,
}

impl Engine {
    unsafe fn create_rt(
        factory: &ID2D1Factory,
        alpha_mode: D2D1_ALPHA_MODE,
        grayscale: bool,
    ) -> Option<(ID2D1DCRenderTarget, ID2D1SolidColorBrush)> {
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            // A hardware target copies the pixels to the graphics card and back for every string: several ms each on
            // some GPUs. These are short strings on a GDI bitmap: the processor draws them at once.
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: alpha_mode,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        let rt = unsafe { factory.CreateDCRenderTarget(&props) }.ok()?;
        unsafe {
            rt.SetTextAntialiasMode(if grayscale {
                D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE
            } else {
                D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE
            });
        }
        let brush = unsafe {
            rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 }, None)
        }
        .ok()?;
        Some((rt, brush))
    }

    unsafe fn new() -> Option<Self> {
        if !dwrite_dlls_present() {
            return None;
        }
        let factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }.ok()?;
        let (rt_opaque, brush_opaque) =
            unsafe { Self::create_rt(&factory, D2D1_ALPHA_MODE_IGNORE, false) }?;
        let (rt_alpha, brush_alpha) =
            unsafe { Self::create_rt(&factory, D2D1_ALPHA_MODE_PREMULTIPLIED, true) }.unzip();
        let dw: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }.ok()?;
        Some(Self {
            rt_opaque,
            brush_opaque,
            rt_alpha,
            brush_alpha,
            dw,
            formats: HashMap::new(),
        })
    }

    unsafe fn format(&mut self, key: FormatKey) -> Option<&IDWriteTextFormat> {
        if self.formats.contains_key(&key) {
            return self.formats.get(&key);
        }
        if self.formats.len() >= MAX_CACHED_FORMATS {
            self.formats.clear();
        }
        let face_w: Vec<u16> = key.spec.face.encode_utf16().chain([0]).collect();
        let style = if key.spec.italic { DWRITE_FONT_STYLE_ITALIC } else { DWRITE_FONT_STYLE_NORMAL };
        let fmt = unsafe {
            self.dw.CreateTextFormat(
                PCWSTR(face_w.as_ptr()),
                None,
                DWRITE_FONT_WEIGHT(key.spec.weight),
                style,
                DWRITE_FONT_STRETCH_NORMAL,
                key.spec.px as f32,
                w!(""),
            )
        }
        .ok()?;
        let _ = unsafe {
            fmt.SetTextAlignment(match key.h_align {
                1 => DWRITE_TEXT_ALIGNMENT_CENTER,
                2 => DWRITE_TEXT_ALIGNMENT_TRAILING,
                _ => DWRITE_TEXT_ALIGNMENT_LEADING,
            })
        };
        let _ = unsafe {
            fmt.SetParagraphAlignment(match key.v_align {
                1 => DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                2 => DWRITE_PARAGRAPH_ALIGNMENT_FAR,
                _ => DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
            })
        };
        let _ = unsafe {
            fmt.SetWordWrapping(if key.word_break {
                DWRITE_WORD_WRAPPING_WRAP
            } else {
                DWRITE_WORD_WRAPPING_NO_WRAP
            })
        };
        if key.ellipsis {
            if let Ok(sign) = unsafe { self.dw.CreateEllipsisTrimmingSign(&fmt) } {
                let trim = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                let _ = unsafe { fmt.SetTrimming(&trim, &sign) };
            }
        }
        Some(self.formats.entry(key).or_insert(fmt))
    }
}

/// A thread that drew text keeps its Direct2D objects when it ends. Thread-local values are dropped under the loader lock, and
/// some display drivers (AMD's) stop their own threads while the last Direct3D device goes: each waits for the other for ever.
struct Kept(Option<Engine>);

impl Drop for Kept {
    fn drop(&mut self) {
        std::mem::forget(self.0.take());
    }
}

/// How many drawn strings are kept, and the largest one worth keeping (pixels).
const MAX_CACHED_TEXTS: usize = 64;
const MAX_CACHED_AREA: i32 = 400 * 100;

/// Everything the look of a string depends on, except where it goes.
#[derive(Clone, PartialEq, Eq, Hash)]
struct TextKey {
    format: FormatKey,
    text: Vec<u16>,
    color: u32,
    no_clip: bool,
    size: (i32, i32),
    at: [i32; 4], // the layout box within the clip box
}

/// A string drawn on a transparent bitmap, ready to be blended.
struct Drawn {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    used: u64,
}

impl Drop for Drawn {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
        }
    }
}

impl Drawn {
    unsafe fn new(w: i32, h: i32) -> Option<Self> {
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return None;
            }
            let mut bmi: BITMAPINFO = zeroed();
            bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            (bmi.bmiHeader.biWidth, bmi.bmiHeader.biHeight) = (w, -h);
            (bmi.bmiHeader.biPlanes, bmi.bmiHeader.biBitCount) = (1, 32);
            let mut bits = null_mut();
            let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0); // starts transparent
            if bmp.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bmp);
            Some(Self { dc, bmp, old, used: 0 })
        }
    }

    unsafe fn blend(&self, dc: HDC, x: i32, y: i32, (w, h): (i32, i32)) -> bool {
        let how = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
        unsafe { AlphaBlend(dc, x, y, w, h, self.dc, 0, 0, w, h, how) != 0 }
    }
}

/// The strings drawn last. A bar draws the same dozen again on every frame.
#[derive(Default)]
struct Texts {
    map: HashMap<TextKey, Drawn>,
    clock: u64,
}

impl Texts {
    fn get(&mut self, key: &TextKey) -> Option<&Drawn> {
        self.clock += 1;
        let d = self.map.get_mut(key)?;
        d.used = self.clock;
        Some(d)
    }

    fn put(&mut self, key: TextKey, mut d: Drawn) {
        if self.map.len() >= MAX_CACHED_TEXTS
            && let Some(oldest) = self.map.iter().min_by_key(|(_, d)| d.used).map(|(k, _)| k.clone())
        {
            self.map.remove(&oldest); // a clock with seconds must not push out the strings that stay
        }
        d.used = self.clock;
        self.map.insert(key, d);
    }
}

thread_local! {
    static TEXTS: RefCell<Texts> = RefCell::new(Texts::default());
    static ENGINE: RefCell<Kept> = const { RefCell::new(Kept(None)) };
    static PREMULTIPLIED: Cell<bool> = const { Cell::new(false) };
}

fn with_engine<R>(f: impl FnOnce(&mut Option<Engine>) -> R) -> R {
    ENGINE.with_borrow_mut(|kept| {
        let slot = &mut kept.0;
        if slot.is_none() {
            *slot = unsafe { Engine::new() };
        }
        f(slot)
    })
}

/// RAII guard that switches `draw_text` to premultiplied grayscale alpha for translucent surfaces.
pub struct PremultipliedGuard(bool);

impl Drop for PremultipliedGuard {
    fn drop(&mut self) {
        PREMULTIPLIED.set(self.0);
    }
}

/// Enables or disables premultiplied-alpha grayscale DirectWrite rendering on the current thread
/// until the returned guard is dropped.
pub fn premultiplied_scope(enabled: bool) -> PremultipliedGuard {
    PremultipliedGuard(PREMULTIPLIED.replace(enabled))
}

unsafe fn active_font(dc: HDC) -> Option<FontSpec> {
    let hfont = unsafe { GetCurrentObject(dc, OBJ_FONT as u32) };
    if hfont.is_null() {
        return None;
    }
    let mut lf: LOGFONTW = unsafe { zeroed() };
    let got = unsafe { GetObjectW(hfont, size_of::<LOGFONTW>() as i32, &mut lf as *mut _ as *mut c_void) };
    if got < size_of::<LOGFONTW>() as i32 {
        return None;
    }
    let end = lf.lfFaceName.iter().position(|&c| c == 0).unwrap_or(lf.lfFaceName.len());
    let face = String::from_utf16_lossy(&lf.lfFaceName[..end]);
    if face.is_empty() {
        return None;
    }
    let px = lf.lfHeight.unsigned_abs() as i32;
    let px = if px == 0 { 13 } else { px };
    let weight = if lf.lfWeight <= 0 { 400 } else { lf.lfWeight.clamp(1, 999) };
    Some(FontSpec { face, px, weight, italic: lf.lfItalic != 0 })
}

fn draw_options(no_clip: bool) -> D2D1_DRAW_TEXT_OPTIONS {
    let base = D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT;
    if no_clip { base } else { base | D2D1_DRAW_TEXT_OPTIONS_CLIP }
}

unsafe fn gdi_fallback(dc: HDC, text: &str, mut r: RECT, color: u32, flags: u32) {
    let w: Vec<u16> = text.encode_utf16().chain([0]).collect();
    unsafe {
        SetTextColor(dc, color);
        DrawTextW(dc, w.as_ptr(), -1, &mut r, flags);
    }
}

/// Draws `text` into `r` on `dc` using the `HFONT` currently selected in `dc`, rendered with DirectWrite.
/// Falls back to GDI `DrawTextW` if Direct2D/DirectWrite is unavailable or fails.
///
/// # Safety
/// `dc` must be a valid Win32 device context for the duration of the call.
pub unsafe fn draw_text(dc: HDC, text: &str, r: RECT, color: u32, flags: u32) -> bool {
    unsafe { draw_text_clipped(dc, text, r, r, color, flags) }
}

/// Draws `text` into `r` clipped strictly to `clip` via `BindDC` sub-rect (needed when `r` extends
/// outside a scrolled input field, because `BindDC` does not reliably honor GDI `IntersectClipRect`).
///
/// # Safety
/// `dc` must be a valid Win32 device context for the duration of the call.
pub unsafe fn draw_text_clipped(
    dc: HDC,
    text: &str,
    r: RECT,
    clip: RECT,
    color: u32,
    flags: u32,
) -> bool {
    if text.is_empty() || r.right <= r.left || r.bottom <= r.top || clip.right <= clip.left || clip.bottom <= clip.top {
        return true;
    }
    let Some(spec) = (unsafe { active_font(dc) }) else {
        unsafe { gdi_fallback(dc, text, r, color, flags) };
        return false;
    };
    let parsed = parse_flags(flags);
    let key = FormatKey::new(spec, parsed);
    let premul = PREMULTIPLIED.get();
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let (cr, cg, cb) = colorref_to_rgb(color);
    let d2d_col = D2D1_COLOR_F { r: cr, g: cg, b: cb, a: 1.0 };
    let wrc = WRECT { left: clip.left, top: clip.top, right: clip.right, bottom: clip.bottom };
    let dr = D2D_RECT_F {
        left: (r.left - clip.left) as f32,
        top: (r.top - clip.top) as f32,
        right: (r.right - clip.left) as f32,
        bottom: (r.bottom - clip.top) as f32,
    };
    let opts = draw_options(parsed.no_clip);

    // On a translucent surface the text has its own alpha: drawn once, then blended wherever it is asked for again.
    let size = (clip.right - clip.left, clip.bottom - clip.top);
    let keep = (premul && size.0.saturating_mul(size.1) <= MAX_CACHED_AREA).then(|| TextKey {
        format: key.clone(),
        text: utf16.clone(),
        color,
        no_clip: parsed.no_clip,
        size,
        at: [r.left - clip.left, r.top - clip.top, r.right - clip.left, r.bottom - clip.top],
    });
    if let Some(k) = &keep
        && TEXTS.with_borrow_mut(|t| t.get(k).is_some_and(|d| unsafe { d.blend(dc, clip.left, clip.top, size) }))
    {
        return true;
    }
    let fresh = keep.is_some().then(|| unsafe { Drawn::new(size.0, size.1) }).flatten();
    let (to, wrc) = match &fresh {
        Some(d) => (d.dc, WRECT { left: 0, top: 0, right: size.0, bottom: size.1 }),
        None => (dc, wrc),
    };

    let mut ok = with_engine(|slot| {
        let Some(eng) = slot.as_mut() else {
            return false;
        };
        let fmt = match unsafe { eng.format(key) } {
            Some(f) => f.clone(),
            None => return false,
        };
        let (rt, brush) = if premul {
            // Never fall back to opaque ClearType on translucent surfaces (avoids opaque halo).
            match (&eng.rt_alpha, &eng.brush_alpha) {
                (Some(rt), Some(br)) => (rt, br),
                _ => return false,
            }
        } else {
            (&eng.rt_opaque, &eng.brush_opaque)
        };
        if unsafe { rt.BindDC(WHDC(to as _), &wrc) }.is_err() {
            *slot = None;
            return false;
        }
        unsafe {
            rt.BeginDraw();
            brush.SetColor(&d2d_col);
            rt.DrawText(&utf16, &fmt, &dr, brush, opts, DWRITE_MEASURING_MODE_NATURAL);
        }
        if unsafe { rt.EndDraw(None, None) }.is_err() {
            *slot = None; // recreate cleanly after GPU reset / RDP reconnect
            return false;
        }
        true
    });
    if ok && let (Some(d), Some(k)) = (fresh, keep) {
        ok = unsafe { d.blend(dc, clip.left, clip.top, size) };
        if ok {
            TEXTS.with_borrow_mut(|t| t.put(k, d));
        }
    }

    if !ok {
        unsafe { gdi_fallback(dc, text, r, color, flags) };
    }
    ok
}

/// Draws a batch of strings with a single `BindDC` / `BeginDraw` / `EndDraw` pass (e.g. emoji grids).
/// Each item is `(text, rect, px, colorref)`.
///
/// # Safety
/// `dc` must be a valid Win32 device context for the duration of the call.
pub unsafe fn draw_text_batch(
    dc: HDC,
    bounds: RECT,
    face: &str,
    weight: i32,
    flags: u32,
    draws: &[(&str, RECT, i32, u32)],
) -> bool {
    if draws.is_empty() {
        return true;
    }
    let parsed = parse_flags(flags);
    let opts = draw_options(parsed.no_clip);
    let wrc = WRECT { left: bounds.left, top: bounds.top, right: bounds.right, bottom: bounds.bottom };

    with_engine(|slot| {
        let Some(eng) = slot.as_mut() else {
            return false;
        };
        let mut fmts: Vec<IDWriteTextFormat> = Vec::with_capacity(draws.len());
        for &(_, _, px, _) in draws {
            let spec = FontSpec { face: face.to_string(), px: px.max(1), weight, italic: false };
            match unsafe { eng.format(FormatKey::new(spec, parsed)) } {
                Some(f) => fmts.push(f.clone()),
                None => return false,
            }
        }
        if unsafe { eng.rt_opaque.BindDC(WHDC(dc as _), &wrc) }.is_err() {
            *slot = None;
            return false;
        }
        unsafe { eng.rt_opaque.BeginDraw() };
        for (&(ch, r, _, col), fmt) in draws.iter().zip(fmts.iter()) {
            let (cr, cg, cb) = colorref_to_rgb(col);
            let d2d_col = D2D1_COLOR_F { r: cr, g: cg, b: cb, a: 1.0 };
            let utf16: Vec<u16> = ch.encode_utf16().collect();
            let dr = D2D_RECT_F {
                left: (r.left - bounds.left) as f32,
                top: (r.top - bounds.top) as f32,
                right: (r.right - bounds.left) as f32,
                bottom: (r.bottom - bounds.top) as f32,
            };
            unsafe {
                eng.brush_opaque.SetColor(&d2d_col);
                eng.rt_opaque.DrawText(&utf16, fmt, &dr, &eng.brush_opaque, opts, DWRITE_MEASURING_MODE_NATURAL);
            }
        }
        if unsafe { eng.rt_opaque.EndDraw(None, None) }.is_err() {
            *slot = None;
            return false;
        }
        true
    })
}

/// Measures `text` using the `HFONT` currently selected in `dc` via DirectWrite `IDWriteTextLayout`.
/// Pass `max_w > 0` with `DT_WORDBREAK` for wrapped height measurement, or `0` for single-line width.
///
/// # Safety
/// `dc` must be a valid Win32 device context for the duration of the call.
pub unsafe fn measure_text(dc: HDC, text: &str, max_w: i32, flags: u32) -> (i32, i32) {
    if text.is_empty() {
        return (0, 0);
    }
    let parsed = parse_flags(flags);
    let measured = unsafe { active_font(dc) }.and_then(|spec| {
        let key = FormatKey::new(spec, parsed);
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let mw = if max_w > 0 && parsed.word_break { max_w as f32 } else { 100_000.0 };
        with_engine(|slot| {
            let eng = slot.as_mut()?;
            let fmt = unsafe { eng.format(key) }?.clone();
            let layout = unsafe { eng.dw.CreateTextLayout(&utf16, &fmt, mw, 100_000.0) }.ok()?;
            let mut m = DWRITE_TEXT_METRICS::default();
            unsafe { layout.GetMetrics(&mut m) }.ok()?;
            Some((m.widthIncludingTrailingWhitespace.ceil() as i32, m.height.ceil() as i32))
        })
    });

    if let Some(sz) = measured {
        return sz;
    }

    // GDI fallback when DirectWrite is unavailable.
    let w: Vec<u16> = text.encode_utf16().chain([0]).collect();
    let mut r = RECT { left: 0, top: 0, right: max_w.max(0), bottom: 0 };
    unsafe { DrawTextW(dc, w.as_ptr(), -1, &mut r, flags | DT_CALCRECT) };
    (r.right, r.bottom)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 240 x 40 bitmap filled with `fill`, drawn on by `f`, as pixels.
    unsafe fn canvas(fill: u32, f: impl FnOnce(HDC)) -> Vec<u32> {
        use windows_sys::Win32::Graphics::Gdi::{BITMAP, CreateFontW, GdiFlush};
        unsafe {
            let d = Drawn::new(240, 40).unwrap();
            let mut b: BITMAP = zeroed();
            GetObjectW(d.bmp, size_of::<BITMAP>() as i32, &mut b as *mut _ as *mut c_void);
            let px = std::slice::from_raw_parts_mut(b.bmBits as *mut u32, 240 * 40);
            px.fill(fill);
            let face: Vec<u16> = "Segoe UI".encode_utf16().chain([0]).collect();
            let font = CreateFontW(-20, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr());
            let old = SelectObject(d.dc, font);
            f(d.dc);
            GdiFlush();
            SelectObject(d.dc, old);
            DeleteObject(font);
            px.to_vec()
        }
    }

    #[test]
    fn a_kept_text_looks_like_a_fresh_one() {
        let _p = premultiplied_scope(true);
        let flags = FLAG_CENTER | FLAG_VCENTER | FLAG_SINGLELINE | FLAG_END_ELLIPSIS;
        let r = RECT { left: 7, top: 3, right: 220, bottom: 37 };
        for text in ["12:34:56", "Очень длинный заголовок окна, который не помещается"] {
            for bg in [0x0010_1010, 0xFF40_3020] {
                TEXTS.with_borrow_mut(|t| t.map.clear());
                let draw = |dc| assert!(unsafe { draw_text(dc, text, r, 0x00C0_E0FF, flags) });
                let first = unsafe { canvas(bg, draw) };
                assert_eq!(TEXTS.with_borrow(|t| t.map.len()), 1);
                let again = unsafe { canvas(bg, draw) };
                assert!(first == again && first.iter().any(|&p| p != bg));
                // against Direct2D drawing on the surface itself: at most a rounding step apart
                let direct = unsafe { canvas(bg, |dc| {
                    let spec = active_font(dc).unwrap();
                    with_engine(|slot| {
                        let eng = slot.as_mut().unwrap();
                        let fmt = eng.format(FormatKey::new(spec, parse_flags(flags))).unwrap().clone();
                        let (rt, br) = (eng.rt_alpha.as_ref().unwrap(), eng.brush_alpha.as_ref().unwrap());
                        let (cr, cg, cb) = colorref_to_rgb(0x00C0_E0FF);
                        rt.BindDC(WHDC(dc as _), &WRECT { left: r.left, top: r.top, right: r.right, bottom: r.bottom }).unwrap();
                        rt.BeginDraw();
                        br.SetColor(&D2D1_COLOR_F { r: cr, g: cg, b: cb, a: 1.0 });
                        let dr = D2D_RECT_F { left: 0.0, top: 0.0, right: (r.right - r.left) as f32, bottom: (r.bottom - r.top) as f32 };
                        rt.DrawText(&text.encode_utf16().collect::<Vec<_>>(), &fmt, &dr, br, draw_options(false), DWRITE_MEASURING_MODE_NATURAL);
                        rt.EndDraw(None, None).unwrap();
                    });
                }) };
                let far = first.iter().zip(&direct).flat_map(|(a, b)| a.to_le_bytes().into_iter().zip(b.to_le_bytes())).map(|(a, b)| a.abs_diff(b)).max();
                assert!(far <= Some(2), "{text}: {far:?}");
            }
        }
    }

    #[test]
    fn kept_texts_stay_few_and_keep_the_ones_in_use() {
        let _p = premultiplied_scope(true);
        let r = RECT { left: 0, top: 0, right: 100, bottom: 30 };
        unsafe { canvas(0, |dc| for i in 0..200 {
            draw_text(dc, "stays", r, 0xFFFFFF, FLAG_SINGLELINE);
            draw_text(dc, &i.to_string(), r, 0xFFFFFF, FLAG_SINGLELINE);
        }) };
        TEXTS.with_borrow(|t| {
            assert_eq!(t.map.len(), MAX_CACHED_TEXTS);
            assert!(t.map.keys().any(|k| k.text == "stays".encode_utf16().collect::<Vec<_>>()));
        });
    }

    #[test]
    fn optical_face_switches_to_display_at_large_sizes() {
        assert_eq!(optical_face("Segoe UI Variable Text", 13), "Segoe UI Variable Text");
        assert_eq!(optical_face("Segoe UI Variable Text", 23), "Segoe UI Variable Text");
        assert_eq!(optical_face("Segoe UI Variable Text", 24), "Segoe UI Variable Display");
        assert_eq!(optical_face("Segoe UI Variable", 34), "Segoe UI Variable Display");
        assert_eq!(optical_face("Segoe UI", 34), "Segoe UI");
        assert_eq!(optical_face("Consolas", 28), "Consolas");
    }

    #[test]
    fn parse_flags_decodes_alignment_wrap_and_ellipsis() {
        let f = parse_flags(FLAG_CENTER | FLAG_VCENTER | FLAG_SINGLELINE | FLAG_END_ELLIPSIS);
        assert_eq!(f.h_align, 1);
        assert_eq!(f.v_align, 1);
        assert!(!f.word_break);
        assert!(f.ellipsis);
        assert!(!f.no_clip);

        let w = parse_flags(FLAG_RIGHT | FLAG_VCENTER | FLAG_WORDBREAK | FLAG_NOCLIP);
        assert_eq!(w.h_align, 2);
        assert_eq!(w.v_align, 0); // DT_VCENTER ignored without DT_SINGLELINE
        assert!(w.word_break);
        assert!(!w.ellipsis);
        assert!(w.no_clip);
    }

    #[test]
    fn singleline_overrides_wordbreak() {
        let f = parse_flags(FLAG_SINGLELINE | FLAG_WORDBREAK);
        assert!(!f.word_break);
    }

    #[test]
    fn colorref_splits_bgr_channels() {
        let (r, g, b) = colorref_to_rgb(0x00FF_8000);
        assert!(r.abs() < 1e-6);
        assert!((g - 128.0 / 255.0).abs() < 1e-6);
        assert!((b - 1.0).abs() < 1e-6);
    }
}
