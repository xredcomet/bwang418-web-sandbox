#![cfg_attr(not(windows), allow(dead_code))]

pub const GRID_COLS: usize = 8;
pub const GRID_ROWS: usize = 6;
pub const GRID_POINTS: usize = GRID_COLS * GRID_ROWS; // 48
pub const MAX_WHITE_SATURATION: f32 = 0.25;
const SAFE_INSET_FRACTION: f64 = 0.15;
const MIN_CLIPPED_EXTENT_PX: i32 = 16;

/// Physical screen-space rectangle (`left..right`, `top..bottom`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn width(self) -> i32 {
        self.right - self.left
    }

    pub const fn height(self) -> i32 {
        self.bottom - self.top
    }
}

/// Supported desktop surface pixel formats for 48-point luma/saturation sampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceFormat {
    Bgra8Unorm,
    Rgba8Unorm,
    R10G10B10A2Unorm,
    Rgba16Float,
}

impl SurfaceFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Bgra8Unorm | Self::Rgba8Unorm | Self::R10G10B10A2Unorm => 4,
            Self::Rgba16Float => 8,
        }
    }
}

/// Aggregate brightness metrics computed over the 48-point safe inner grid.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridMetrics {
    pub mean_y: f32,
    pub bright_fraction: f32,
}

/// Result of a single screen-capture poll.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CapturePoll {
    Sampled(GridMetrics),
    Unchanged,
    Unavailable,
}

/// Computes the 15%-inset safe inner rectangle intersected with `monitor_rect` in virtual desktop coords.
/// Returns `None` if the client or clipped box is minimized / smaller than 16x16 physical pixels.
pub fn compute_clipped_safe_rect(client_rect: Rect, monitor_rect: Rect) -> Option<Rect> {
    let cw = client_rect.width();
    let ch = client_rect.height();
    let mw = monitor_rect.width();
    let mh = monitor_rect.height();
    if cw <= 0 || ch <= 0 || mw <= 0 || mh <= 0 {
        return None;
    }

    let inset_x = (cw as f64 * SAFE_INSET_FRACTION).round() as i32;
    let inset_y = (ch as f64 * SAFE_INSET_FRACTION).round() as i32;

    let inner = Rect {
        left: client_rect.left + inset_x,
        top: client_rect.top + inset_y,
        right: client_rect.right - inset_x,
        bottom: client_rect.bottom - inset_y,
    };

    let clipped = Rect {
        left: inner.left.max(monitor_rect.left),
        top: inner.top.max(monitor_rect.top),
        right: inner.right.min(monitor_rect.right),
        bottom: inner.bottom.min(monitor_rect.bottom),
    };

    if clipped.width() < MIN_CLIPPED_EXTENT_PX || clipped.height() < MIN_CLIPPED_EXTENT_PX {
        return None;
    }

    Some(clipped)
}

/// Computes 48 evenly spaced `(x, y)` coordinates in monitor-local physical pixels across
/// the 15%-inset central 70% x 70% viewport clipped against `monitor_rect`.
pub fn compute_safe_grid_coords(
    client_rect: Rect,
    monitor_rect: Rect,
) -> Option<[(u32, u32); GRID_POINTS]> {
    let clipped = compute_clipped_safe_rect(client_rect, monitor_rect)?;
    let max_x = (monitor_rect.width() - 1).max(0) as u32;
    let max_y = (monitor_rect.height() - 1).max(0) as u32;

    let local_left = (clipped.left - monitor_rect.left) as f64;
    let local_top = (clipped.top - monitor_rect.top) as f64;
    let w = clipped.width() as f64;
    let h = clipped.height() as f64;

    let mut coords = [(0u32, 0u32); GRID_POINTS];
    for row in 0..GRID_ROWS {
        let y = (local_top + ((row as f64 + 0.5) / GRID_ROWS as f64) * h)
            .floor()
            .clamp(0.0, max_y as f64) as u32;
        for col in 0..GRID_COLS {
            let x = (local_left + ((col as f64 + 0.5) / GRID_COLS as f64) * w)
                .floor()
                .clamp(0.0, max_x as f64) as u32;
            coords[row * GRID_COLS + col] = (x, y);
        }
    }

    Some(coords)
}

/// Converts an IEEE 754 binary16 (half-precision float) bit pattern to `f32`.
#[inline]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = ((bits >> 10) & 0x1F) as u32;
    let mant = (bits & 0x03FF) as u32;

    let out_bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Subnormal half-float
            let mut m = mant;
            let mut e: i32 = -14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            let f32_exp = ((e + 127) as u32) << 23;
            sign | f32_exp | (m << 13)
        }
    } else if exp == 0x1F {
        // Inf or NaN
        sign | 0x7F80_0000 | (mant << 13)
    } else {
        // Normalized half-float
        let f32_exp = (exp + (127 - 15)) << 23;
        sign | f32_exp | (mant << 13)
    };

    f32::from_bits(out_bits)
}

/// Converts linear scRGB (normalized to SDR white = 1.0) into clamped gamma-encoded sRGB `[0.0, 1.0]`.
#[inline]
pub fn linear_to_srgb(linear: f32) -> f32 {
    if !linear.is_finite() || linear <= 0.0 {
        return 0.0;
    }
    let c = linear.min(1.0);
    if c <= 0.003_130_8 {
        12.92 * c
    } else {
        (1.055 * c.powf(1.0 / 2.4) - 0.055).clamp(0.0, 1.0)
    }
}

/// Decodes one pixel at `pixel_bytes` into gamma-encoded sRGB `(r, g, b)` in `[0.0, 1.0]`.
#[inline]
pub fn decode_pixel(format: SurfaceFormat, pixel_bytes: &[u8]) -> (f32, f32, f32) {
    match format {
        SurfaceFormat::Bgra8Unorm => (
            pixel_bytes[2] as f32 / 255.0,
            pixel_bytes[1] as f32 / 255.0,
            pixel_bytes[0] as f32 / 255.0,
        ),
        SurfaceFormat::Rgba8Unorm => (
            pixel_bytes[0] as f32 / 255.0,
            pixel_bytes[1] as f32 / 255.0,
            pixel_bytes[2] as f32 / 255.0,
        ),
        SurfaceFormat::R10G10B10A2Unorm => {
            let word = u32::from_le_bytes([
                pixel_bytes[0],
                pixel_bytes[1],
                pixel_bytes[2],
                pixel_bytes[3],
            ]);
            let r = (word & 0x03FF) as f32 / 1023.0;
            let g = ((word >> 10) & 0x03FF) as f32 / 1023.0;
            let b = ((word >> 20) & 0x03FF) as f32 / 1023.0;
            (r, g, b)
        }
        SurfaceFormat::Rgba16Float => {
            let r_lin = f16_to_f32(u16::from_le_bytes([pixel_bytes[0], pixel_bytes[1]]));
            let g_lin = f16_to_f32(u16::from_le_bytes([pixel_bytes[2], pixel_bytes[3]]));
            let b_lin = f16_to_f32(u16::from_le_bytes([pixel_bytes[4], pixel_bytes[5]]));
            (
                linear_to_srgb(r_lin),
                linear_to_srgb(g_lin),
                linear_to_srgb(b_lin),
            )
        }
    }
}

/// Samples 48 pixels directly from a strided raw pixel buffer without copying the full image.
pub fn sample_surface(
    data: &[u8],
    row_pitch: usize,
    width: u32,
    height: u32,
    format: SurfaceFormat,
    coords: &[(u32, u32); GRID_POINTS],
) -> Option<[(f32, f32, f32); GRID_POINTS]> {
    let bpp = format.bytes_per_pixel();
    if width == 0 || height == 0 || row_pitch < (width as usize) * bpp {
        return None;
    }

    let mut samples = [(0.0f32, 0.0f32, 0.0f32); GRID_POINTS];
    for (idx, &(x, y)) in coords.iter().enumerate() {
        if x >= width || y >= height {
            return None;
        }
        let offset = (y as usize) * row_pitch + (x as usize) * bpp;
        let end = offset.checked_add(bpp)?;
        if end > data.len() {
            return None;
        }
        samples[idx] = decode_pixel(format, &data[offset..end]);
    }
    Some(samples)
}

/// Computes Rec. 709 luma `mean_y` and neutral-white `bright_fraction` across the 48 samples.
pub fn evaluate_grid_samples(samples: &[(f32, f32, f32); GRID_POINTS], t_high: f32) -> GridMetrics {
    let mut sum_y = 0.0f32;
    let mut bright_count = 0u32;

    for &(r, g, b) in samples {
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        let max_c = r.max(g).max(b);
        let min_c = r.min(g).min(b);
        let saturation = max_c - min_c;

        sum_y += y;
        if y >= t_high && saturation <= MAX_WHITE_SATURATION {
            bright_count += 1;
        }
    }

    GridMetrics {
        mean_y: sum_y / GRID_POINTS as f32,
        bright_fraction: bright_count as f32 / GRID_POINTS as f32,
    }
}

// ============================================================================
// Platform Screen Capture Backend
// ============================================================================

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ffi::c_void;
    use std::slice;
    use std::time::{Duration, Instant};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_11_0,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
        DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
        DXGI_OUTDUPL_FRAME_INFO, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
        IDXGIResource,
    };
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HGDIOBJ, HMONITOR, ReleaseDC, SRCCOPY,
        SelectObject,
    };
    use windows::core::Interface;

    const DXGI_RETRY_BACKOFF: Duration = Duration::from_millis(1_000);

    fn map_dxgi_format(fmt: DXGI_FORMAT) -> Option<SurfaceFormat> {
        match fmt {
            DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => {
                Some(SurfaceFormat::Bgra8Unorm)
            }
            DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => {
                Some(SurfaceFormat::Rgba8Unorm)
            }
            DXGI_FORMAT_R10G10B10A2_UNORM => Some(SurfaceFormat::R10G10B10A2Unorm),
            DXGI_FORMAT_R16G16B16A16_FLOAT => Some(SurfaceFormat::Rgba16Float),
            _ => None,
        }
    }

    struct DxgiDuplicator {
        monitor: isize,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        duplication: IDXGIOutputDuplication,
        staging: Option<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)>,
    }

    struct FrameReleaseGuard(IDXGIOutputDuplication);

    impl Drop for FrameReleaseGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = self.0.ReleaseFrame();
            }
        }
    }

    impl DxgiDuplicator {
        fn init_for_monitor(target_monitor: isize) -> Option<Self> {
            unsafe {
                let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
                let mut adapter_idx = 0u32;
                while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                    adapter_idx += 1;
                    let mut output_idx = 0u32;
                    while let Ok(output) = adapter.EnumOutputs(output_idx) {
                        output_idx += 1;
                        let Ok(desc) = output.GetDesc() else {
                            continue;
                        };
                        if desc.Monitor != HMONITOR(target_monitor as *mut c_void) {
                            continue;
                        }

                        let feature_levels = [
                            D3D_FEATURE_LEVEL_11_0,
                            D3D_FEATURE_LEVEL_10_1,
                            D3D_FEATURE_LEVEL_10_0,
                        ];
                        let mut device = None;
                        let mut context = None;
                        D3D11CreateDevice(
                            &adapter,
                            D3D_DRIVER_TYPE_UNKNOWN,
                            windows::Win32::Foundation::HMODULE::default(),
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                            Some(&feature_levels),
                            D3D11_SDK_VERSION,
                            Some(&mut device),
                            None,
                            Some(&mut context),
                        )
                        .ok()?;

                        let device = device?;
                        let context = context?;
                        let output1: IDXGIOutput1 = output.cast().ok()?;
                        let duplication = output1.DuplicateOutput(&device).ok()?;

                        return Some(Self {
                            monitor: target_monitor,
                            device,
                            context,
                            duplication,
                            staging: None,
                        });
                    }
                }
            }
            None
        }

        fn ensure_staging(&mut self, desc: &D3D11_TEXTURE2D_DESC) -> Option<&ID3D11Texture2D> {
            let needs_recreate = match &self.staging {
                Some((_, w, h, fmt)) => {
                    *w != desc.Width || *h != desc.Height || *fmt != desc.Format
                }
                None => true,
            };

            if needs_recreate {
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: desc.Format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut tex = None;
                unsafe {
                    self.device
                        .CreateTexture2D(&staging_desc, None, Some(&mut tex))
                        .ok()?;
                }
                self.staging = Some((tex?, desc.Width, desc.Height, desc.Format));
            }

            self.staging.as_ref().map(|(t, _, _, _)| t)
        }

        fn capture_frame(
            &mut self,
            coords: &[(u32, u32); GRID_POINTS],
            t_high: f32,
            timeout_ms: u32,
        ) -> Result<CapturePoll, ()> {
            unsafe {
                let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource: Option<IDXGIResource> = None;

                match self
                    .duplication
                    .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
                {
                    Ok(()) => {}
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        return Ok(CapturePoll::Unchanged);
                    }
                    Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                        return Err(());
                    }
                    Err(_) => {
                        return Err(());
                    }
                }

                let _release_guard = FrameReleaseGuard(self.duplication.clone());
                let Some(resource) = resource else {
                    return Ok(CapturePoll::Unchanged);
                };

                let texture: ID3D11Texture2D = resource.cast().map_err(|_| ())?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);

                let Some(surface_format) = map_dxgi_format(desc.Format) else {
                    // Exotic surface format: drop DXGI and fall back to GDI BitBlt.
                    return Err(());
                };

                let staging = self.ensure_staging(&desc).ok_or(())?.clone();
                self.context.CopyResource(&staging, &texture);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|_| ())?;

                let row_pitch = mapped.RowPitch as usize;
                let byte_len = row_pitch.saturating_mul(desc.Height as usize);
                let sampled = if !mapped.pData.is_null() && byte_len > 0 {
                    let bytes = slice::from_raw_parts(mapped.pData as *const u8, byte_len);
                    sample_surface(
                        bytes,
                        row_pitch,
                        desc.Width,
                        desc.Height,
                        surface_format,
                        coords,
                    )
                } else {
                    None
                };

                self.context.Unmap(&staging, 0);

                match sampled {
                    Some(samples) => Ok(CapturePoll::Sampled(evaluate_grid_samples(
                        &samples, t_high,
                    ))),
                    None => Ok(CapturePoll::Unavailable),
                }
            }
        }
    }

    fn capture_gdi(client_rect: Rect, monitor_rect: Rect, t_high: f32) -> CapturePoll {
        let Some(clipped) = compute_clipped_safe_rect(client_rect, monitor_rect) else {
            return CapturePoll::Unavailable;
        };

        let w = clipped.width();
        let h = clipped.height();
        if w < MIN_CLIPPED_EXTENT_PX || h < MIN_CLIPPED_EXTENT_PX {
            return CapturePoll::Unavailable;
        }

        // Compute 48-point grid local to the clipped BitBlt bitmap.
        let mut local_coords = [(0u32, 0u32); GRID_POINTS];
        for row in 0..GRID_ROWS {
            let y = (((row as f64 + 0.5) / GRID_ROWS as f64) * h as f64)
                .floor()
                .clamp(0.0, (h - 1) as f64) as u32;
            for col in 0..GRID_COLS {
                let x = (((col as f64 + 0.5) / GRID_COLS as f64) * w as f64)
                    .floor()
                    .clamp(0.0, (w - 1) as f64) as u32;
                local_coords[row * GRID_COLS + col] = (x, y);
            }
        }

        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return CapturePoll::Unavailable;
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                ReleaseDC(None, screen_dc);
                return CapturePoll::Unavailable;
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits_ptr: *mut c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0);

            let result = if let Ok(bitmap) = dib
                && !bits_ptr.is_null()
            {
                let old_obj = SelectObject(mem_dc, HGDIOBJ(bitmap.0));
                let blt_ok = BitBlt(
                    mem_dc,
                    0,
                    0,
                    w,
                    h,
                    Some(screen_dc),
                    clipped.left,
                    clipped.top,
                    SRCCOPY,
                )
                .is_ok();

                let poll = if blt_ok {
                    let row_pitch = (w as usize) * 4;
                    let byte_len = row_pitch * (h as usize);
                    let bytes = slice::from_raw_parts(bits_ptr as *const u8, byte_len);
                    match sample_surface(
                        bytes,
                        row_pitch,
                        w as u32,
                        h as u32,
                        SurfaceFormat::Bgra8Unorm,
                        &local_coords,
                    ) {
                        Some(samples) => {
                            CapturePoll::Sampled(evaluate_grid_samples(&samples, t_high))
                        }
                        None => CapturePoll::Unavailable,
                    }
                } else {
                    CapturePoll::Unavailable
                };

                SelectObject(mem_dc, old_obj);
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                poll
            } else {
                CapturePoll::Unavailable
            };

            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            result
        }
    }

    pub struct ScreenCapturer {
        dxgi: Option<DxgiDuplicator>,
        next_dxgi_retry: Option<Instant>,
    }

    impl ScreenCapturer {
        pub fn new() -> Self {
            Self {
                dxgi: None,
                next_dxgi_retry: None,
            }
        }

        pub fn using_dxgi(&self) -> bool {
            self.dxgi.is_some()
        }

        pub fn poll(
            &mut self,
            client_rect: Rect,
            monitor_rect: Rect,
            monitor_handle: isize,
            t_high: f32,
            timeout_ms: u32,
        ) -> CapturePoll {
            let Some(coords) = compute_safe_grid_coords(client_rect, monitor_rect) else {
                return CapturePoll::Unavailable;
            };

            // Re-bind DXGI if the window moved to another monitor.
            if let Some(dupl) = &self.dxgi
                && dupl.monitor != monitor_handle
            {
                self.dxgi = None;
                self.next_dxgi_retry = None;
            }

            if self.dxgi.is_none() && monitor_handle != 0 {
                let can_try = self
                    .next_dxgi_retry
                    .map(|until| Instant::now() >= until)
                    .unwrap_or(true);
                if can_try {
                    if let Some(dupl) = DxgiDuplicator::init_for_monitor(monitor_handle) {
                        self.dxgi = Some(dupl);
                        self.next_dxgi_retry = None;
                    } else {
                        self.next_dxgi_retry = Some(Instant::now() + DXGI_RETRY_BACKOFF);
                    }
                }
            }

            if let Some(dupl) = self.dxgi.as_mut() {
                match dupl.capture_frame(&coords, t_high, timeout_ms) {
                    Ok(poll) => return poll,
                    Err(()) => {
                        self.dxgi = None;
                        self.next_dxgi_retry = Some(Instant::now() + DXGI_RETRY_BACKOFF);
                    }
                }
            }

            // Seamless GDI BitBlt fallback while DXGI is unavailable or re-initializing.
            capture_gdi(client_rect, monitor_rect, t_high)
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;

    pub struct ScreenCapturer;

    impl ScreenCapturer {
        pub fn new() -> Self {
            Self
        }

        pub fn using_dxgi(&self) -> bool {
            false
        }

        pub fn poll(
            &mut self,
            _client_rect: Rect,
            _monitor_rect: Rect,
            _monitor_handle: isize,
            _t_high: f32,
            _timeout_ms: u32,
        ) -> CapturePoll {
            CapturePoll::Unavailable
        }
    }
}

pub use platform::ScreenCapturer;

#[cfg(test)]
mod tests {
    use super::*;

    fn f32_to_f16_simple(val: f32) -> u16 {
        // Test helper for positive normalized/zero/one floats
        if val <= 0.0 {
            return 0x0000;
        }
        let bits = val.to_bits();
        let exp = ((bits >> 23) & 0xFF) as i32 - 127 + 15;
        let mant = (bits >> 13) & 0x03FF;
        if exp <= 0 {
            0
        } else if exp >= 31 {
            0x7C00
        } else {
            ((exp as u16) << 10) | (mant as u16)
        }
    }

    #[test]
    fn safe_grid_insets_15_percent_and_clips_multi_monitor_bounds() {
        let monitor = Rect::new(1920, 0, 3840, 1080); // Secondary 1080p monitor
        let client = Rect::new(1920, 0, 3840, 1080);
        let coords = compute_safe_grid_coords(client, monitor).unwrap();

        // Central 70% x 70% of 1920x1080 is x in [288, 1632), y in [162, 918)
        for &(x, y) in &coords {
            assert!((288..1632).contains(&x), "x={x} outside 15% inset");
            assert!((162..918).contains(&y), "y={y} outside 15% inset");
        }

        // Partially off-screen window gets clipped strictly inside monitor-local bounds
        let partial_client = Rect::new(1500, -100, 2500, 900);
        let clipped_coords = compute_safe_grid_coords(partial_client, monitor).unwrap();
        for &(x, y) in &clipped_coords {
            assert!(x < 1920 && y < 1080);
        }

        // Minimized or tiny (< 16x16 clipped) window returns None
        assert!(compute_safe_grid_coords(Rect::new(0, 0, 0, 0), monitor).is_none());
        assert!(compute_safe_grid_coords(Rect::new(1920, 0, 1935, 15), monitor).is_none());
    }

    #[test]
    fn decodes_all_four_pixel_formats_accurately() {
        // Test white flash (~0.90 sRGB) across BGRA8, RGBA8, R10G10B10A2, and RGBA16F
        let bgra = [230u8, 230, 230, 255];
        let (r, g, b) = decode_pixel(SurfaceFormat::Bgra8Unorm, &bgra);
        assert!((r - 230.0 / 255.0).abs() < 1e-4);
        assert!((g - 230.0 / 255.0).abs() < 1e-4);
        assert!((b - 230.0 / 255.0).abs() < 1e-4);

        // Distinct RGB order check between BGRA8 and RGBA8
        let rgba = [255u8, 128, 0, 255];
        let (rr, rg, rb) = decode_pixel(SurfaceFormat::Rgba8Unorm, &rgba);
        assert!((rr - 1.0).abs() < 1e-4 && (rg - 128.0 / 255.0).abs() < 1e-4 && rb < 1e-4);
        let (br, bg, bb) = decode_pixel(SurfaceFormat::Bgra8Unorm, &rgba);
        assert!(br < 1e-4 && (bg - 128.0 / 255.0).abs() < 1e-4 && (bb - 1.0).abs() < 1e-4);

        // R10G10B10A2: R=1023, G=512, B=256
        let packed: u32 = 1023 | (512 << 10) | (256 << 20) | (3 << 30);
        let (r10, g10, b10) = decode_pixel(SurfaceFormat::R10G10B10A2Unorm, &packed.to_le_bytes());
        assert!((r10 - 1.0).abs() < 1e-4);
        assert!((g10 - 512.0 / 1023.0).abs() < 1e-3);
        assert!((b10 - 256.0 / 1023.0).abs() < 1e-3);

        // RGBA16F HDR scRGB: linear 1.0 (SDR white) -> sRGB 1.0; linear 0.5 -> sRGB ~0.735; linear 2.5 (bright HDR flash) -> clamped 1.0
        let mut hdr_bytes = [0u8; 8];
        hdr_bytes[0..2].copy_from_slice(&f32_to_f16_simple(2.5).to_le_bytes());
        hdr_bytes[2..4].copy_from_slice(&f32_to_f16_simple(0.5).to_le_bytes());
        hdr_bytes[4..6].copy_from_slice(&f32_to_f16_simple(0.0).to_le_bytes());
        hdr_bytes[6..8].copy_from_slice(&f32_to_f16_simple(1.0).to_le_bytes());
        let (rh, gh, bh) = decode_pixel(SurfaceFormat::Rgba16Float, &hdr_bytes);
        assert!((rh - 1.0).abs() < 1e-4);
        assert!((gh - 0.735).abs() < 0.01);
        assert_eq!(bh, 0.0);
    }

    #[test]
    fn sample_surface_and_evaluate_rejects_saturated_colors() {
        let width = 100u32;
        let height = 100u32;
        let rect = Rect::new(0, 0, width as i32, height as i32);
        let coords = compute_safe_grid_coords(rect, rect).unwrap();

        // Bright saturated yellow (R=1.0, G=1.0, B=0.0 -> Y = 0.9278, saturation = 1.0 > 0.25)
        let mut buf = vec![0u8; (width * height * 4) as usize];
        for px in buf.as_chunks_mut::<4>().0 {
            px[0] = 0; // B
            px[1] = 255; // G
            px[2] = 255; // R
            px[3] = 255; // A
        }
        let samples = sample_surface(
            &buf,
            (width * 4) as usize,
            width,
            height,
            SurfaceFormat::Bgra8Unorm,
            &coords,
        )
        .unwrap();
        let metrics = evaluate_grid_samples(&samples, 0.80);
        assert!(metrics.mean_y > 0.90);
        assert_eq!(
            metrics.bright_fraction, 0.0,
            "saturated bright yellow must not count as white lightning"
        );

        // Pale blue-white lightning flash (R=0.88, G=0.92, B=1.00 -> Y~0.917, sat=0.12 <= 0.25)
        for px in buf.as_chunks_mut::<4>().0 {
            px[0] = 255; // B
            px[1] = 235; // G
            px[2] = 224; // R
            px[3] = 255;
        }
        let white_samples = sample_surface(
            &buf,
            (width * 4) as usize,
            width,
            height,
            SurfaceFormat::Bgra8Unorm,
            &coords,
        )
        .unwrap();
        let white_metrics = evaluate_grid_samples(&white_samples, 0.80);
        assert!(white_metrics.mean_y > 0.90);
        assert_eq!(white_metrics.bright_fraction, 1.0);
    }
}
