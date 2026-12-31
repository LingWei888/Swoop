//! Windows screen capture with persistent reusable DXGI Desktop Duplication
//! and reusable-buffer GDI fallback (zero per-frame D3D11/DIB allocation churn).

#![allow(unsafe_code)]

use anyhow::{Context, Result, bail};
use swoop_vision::{DisplayInfo, FrameFormat, ScreenFrame};
use tracing::debug;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE90,
    DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows::core::Interface;

/// Persistent single-threaded display capturer that reuses a live DXGI Desktop Duplication
/// session (and persistent CPU staging texture) with automatic fallback to a reusable-DIB GDI
/// session when DXGI is unavailable (e.g. RDP, dual-GPU mismatch, or protected desktop).
pub struct DisplayCapturer {
    display_id: String,
    bounds: (i32, i32, u32, u32),
    dxgi: Option<DxgiSession>,
    dxgi_disabled: bool,
    gdi: Option<GdiSession>,
    last_frame: Option<ScreenFrame>,
}

impl Default for DisplayCapturer {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplayCapturer {
    pub fn new() -> Self {
        Self {
            display_id: String::new(),
            bounds: (0, 0, 0, 0),
            dxgi: None,
            dxgi_disabled: false,
            gdi: None,
            last_frame: None,
        }
    }

    /// Release all GPU/GDI handles when the agent becomes idle.
    pub fn reset(&mut self) {
        self.dxgi = None;
        self.gdi = None;
        self.last_frame = None;
        self.dxgi_disabled = false;
        self.display_id.clear();
        self.bounds = (0, 0, 0, 0);
    }

    /// Capture `display` using the persistent DXGI session when available, falling back to
    /// reusable-buffer GDI if DXGI cannot initialize or returns a blank frame.
    /// `timeout_ms` bounds how long DXGI waits for a new desktop frame before reusing the last
    /// captured frame (0 = non-blocking poll).
    pub fn capture(&mut self, display: &DisplayInfo, timeout_ms: u32) -> Result<ScreenFrame> {
        let key_bounds = (
            display.bounds.x,
            display.bounds.y,
            display.bounds.width,
            display.bounds.height,
        );
        if self.display_id != display.id || self.bounds != key_bounds {
            self.reset();
            self.display_id = display.id.clone();
            self.bounds = key_bounds;
        }

        let id = &display.id;
        if !self.dxgi_disabled {
            if self.dxgi.is_none() {
                match DxgiSession::open(display) {
                    Ok(session) => {
                        self.dxgi = Some(session);
                    }
                    Err(err) => {
                        debug!(
                            display_id = %id,
                            error = %err,
                            "DXGI desktop duplication unavailable; using reusable GDI session"
                        );
                        self.dxgi_disabled = true;
                    }
                }
            }

            if let Some(session) = self.dxgi.as_mut() {
                match session.grab(display, timeout_ms) {
                    Ok(DxgiGrab::NewFrame(frame)) if !is_all_black(&frame.bytes) => {
                        self.last_frame = Some(frame.clone());
                        return Ok(frame);
                    }
                    Ok(DxgiGrab::Unchanged) => {
                        if let Some(prev) = &self.last_frame {
                            return Ok(prev.clone());
                        }
                        // First DXGI poll timed out before any desktop repaint; seed once via reusable GDI
                        // so callers never see an empty frame or wait 120ms for a static desktop.
                    }
                    Ok(DxgiGrab::NewFrame(_)) => {
                        debug!(
                            display_id = %id,
                            "DXGI returned blank frame; falling back to reusable GDI"
                        );
                        self.dxgi = None;
                        self.dxgi_disabled = true;
                    }
                    Err(DxgiGrabError::AccessLost) => {
                        debug!(
                            display_id = %id,
                            "DXGI access lost; recreating duplication session"
                        );
                        self.dxgi = None;
                        self.last_frame = None;
                    }
                    Err(DxgiGrabError::Fatal(err)) => {
                        debug!(
                            display_id = %id,
                            error = %err,
                            "DXGI grab failed; falling back to reusable GDI"
                        );
                        self.dxgi = None;
                        self.dxgi_disabled = true;
                    }
                }
            }
        }

        // Reusable GDI fallback (zero per-frame CreateCompatibleDC / CreateDIBSection churn).
        if self.gdi.is_none() {
            self.gdi = Some(GdiSession::open(
                display.bounds.width as i32,
                display.bounds.height as i32,
            )?);
        }
        let gdi = self.gdi.as_mut().context("GDI capture session missing")?;
        let frame = gdi.grab(display)?;
        self.last_frame = Some(frame.clone());
        Ok(frame)
    }
}

enum DxgiGrab {
    NewFrame(ScreenFrame),
    Unchanged,
}

enum DxgiGrabError {
    AccessLost,
    Fatal(anyhow::Error),
}

struct DxgiSession {
    _device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    rotation: DXGI_MODE_ROTATION,
    tex_w: u32,
    tex_h: u32,
    scratch: Vec<u8>,
}

impl DxgiSession {
    fn open(display: &DisplayInfo) -> Result<Self> {
        let (adapter, output) = find_dxgi_output(display)?;
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice")?;

            let device = device.context("D3D11 device missing")?;
            let context = context.context("D3D11 context missing")?;
            let duplication = output
                .DuplicateOutput(&device)
                .context("IDXGIOutput1::DuplicateOutput")?;
            let dup_desc = duplication.GetDesc();
            let tex_w = dup_desc.ModeDesc.Width.max(1);
            let tex_h = dup_desc.ModeDesc.Height.max(1);

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: tex_w,
                Height: tex_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .context("CreateTexture2D staging")?;
            let staging = staging.context("staging texture missing")?;

            Ok(Self {
                _device: device,
                context,
                duplication,
                staging,
                rotation: dup_desc.Rotation,
                tex_w,
                tex_h,
                scratch: vec![0u8; (tex_w as usize) * (tex_h as usize) * 4],
            })
        }
    }

    fn grab(
        &mut self,
        display: &DisplayInfo,
        timeout_ms: u32,
    ) -> std::result::Result<DxgiGrab, DxgiGrabError> {
        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            if let Err(err) =
                self.duplication
                    .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
            {
                let code = err.code();
                if code == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(DxgiGrab::Unchanged);
                }
                if code == DXGI_ERROR_ACCESS_LOST {
                    return Err(DxgiGrabError::AccessLost);
                }
                return Err(DxgiGrabError::Fatal(
                    anyhow::Error::new(err).context("AcquireNextFrame"),
                ));
            }

            let res = (|| -> Result<ScreenFrame> {
                let tex: ID3D11Texture2D = resource.context("missing DXGI resource")?.cast()?;
                self.context.CopyResource(&self.staging, &tex);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .context("Map staging texture")?;

                let w = self.tex_w as usize;
                let h = self.tex_h as usize;
                let row_pitch = mapped.RowPitch as usize;
                let needed = w * h * 4;
                if self.scratch.len() != needed {
                    self.scratch.resize(needed, 0);
                }
                let src_base = mapped.pData as *const u8;
                if row_pitch == w * 4 {
                    let src = std::slice::from_raw_parts(src_base, needed);
                    self.scratch.copy_from_slice(src);
                } else {
                    for y in 0..h {
                        let src_row =
                            std::slice::from_raw_parts(src_base.add(y * row_pitch), w * 4);
                        self.scratch[y * w * 4..(y + 1) * w * 4].copy_from_slice(src_row);
                    }
                }
                self.context.Unmap(&self.staging, 0);

                let (upright_bgra, out_w, out_h) =
                    normalize_rotation(self.scratch.clone(), self.tex_w, self.tex_h, self.rotation);
                Ok(ScreenFrame {
                    display: display.clone(),
                    width: out_w,
                    height: out_h,
                    bytes: upright_bgra,
                    format: FrameFormat::RawBgra,
                })
            })();

            let _ = self.duplication.ReleaseFrame();
            match res {
                Ok(frame) => Ok(DxgiGrab::NewFrame(frame)),
                Err(err) => Err(DxgiGrabError::Fatal(err)),
            }
        }
    }
}

struct GdiSession {
    mem_dc: HDC,
    bitmap: HBITMAP,
    prev_obj: HGDIOBJ,
    bits: *const u8,
    width: i32,
    height: i32,
}

impl GdiSession {
    fn open(w: i32, h: i32) -> Result<Self> {
        if w <= 0 || h <= 0 {
            bail!("invalid display dimensions {}x{}", w, h);
        }
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                bail!("GetDC(None) failed");
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            ReleaseDC(None, screen_dc);
            if mem_dc.is_invalid() {
                bail!("CreateCompatibleDC failed");
            }

            let header = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let bmi = BITMAPINFO {
                bmiHeader: header,
                ..Default::default()
            };

            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bitmap =
                match CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                    Ok(bmp) if !bits.is_null() => bmp,
                    Ok(bmp) => {
                        let _ = DeleteObject(bmp.into());
                        let _ = DeleteDC(mem_dc);
                        bail!("CreateDIBSection returned null bits");
                    }
                    Err(err) => {
                        let _ = DeleteDC(mem_dc);
                        return Err(anyhow::anyhow!("CreateDIBSection failed: {err}"));
                    }
                };
            let prev_obj = SelectObject(mem_dc, bitmap.into());
            Ok(Self {
                mem_dc,
                bitmap,
                prev_obj,
                bits: bits as *const u8,
                width: w,
                height: h,
            })
        }
    }

    fn grab(&mut self, display: &DisplayInfo) -> Result<ScreenFrame> {
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                bail!("GetDC(None) failed");
            }
            let blt = BitBlt(
                self.mem_dc,
                0,
                0,
                self.width,
                self.height,
                Some(screen_dc),
                display.bounds.x,
                display.bounds.y,
                SRCCOPY | CAPTUREBLT,
            );
            ReleaseDC(None, screen_dc);
            blt.map_err(|e| anyhow::anyhow!("GDI BitBlt failed: {e}"))?;
            let len = (self.width as usize) * (self.height as usize) * 4;
            let bgra = std::slice::from_raw_parts(self.bits, len).to_vec();
            Ok(ScreenFrame {
                display: display.clone(),
                width: display.bounds.width,
                height: display.bounds.height,
                bytes: bgra,
                format: FrameFormat::RawBgra,
            })
        }
    }
}

impl Drop for GdiSession {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.prev_obj);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

/// One-shot display capture helper (prefers GDI for instant single-frame grab with DXGI fallback).
pub fn capture_display(display: &DisplayInfo) -> Result<ScreenFrame> {
    let mut cap = DisplayCapturer::new();
    cap.dxgi_disabled = true;
    match cap.capture(display, 0) {
        Ok(frame) if !is_all_black(&frame.bytes) => Ok(frame),
        _ => {
            cap.reset();
            cap.capture(display, 120)
        }
    }
}

/// Reliable GDI desktop capture fallback (compatible with dual-GPU laptops and remote sessions).
pub fn capture_gdi(display: &DisplayInfo) -> Result<ScreenFrame> {
    let mut gdi = GdiSession::open(display.bounds.width as i32, display.bounds.height as i32)?;
    gdi.grab(display)
}

fn find_dxgi_output(display: &DisplayInfo) -> Result<(IDXGIAdapter1, IDXGIOutput1)> {
    // SAFETY: Standard DXGI adapter/output enumeration.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
        for adapter_idx in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(adapter_idx) else {
                break;
            };
            for output_idx in 0.. {
                let Ok(output) = adapter.EnumOutputs(output_idx) else {
                    break;
                };
                let desc = output.GetDesc().context("IDXGIOutput::GetDesc")?;
                let r = desc.DesktopCoordinates;
                if r.left == display.bounds.x
                    && r.top == display.bounds.y
                    && (r.right - r.left) == display.bounds.width as i32
                    && (r.bottom - r.top) == display.bounds.height as i32
                {
                    return Ok((adapter, output.cast()?));
                }
            }
        }
    }
    bail!("no matching DXGI output for display {}", display.id)
}

fn is_all_black(bgra: &[u8]) -> bool {
    bgra.as_chunks::<4>()
        .0
        .iter()
        .step_by(64)
        .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0)
}

fn normalize_rotation(
    px: Vec<u8>,
    w: u32,
    h: u32,
    rotation: DXGI_MODE_ROTATION,
) -> (Vec<u8>, u32, u32) {
    let (sw, sh) = (w as usize, h as usize);
    let (out_w, out_h) = match rotation {
        DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270 => (h, w),
        DXGI_MODE_ROTATION_ROTATE180 => (w, h),
        _ => return (px, w, h),
    };

    let (dw, dh) = (out_w as usize, out_h as usize);
    let mut out = vec![0u8; px.len()];
    for y in 0..dh {
        for x in 0..dw {
            let src_idx = match rotation {
                DXGI_MODE_ROTATION_ROTATE90 => (sh - 1 - x) * sw + y,
                DXGI_MODE_ROTATION_ROTATE180 => (sh - 1 - y) * sw + (sw - 1 - x),
                DXGI_MODE_ROTATION_ROTATE270 => x * sw + (sw - 1 - y),
                _ => y * sw + x,
            };
            let dst_off = (y * dw + x) * 4;
            let src_off = src_idx * 4;
            out[dst_off..dst_off + 4].copy_from_slice(&px[src_off..src_off + 4]);
        }
    }
    (out, out_w, out_h)
}
