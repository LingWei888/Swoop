//! Windows screen capture with DXGI Desktop Duplication and automatic GDI fallback.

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
    CreateDXGIFactory1, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1,
    IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::core::Interface;

/// Capture `display` instantly via native GDI BitBlt (~8-15ms, zero D3D11 cold-start or
/// 120ms AcquireNextFrame timeout, respects `WDA_EXCLUDEFROMCAPTURE`), falling back to DXGI
/// only if GDI fails or returns an all-black frame.
pub fn capture_display(display: &DisplayInfo) -> Result<ScreenFrame> {
    let id = &display.id;
    match capture_gdi(display) {
        Ok(frame) if !is_all_black(&frame.bytes) => Ok(frame),
        Ok(_) => {
            debug!(display_id = %id, "GDI returned blank frame; falling back to DXGI");
            capture_dxgi(display)
        }
        Err(err) => {
            debug!(display_id = %id, error = %err, "GDI capture failed; falling back to DXGI");
            capture_dxgi(display)
        }
    }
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

fn capture_dxgi(display: &DisplayInfo) -> Result<ScreenFrame> {
    let (adapter, output) = find_dxgi_output(display)?;
    // SAFETY: Creates a D3D11 device on the matched adapter, acquires a single desktop frame,
    // copies it into a CPU-readable staging texture, and releases the frame cleanly.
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
        let rotation = dup_desc.Rotation;

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        duplication
            .AcquireNextFrame(120, &mut frame_info, &mut resource)
            .context("AcquireNextFrame")?;

        let result = (|| -> Result<ScreenFrame> {
            let tex: ID3D11Texture2D = resource.context("missing DXGI resource")?.cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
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

            context.CopyResource(&staging, &tex);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("Map staging texture")?;

            let w = desc.Width as usize;
            let h = desc.Height as usize;
            let row_pitch = mapped.RowPitch as usize;
            let mut bgra = vec![0u8; w * h * 4];
            let src_base = mapped.pData as *const u8;
            for y in 0..h {
                let src_row = std::slice::from_raw_parts(src_base.add(y * row_pitch), w * 4);
                bgra[y * w * 4..(y + 1) * w * 4].copy_from_slice(src_row);
            }
            context.Unmap(&staging, 0);

            let (upright_bgra, out_w, out_h) =
                normalize_rotation(bgra, desc.Width, desc.Height, rotation);

            Ok(ScreenFrame {
                display: display.clone(),
                width: out_w,
                height: out_h,
                bytes: upright_bgra,
                format: FrameFormat::RawBgra,
            })
        })();

        let _ = duplication.ReleaseFrame();
        result
    }
}

/// Reliable GDI desktop capture fallback (compatible with dual-GPU laptops and remote sessions).
pub fn capture_gdi(display: &DisplayInfo) -> Result<ScreenFrame> {
    let w = display.bounds.width as i32;
    let h = display.bounds.height as i32;
    if w <= 0 || h <= 0 {
        bail!("invalid display dimensions {}x{}", w, h);
    }

    // SAFETY: Standard Win32 GDI BitBlt into a top-down 32bpp DIB section, freeing all GDI handles.
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            bail!("GetDC(None) failed");
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            ReleaseDC(None, screen_dc);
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
        let dib = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0);

        let result = match dib {
            Ok(bitmap) if !bits.is_null() => {
                let prev = SelectObject(mem_dc, bitmap.into());
                let blt = BitBlt(
                    mem_dc,
                    0,
                    0,
                    w,
                    h,
                    Some(screen_dc),
                    display.bounds.x,
                    display.bounds.y,
                    SRCCOPY | CAPTUREBLT,
                );
                let out = match blt {
                    Ok(()) => {
                        let len = (w as usize) * (h as usize) * 4;
                        let bgra = std::slice::from_raw_parts(bits as *const u8, len).to_vec();
                        Ok(ScreenFrame {
                            display: display.clone(),
                            width: display.bounds.width,
                            height: display.bounds.height,
                            bytes: bgra,
                            format: FrameFormat::RawBgra,
                        })
                    }
                    Err(e) => Err(anyhow::anyhow!("GDI BitBlt failed: {e}")),
                };
                SelectObject(mem_dc, prev);
                let _ = DeleteObject(bitmap.into());
                out
            }
            Ok(bitmap) => {
                let _ = DeleteObject(bitmap.into());
                Err(anyhow::anyhow!("CreateDIBSection returned null bits"))
            }
            Err(e) => Err(anyhow::anyhow!("CreateDIBSection failed: {e}")),
        };

        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
        result
    }
}

fn is_all_black(bgra: &[u8]) -> bool {
    bgra.chunks_exact(4)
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
