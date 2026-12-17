// SPDX-License-Identifier: GPL-3.0-only
//! Media Foundation: ciclo de vida y descubrimiento de codificadores hardware (NVENC/AMF/QSV).

use windows::Win32::Media::MediaFoundation::{
    IMFActivate, MF_E_ATTRIBUTENOTFOUND, MF_VERSION, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_FRIENDLY_NAME_Attribute, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFShutdown, MFStartup,
    MFSTARTUP_FULL, MFMediaType_Video, MFVideoFormat_H264, MFVideoFormat_HEVC,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::{GUID, PWSTR};

/// Codificador de vídeo disponible en Media Foundation.
#[derive(Clone, Debug)]
pub struct VideoEncoderInfo {
    pub name: String,
    pub hardware: bool,
    pub hevc: bool,
}

/// Guardia RAII para COM + Media Foundation en el hilo actual.
pub struct MfSession {
    com_initialized: bool,
}

impl MfSession {
    pub fn start() -> Result<Self, String> {
        // SAFETY: Inicializa COM en modo multihilo en el hilo actual. Si ya estaba
        // inicializado con otro modo (`RPC_E_CHANGED_MODE`), continuamos sin desinicializarlo.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = hr.is_ok();
        // SAFETY: `MFStartup` es balanceado por `MFShutdown` en `Drop`.
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL)
                .map_err(|e| format!("MFStartup failed: {e}"))?;
        }
        Ok(Self { com_initialized })
    }
}

impl Drop for MfSession {
    fn drop(&mut self) {
        // SAFETY: Cada `MFStartup` exitoso se empareja exactamente con un `MFShutdown`.
        unsafe {
            let _ = MFShutdown();
            if self.com_initialized {
                CoUninitialize();
            }
        }
    }
}

/// Enumera los codificadores de vídeo disponibles en Media Foundation (hardware primero).
pub fn enumerate_video_encoders(hevc: bool) -> Result<Vec<VideoEncoderInfo>, String> {
    let _session = MfSession::start()?;
    let subtype = if hevc { MFVideoFormat_HEVC } else { MFVideoFormat_H264 };
    let mut out = enum_mfts(subtype, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, true, hevc)?;
    out.extend(enum_mfts(subtype, MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER, false, hevc)?);
    Ok(out)
}

fn enum_mfts(
    subtype: GUID,
    flags: windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG,
    hardware: bool,
    hevc: bool,
) -> Result<Vec<VideoEncoderInfo>, String> {
    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;

    // SAFETY: `MFTEnumEx` asigna un array COM de `count` elementos `IMFActivate` y lo devuelve
    // en `activates_ptr`, que liberamos con `CoTaskMemFree` tras leerlo.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            Some(&output_type),
            &mut activates_ptr,
            &mut count,
        )
        .map_err(|e| format!("MFTEnumEx failed: {e}"))?;
    }

    let mut encoders = Vec::with_capacity(count as usize);
    if !activates_ptr.is_null() {
        // SAFETY: `activates_ptr` apunta a `count` slots válidos asignados por `MFTEnumEx`.
        let slice = unsafe { std::slice::from_raw_parts_mut(activates_ptr, count as usize) };
        for slot in slice.iter_mut() {
            if let Some(activate) = slot.take() {
                let name = friendly_name(&activate).unwrap_or_else(|| "Unknown MFT".to_string());
                encoders.push(VideoEncoderInfo { name, hardware, hevc });
            }
        }
        // SAFETY: `activates_ptr` fue asignado por `MFTEnumEx` con el asignador COM.
        unsafe {
            CoTaskMemFree(Some(activates_ptr as *const std::ffi::c_void));
        }
    }
    Ok(encoders)
}

fn friendly_name(activate: &IMFActivate) -> Option<String> {
    let mut raw = PWSTR::null();
    let mut len: u32 = 0;
    // SAFETY: `GetAllocatedString` devuelve una cadena UTF-16 asignada por COM en `raw`.
    let res = unsafe { activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut raw, &mut len) };
    match res {
        Ok(()) if !raw.is_null() => {
            // SAFETY: `raw` apunta a `len` code units UTF-16 válidos.
            let name = unsafe { String::from_utf16_lossy(std::slice::from_raw_parts(raw.0, len as usize)) };
            // SAFETY: `raw` fue asignado por `GetAllocatedString` con `CoTaskMemAlloc`.
            unsafe {
                CoTaskMemFree(Some(raw.0 as *const std::ffi::c_void));
            }
            Some(name)
        }
        Err(e) if e.code() == MF_E_ATTRIBUTENOTFOUND => None,
        _ => None,
    }
}
