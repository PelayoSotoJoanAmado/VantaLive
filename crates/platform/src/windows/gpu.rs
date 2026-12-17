// SPDX-License-Identifier: GPL-3.0-only
//! Dispositivo Direct3D 11 + DXGI para composición y codificación zero-copy en GPU.

use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIAdapter};
use windows::core::Interface;

/// Información básica del adaptador GPU activo.
#[derive(Clone, Debug)]
pub struct AdapterInfo {
    pub name: String,
    pub vendor_id: u32,
    pub dedicated_video_memory_mb: u64,
    pub video_support: bool,
}

/// Dispositivo Direct3D 11 compartido entre captura (WGC), compositor y encoder (Media Foundation).
pub struct GpuDevice {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    info: AdapterInfo,
}

impl GpuDevice {
    /// Crea un dispositivo D3D11 hardware con soporte BGRA y Video (para compartir
    /// texturas NV12/BGRA directo con Media Foundation sin copias por CPU).
    pub fn new() -> Result<Self, String> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let (device, context, video_support) =
            create_d3d11(&levels, D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT)
                .map(|(d, c)| (d, c, true))
                .or_else(|_| {
                    create_d3d11(&levels, D3D11_CREATE_DEVICE_BGRA_SUPPORT).map(|(d, c)| (d, c, false))
                })?;

        // Habilita protección multihilo en el contexto inmediato para compartirlo con
        // Windows.Graphics.Capture y el IMFDXGIDeviceManager de Media Foundation.
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            // SAFETY: `mt` es una interfaz COM válida obtenida del dispositivo recién creado.
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let info = query_adapter_info(&device, video_support)?;
        Ok(Self { device, context, info })
    }

    pub fn info(&self) -> &AdapterInfo {
        &self.info
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }
}

fn create_d3d11(
    levels: &[D3D_FEATURE_LEVEL],
    flags: windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_FLAG,
) -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    // SAFETY: `D3D11CreateDevice` escribe los punteros COM de salida en `device` y `context`
    // y lee el slice válido `levels` durante la llamada síncrona.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            flags,
            Some(levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
    }
    let device = device.ok_or_else(|| "D3D11CreateDevice returned null device".to_string())?;
    let context = context.ok_or_else(|| "D3D11CreateDevice returned null context".to_string())?;
    Ok((device, context))
}

fn query_adapter_info(device: &ID3D11Device, video_support: bool) -> Result<AdapterInfo, String> {
    let dxgi_device: IDXGIDevice = device
        .cast()
        .map_err(|e| format!("ID3D11Device -> IDXGIDevice cast failed: {e}"))?;
    // SAFETY: `dxgi_device` es un puntero COM válido; `GetAdapter` devuelve el adaptador asociado.
    let adapter: IDXGIAdapter = unsafe {
        dxgi_device
            .GetAdapter()
            .map_err(|e| format!("IDXGIDevice::GetAdapter failed: {e}"))?
    };
    // SAFETY: `adapter` es un puntero COM válido; `GetDesc` devuelve una estructura POD.
    let desc = unsafe {
        adapter
            .GetDesc()
            .map_err(|e| format!("IDXGIAdapter::GetDesc failed: {e}"))?
    };
    let end = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
    let name = String::from_utf16_lossy(&desc.Description[..end]);
    Ok(AdapterInfo {
        name,
        vendor_id: desc.VendorId,
        dedicated_video_memory_mb: (desc.DedicatedVideoMemory as u64) / (1024 * 1024),
        video_support,
    })
}
