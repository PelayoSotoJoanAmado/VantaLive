// SPDX-License-Identifier: GPL-3.0-only
//! Captura zero-copy de ventana específica en Windows mediante
//! `Windows.Graphics.Capture` (`IGraphicsCaptureItemInterop::CreateForWindow` +
//! `Direct3D11CaptureFramePool::CreateFreeThreaded`) sobre el mismo `ID3D11Device`
//! de `GpuDevice`.

use super::compositor::D3d11ContextLock;
use super::gpu::GpuDevice;
use std::ffi::c_void;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::IsWindow;
use windows::core::{Interface, factory};

struct WinRtGuard(bool);

impl WinRtGuard {
    fn init_multithreaded() -> Self {
        // SAFETY: Inicializa WinRT en modo MTA en el hilo actual; sólo llamaremos
        // `RoUninitialize` en `Drop` si esta llamada devolvió `S_OK` o `S_FALSE`.
        let hr = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for WinRtGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Balancea exactamente el `RoInitialize` exitoso de `init_multithreaded`.
            unsafe {
                RoUninitialize();
            }
        }
    }
}

/// Capturador GPU zero-copy de una ventana Win32 específica (`HWND`) mediante
/// `Windows.Graphics.Capture`. Entrega su último frame como `ID3D11Texture2D`
/// (`DXGI_FORMAT_B8G8R8A8_UNORM`, `D3D11_BIND_SHADER_RESOURCE`) en el mismo
/// `ID3D11Device` del compositor.
pub struct WindowCapture {
    hwnd_id: u64,
    hwnd: HWND,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    d3d_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    latest_tex: Option<ID3D11Texture2D>,
    tex_size: (u32, u32),
    _winrt: WinRtGuard,
}

impl WindowCapture {
    /// Inicia una sesión `Windows.Graphics.Capture` para la ventana identificada por `hwnd_id`.
    pub fn open(gpu: &GpuDevice, hwnd_id: u64) -> Result<Self, String> {
        Self::open_from_device(gpu.device(), gpu.context(), hwnd_id)
    }

    /// Inicia `Windows.Graphics.Capture` reutilizando directamente un `ID3D11Device` y contexto existentes.
    pub fn open_from_device(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        hwnd_id: u64,
    ) -> Result<Self, String> {
        if hwnd_id == 0 {
            return Err("WindowCapture::open received null HWND (0)".to_string());
        }
        let hwnd = HWND(hwnd_id as usize as *mut c_void);
        // SAFETY: `IsWindow` valida si `hwnd` sigue correspondiendo a una ventana existente.
        if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return Err(format!("Window 0x{hwnd_id:x} is no longer valid"));
        }

        let winrt = WinRtGuard::init_multithreaded();

        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| format!("ID3D11Device -> IDXGIDevice failed: {e}"))?;
        // SAFETY: `dxgi_device` es un puntero COM válido perteneciente a `device`.
        let inspectable = unsafe {
            CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
                .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"))?
        };
        let d3d_device: IDirect3DDevice = inspectable
            .cast()
            .map_err(|e| format!("IInspectable -> IDirect3DDevice cast failed: {e}"))?;

        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("IGraphicsCaptureItemInterop factory failed: {e}"))?;
        // SAFETY: `hwnd` fue validado con `IsWindow`; `CreateForWindow` crea el item WGC.
        let item: GraphicsCaptureItem = unsafe {
            interop
                .CreateForWindow(hwnd)
                .map_err(|e| format!("CreateForWindow(0x{hwnd_id:x}) failed: {e}"))?
        };

        let raw_size = item
            .Size()
            .map_err(|e| format!("GraphicsCaptureItem::Size failed: {e}"))?;
        let pool_size = SizeInt32 {
            Width: raw_size.Width.max(1),
            Height: raw_size.Height.max(1),
        };

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &d3d_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            pool_size,
        )
        .map_err(|e| format!("Direct3D11CaptureFramePool::CreateFreeThreaded failed: {e}"))?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("CreateCaptureSession failed: {e}"))?;

        // Opcional en Windows 11+: ocultamos el borde amarillo de captura si la API existe.
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(true);

        session
            .StartCapture()
            .map_err(|e| format!("GraphicsCaptureSession::StartCapture failed: {e}"))?;

        Ok(Self {
            hwnd_id,
            hwnd,
            device: device.clone(),
            context: context.clone(),
            d3d_device,
            _item: item,
            frame_pool,
            session,
            pool_size,
            latest_tex: None,
            tex_size: (pool_size.Width as u32, pool_size.Height as u32),
            _winrt: winrt,
        })
    }

    pub fn hwnd_id(&self) -> u64 {
        self.hwnd_id
    }

    /// Comprueba si la ventana capturada sigue existiendo en Win32.
    pub fn is_window_alive(&self) -> bool {
        // SAFETY: `IsWindow` es seguro sobre cualquier valor `HWND`.
        unsafe { IsWindow(Some(self.hwnd)).as_bool() }
    }

    /// Devuelve la última textura capturada en VRAM sin sondear nuevos frames.
    pub fn latest_texture(&self) -> Option<(&ID3D11Texture2D, u32, u32)> {
        self.latest_tex
            .as_ref()
            .map(|t| (t, self.tex_size.0, self.tex_size.1))
    }

    /// Drena todos los frames pendientes del `Direct3D11CaptureFramePool` (quedándose con el
    /// más reciente), copia zero-copy en VRAM a la textura estable interna y devuelve
    /// `Ok(true)` si llegó un frame nuevo.
    pub fn poll_frame(&mut self) -> Result<bool, String> {
        if !self.is_window_alive() {
            return Err(format!("Captured window 0x{:x} was closed", self.hwnd_id));
        }

        let mut newest = None;
        while let Ok(frame) = self.frame_pool.TryGetNextFrame() {
            if let Some(prev) = newest.replace(frame) {
                let _ = prev.Close();
            }
        }
        let Some(frame) = newest else {
            return Ok(false);
        };

        let res = (|| -> Result<bool, String> {
            let content_size = frame
                .ContentSize()
                .map_err(|e| format!("Direct3D11CaptureFrame::ContentSize failed: {e}"))?;
            let cw = content_size.Width.max(1) as u32;
            let ch = content_size.Height.max(1) as u32;

            if content_size.Width != self.pool_size.Width
                || content_size.Height != self.pool_size.Height
            {
                let next_size = SizeInt32 {
                    Width: cw as i32,
                    Height: ch as i32,
                };
                self.frame_pool
                    .Recreate(
                        &self.d3d_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        2,
                        next_size,
                    )
                    .map_err(|e| format!("Direct3D11CaptureFramePool::Recreate failed: {e}"))?;
                self.pool_size = next_size;
            }

            let surface = frame
                .Surface()
                .map_err(|e| format!("Direct3D11CaptureFrame::Surface failed: {e}"))?;
            let access: IDirect3DDxgiInterfaceAccess = surface
                .cast()
                .map_err(|e| format!("IDirect3DSurface -> IDirect3DDxgiInterfaceAccess failed: {e}"))?;
            // SAFETY: `access` envuelve la textura `ID3D11Texture2D` creada sobre `self.device`.
            let src_tex: ID3D11Texture2D = unsafe {
                access
                    .GetInterface()
                    .map_err(|e| format!("IDirect3DDxgiInterfaceAccess::GetInterface failed: {e}"))?
            };

            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: `src_tex` es una textura D3D11 válida y `src_desc` es escribible.
            unsafe {
                src_tex.GetDesc(&mut src_desc);
            }
            let copy_w = cw.min(src_desc.Width).max(1);
            let copy_h = ch.min(src_desc.Height).max(1);

            let needs_alloc = self.latest_tex.is_none() || self.tex_size != (copy_w, copy_h);
            if needs_alloc {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: copy_w,
                    Height: copy_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut dst: Option<ID3D11Texture2D> = None;
                // SAFETY: `self.device` es COM válido; reserva textura BGRA en VRAM.
                unsafe {
                    self.device
                        .CreateTexture2D(&desc, None, Some(&mut dst))
                        .map_err(|e| format!("CreateTexture2D(window capture) failed: {e}"))?;
                }
                self.latest_tex = Some(
                    dst.ok_or_else(|| "CreateTexture2D(window capture) returned null".to_string())?,
                );
                self.tex_size = (copy_w, copy_h);
            }

            if let Some(dst_tex) = self.latest_tex.as_ref() {
                let _lock = D3d11ContextLock::acquire(&self.context);
                if src_desc.Width == copy_w && src_desc.Height == copy_h {
                    // SAFETY: Ambas texturas pertenecen al mismo `ID3D11Device`, formato BGRA8 y
                    // dimensiones idénticas.
                    unsafe {
                        self.context.CopyResource(dst_tex, &src_tex);
                    }
                } else {
                    let src_box = D3D11_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: copy_w,
                        bottom: copy_h,
                        back: 1,
                    };
                    // SAFETY: `src_box` está acotado dentro de `src_desc.Width x src_desc.Height`
                    // y `dst_tex` tiene dimensiones `copy_w x copy_h`.
                    unsafe {
                        self.context.CopySubresourceRegion(
                            dst_tex,
                            0,
                            0,
                            0,
                            0,
                            &src_tex,
                            0,
                            Some(&src_box),
                        );
                    }
                }
            }
            Ok(true)
        })();

        let _ = frame.Close();
        res
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_invalid_hwnd_returns_clean_error() {
        let gpu = GpuDevice::new().expect("D3D11 GPU should initialize");
        assert!(WindowCapture::open(&gpu, 0).is_err());
        assert!(WindowCapture::open(&gpu, 0xDEAD_BEEF).is_err());
    }
}
