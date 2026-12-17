// SPDX-License-Identifier: GPL-3.0-only
//! Enumeración de dispositivos en Windows (monitores DXGI, endpoints de audio
//! WASAPI) y consulta de espacio libre en disco (`GetDiskFreeSpaceExW`).

use super::gpu::GpuDevice;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_NOT_FOUND, IDXGIAdapter, IDXGIDevice};
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture, eConsole,
    eRender,
};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::core::{GUID, Interface, PCWSTR, PWSTR};

/// `PKEY_Device_FriendlyName` = `{a45c254e-df1c-4efd-8020-67d146a850e0}`, pid 14.
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

/// Información de un monitor conectado al adaptador DXGI activo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayInfo {
    pub index: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub attached_to_desktop: bool,
    pub primary: bool,
}

/// Dirección de un dispositivo de audio WASAPI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioFlow {
    Output,
    Input,
}

/// Información de un endpoint de audio activo en WASAPI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub flow: AudioFlow,
    pub is_default: bool,
}

struct ComGuard(bool);

impl ComGuard {
    fn init_multithreaded() -> Self {
        // SAFETY: Inicializa COM en el hilo actual en modo multihilo; sólo llamaremos
        // `CoUninitialize` en `Drop` si esta llamada devolvió éxito (`S_OK`/`S_FALSE`).
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Balancea exactamente el `CoInitializeEx` exitoso de `ComGuard::init_multithreaded`
            // después de liberar todas las interfaces COM locales.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Enumera los monitores conectados al adaptador DXGI del dispositivo `gpu`.
pub fn enumerate_displays(gpu: &GpuDevice) -> Result<Vec<DisplayInfo>, String> {
    let dxgi_device: IDXGIDevice = gpu
        .device()
        .cast()
        .map_err(|e| format!("ID3D11Device -> IDXGIDevice cast failed: {e}"))?;
    // SAFETY: `dxgi_device` es un puntero COM válido obtenido del `GpuDevice`.
    let adapter: IDXGIAdapter = unsafe {
        dxgi_device
            .GetAdapter()
            .map_err(|e| format!("IDXGIDevice::GetAdapter failed: {e}"))?
    };

    let mut displays = Vec::new();
    let mut index = 0u32;
    loop {
        // SAFETY: `adapter` es un puntero COM válido; `EnumOutputs` devuelve
        // `DXGI_ERROR_NOT_FOUND` cuando no quedan más salidas.
        let output = match unsafe { adapter.EnumOutputs(index) } {
            Ok(out) => out,
            Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(err) => return Err(format!("IDXGIAdapter::EnumOutputs({index}) failed: {err}")),
        };
        // SAFETY: `output` es un `IDXGIOutput` válido; `GetDesc` devuelve una estructura POD.
        let desc = unsafe {
            output
                .GetDesc()
                .map_err(|e| format!("IDXGIOutput::GetDesc({index}) failed: {e}"))?
        };
        let end = desc
            .DeviceName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.DeviceName.len());
        let name = String::from_utf16_lossy(&desc.DeviceName[..end]);
        let rect = desc.DesktopCoordinates;
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        let attached_to_desktop = desc.AttachedToDesktop.as_bool();
        let primary = attached_to_desktop && rect.left == 0 && rect.top == 0;

        displays.push(DisplayInfo {
            index,
            name,
            x: rect.left,
            y: rect.top,
            width,
            height,
            attached_to_desktop,
            primary,
        });
        index += 1;
    }

    Ok(displays)
}

/// Enumera los endpoints de audio WASAPI activos para `flow` (salida o entrada).
pub fn enumerate_audio_devices(flow: AudioFlow) -> Result<Vec<AudioDeviceInfo>, String> {
    let _com = ComGuard::init_multithreaded();

    // SAFETY: Instancia el enumerador de dispositivos multimedia de Windows tras inicializar COM.
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}"))?
    };

    let data_flow = match flow {
        AudioFlow::Output => eRender,
        AudioFlow::Input => eCapture,
    };

    // SAFETY: Consulta el endpoint por defecto (puede fallar si no hay dispositivos de ese tipo).
    let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(data_flow, eConsole) }
        .ok()
        .and_then(|dev| device_id(&dev).ok());

    // SAFETY: Enumera todos los endpoints activos para `data_flow`.
    let collection = unsafe {
        enumerator
            .EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?
    };
    // SAFETY: `collection` es un `IMMDeviceCollection` válido.
    let count = unsafe {
        collection
            .GetCount()
            .map_err(|e| format!("IMMDeviceCollection::GetCount failed: {e}"))?
    };

    let mut devices = Vec::with_capacity(count as usize);
    for i in 0..count {
        // SAFETY: `i < count`, por lo que `Item(i)` accede dentro de rango.
        let device = unsafe {
            collection
                .Item(i)
                .map_err(|e| format!("IMMDeviceCollection::Item({i}) failed: {e}"))?
        };
        let id = device_id(&device)?;
        let name = device_friendly_name(&device).unwrap_or_else(|| id.clone());
        let is_default = default_id.as_deref() == Some(id.as_str());
        devices.push(AudioDeviceInfo { id, name, flow, is_default });
    }

    Ok(devices)
}

fn device_id(device: &IMMDevice) -> Result<String, String> {
    // SAFETY: `device` es un `IMMDevice` válido; `GetId` devuelve un buffer UTF-16 asignado con CoTaskMem.
    let raw: PWSTR = unsafe {
        device
            .GetId()
            .map_err(|e| format!("IMMDevice::GetId failed: {e}"))?
    };
    // SAFETY: `raw` es una cadena UTF-16 terminada en nulo devuelta por `GetId`.
    let parsed = unsafe { raw.to_string() }.map_err(|e| format!("Invalid UTF-16 device id: {e}"));
    // SAFETY: Liberamos la memoria asignada por `IMMDevice::GetId` con `CoTaskMemFree`.
    unsafe {
        CoTaskMemFree(Some(raw.0 as *const std::ffi::c_void));
    }
    parsed
}

fn device_friendly_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: `device` es un `IMMDevice` válido; abrimos su `IPropertyStore` en modo sólo lectura.
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    // SAFETY: `store` es un `IPropertyStore` válido y `PKEY_DEVICE_FRIENDLY_NAME` es una clave estándar.
    let prop = unsafe { store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME) }.ok()?;
    let name = prop.to_string();
    if name.is_empty() { None } else { Some(name) }
}

/// Devuelve los bytes libres disponibles para el usuario en el volumen que contiene `path`.
pub fn free_space_bytes(path: &Path) -> Option<u64> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let target = if path.is_file() { path.parent().unwrap_or(path) } else { path };
    let wide: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    if wide[..wide.len() - 1].contains(&0) {
        return None;
    }
    let mut free_available: u64 = 0;
    // SAFETY: `wide` es una cadena UTF-16 terminada en nulo válida durante la llamada;
    // `free_available` es un puntero válido de salida y los otros dos parámetros son opcionales.
    let res = unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            Some(&mut free_available),
            None,
            None,
        )
    };
    res.ok().map(|()| free_available)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerate_displays_returns_at_least_one_monitor() {
        let gpu = GpuDevice::new().expect("D3D11 hardware GPU should initialize");
        let displays = enumerate_displays(&gpu).expect("DXGI output enumeration should succeed");
        assert!(!displays.is_empty(), "Expected at least one DXGI display output");
        for d in &displays {
            assert!(!d.name.is_empty(), "Display device name should not be empty");
            if d.attached_to_desktop {
                assert!(d.width > 0 && d.height > 0, "Attached display should have positive size");
            }
        }
    }

    #[test]
    fn enumerate_audio_devices_succeeds_for_outputs_and_inputs() {
        let outputs = enumerate_audio_devices(AudioFlow::Output)
            .expect("WASAPI output enumeration should succeed");
        let inputs = enumerate_audio_devices(AudioFlow::Input)
            .expect("WASAPI input enumeration should succeed");
        for dev in outputs.iter().chain(inputs.iter()) {
            assert!(!dev.id.is_empty(), "Audio device id should not be empty");
            assert!(!dev.name.is_empty(), "Audio device name should not be empty");
        }
        assert!(
            outputs.iter().all(|d| d.flow == AudioFlow::Output),
            "All output devices must have AudioFlow::Output"
        );
        assert!(
            inputs.iter().all(|d| d.flow == AudioFlow::Input),
            "All input devices must have AudioFlow::Input"
        );
    }

    #[test]
    fn free_space_bytes_works_for_valid_and_invalid_paths() {
        let temp = std::env::temp_dir();
        let bytes = free_space_bytes(&temp).expect("temp_dir should report free disk space");
        assert!(bytes > 0, "Expected non-zero free disk space on temp volume");

        let nonexistent = temp.join("midulive_nonexistent_dir_8a9f2b1c");
        assert!(
            free_space_bytes(&nonexistent).is_none(),
            "Non-existent directory should return None"
        );
        assert!(
            free_space_bytes(Path::new("")).is_none(),
            "Empty path should return None"
        );
    }
}
