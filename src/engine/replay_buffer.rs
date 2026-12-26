//! Replay Buffer circular en RAM (100 % Rust seguro).
//!
//! Almacena los paquetes ya codificados (H.264/HEVC + AAC) de los últimos `N`
//! segundos (`30 / 60 / 90 / 120 s`) con 0 escrituras a disco hasta que el
//! usuario guarda un clip. La poda garantiza que el buffer empiece siempre en
//! un keyframe de vídeo para que el `.mp4` resultante se reproduzca limpio
//! desde el primer fotograma.

use super::flv::{MediaPacket, PacketKind, StreamInfo};
use super::output::Headers;
use super::recorder::write_mp4_packets;
use anyhow::Result;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

/// Duraciones soportadas en la UI (en segundos).
pub const REPLAY_BUFFER_DURATIONS: [u32; 4] = [30, 60, 90, 120];
pub const DEFAULT_REPLAY_BUFFER_SECS: u32 = 60;

/// Normaliza una duración arbitraria al valor permitido más cercano o por defecto.
pub fn sanitize_duration_secs(secs: u32) -> u32 {
    if REPLAY_BUFFER_DURATIONS.contains(&secs) {
        secs
    } else {
        secs.clamp(REPLAY_BUFFER_DURATIONS[0], REPLAY_BUFFER_DURATIONS[3])
    }
}

/// Estima la RAM aproximada (en MB) que ocuparán `secs` segundos al bitrate dado.
pub fn estimated_ram_mb(secs: u32, video_kbps: u32, audio_kbps: u32) -> u32 {
    let total_kbps = u64::from(video_kbps).saturating_add(u64::from(audio_kbps));
    // kbps * secs / 8 = KB; / 1024 = MB. Añadimos ~5% de margen para encabezados/VecDeque.
    let mb = (total_kbps * u64::from(secs) * 105) / (8 * 1024 * 100);
    mb.max(1) as u32
}

/// Instantánea inmutable y lista para volcar a disco en un hilo en segundo plano.
#[derive(Clone)]
pub struct ReplaySnapshot {
    pub headers: Headers,
    pub packets: Vec<MediaPacket>,
    pub duration_ms: u32,
    pub bytes: usize,
}

/// Buffer circular en RAM de paquetes codificados (pista 0 de vídeo + pista 0 de audio).
pub struct ReplayBuffer {
    max_duration_ms: u32,
    headers: Headers,
    packets: VecDeque<MediaPacket>,
    total_bytes: usize,
}

impl ReplayBuffer {
    pub fn new(duration_secs: u32) -> Self {
        let secs = sanitize_duration_secs(duration_secs);
        Self {
            max_duration_ms: secs.saturating_mul(1000),
            headers: Headers::default(),
            packets: VecDeque::new(),
            total_bytes: 0,
        }
    }

    pub fn duration_secs(&self) -> u32 {
        self.max_duration_ms / 1000
    }

    pub fn set_duration_secs(&mut self, duration_secs: u32) {
        let secs = sanitize_duration_secs(duration_secs);
        self.max_duration_ms = secs.saturating_mul(1000);
        self.prune();
    }

    pub fn clear(&mut self) {
        self.packets.clear();
        self.total_bytes = 0;
    }

    pub fn buffered_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn len(&self) -> usize {
        self.packets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    /// Duración cubierta actualmente entre el primer keyframe de vídeo y el último paquete.
    pub fn buffered_ms(&self) -> u32 {
        let Some(first_kf) = self
            .packets
            .iter()
            .find(|p| p.kind == PacketKind::Video && !p.header && p.keyframe)
        else {
            return 0;
        };
        let Some(last) = self.packets.back() else {
            return 0;
        };
        last.ts_ms.saturating_sub(first_kf.ts_ms)
    }

    /// Inserta un paquete ya codificado (vídeo pista 0 o audio pista 0) y poda los antiguos.
    pub fn push(&mut self, pkt: &MediaPacket) {
        if pkt.kind == PacketKind::Script {
            return;
        }
        if pkt.track != 0 {
            return;
        }
        if pkt.header {
            self.headers.update(pkt);
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(pkt.data.len());
        self.packets.push_back(pkt.clone());
        self.prune();
    }

    /// Poda paquetes antiguos asegurando que el buffer empiece siempre en un
    /// keyframe de vídeo y cubra al menos `max_duration_ms` cuando sea posible.
    fn prune(&mut self) {
        let Some(latest_ts) = self
            .packets
            .iter()
            .rev()
            .find(|p| p.kind == PacketKind::Video)
            .or_else(|| self.packets.back())
            .map(|p| p.ts_ms)
        else {
            return;
        };

        let cutoff = latest_ts.saturating_sub(self.max_duration_ms);

        // Buscamos el ÚLTIMO keyframe de vídeo cuyo ts_ms <= cutoff.
        // Así garantizamos que:
        // 1) El clip empieza siempre en un keyframe limpio (sin fotogramas huérfanos).
        // 2) Conservamos al menos la ventana completa pedida (como mucho + 1 GOP).
        let mut drop_until: Option<usize> = None;
        for (idx, pkt) in self.packets.iter().enumerate() {
            if pkt.kind == PacketKind::Video && pkt.keyframe {
                if pkt.ts_ms <= cutoff {
                    drop_until = Some(idx);
                } else {
                    break;
                }
            }
        }

        if let Some(target_idx) = drop_until
            && target_idx > 0
        {
            self.drop_front(target_idx);
            return;
        }

        // Salvaguarda: si no llegan keyframes en demasiado tiempo (> 2x ventana + 10 s),
        // recortamos por tiempo para evitar crecimiento ilimitado de RAM.
        let hard_limit = self.max_duration_ms.saturating_mul(2).saturating_add(10_000);
        let hard_cutoff = latest_ts.saturating_sub(hard_limit);
        while let Some(front) = self.packets.front() {
            if front.ts_ms < hard_cutoff {
                if let Some(removed) = self.packets.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.data.len());
                }
            } else {
                break;
            }
        }
    }

    fn drop_front(&mut self, count: usize) {
        for _ in 0..count {
            if let Some(removed) = self.packets.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(removed.data.len());
            }
        }
    }

    /// Clona cabeceras + paquetes desde el primer keyframe de vídeo dentro de la
    /// ventana y rebasa los timestamps (`ts_ms`) desde `0`.
    pub fn snapshot_for_save(&self, fallback_headers: Option<&Headers>) -> Option<ReplaySnapshot> {
        let first_kf_idx = self
            .packets
            .iter()
            .position(|p| p.kind == PacketKind::Video && !p.header && p.keyframe)?;
        let base_ts = self.packets[first_kf_idx].ts_ms;

        let mut headers = self.headers.clone();
        if let Some(fb) = fallback_headers {
            if headers.video.is_empty() {
                headers.video = fb.video.clone();
            }
            if headers.audio.is_none() {
                headers.audio = fb.audio.clone();
            }
            if headers.metadata.is_none() {
                headers.metadata = fb.metadata.clone();
            }
        }

        let mut packets = Vec::with_capacity(self.packets.len().saturating_sub(first_kf_idx));
        let mut bytes = 0usize;
        let mut max_rebased_ts = 0u32;

        for pkt in self.packets.iter().skip(first_kf_idx) {
            let delta = pkt.ts_ms.wrapping_sub(base_ts);
            // Ignora paquetes de audio ligeramente anteriores al primer keyframe de vídeo.
            if (delta as i32) < 0 {
                continue;
            }
            let mut cloned = pkt.clone();
            cloned.ts_ms = delta;
            max_rebased_ts = max_rebased_ts.max(delta);
            bytes = bytes.saturating_add(cloned.data.len());
            packets.push(cloned);
        }

        if packets.is_empty() {
            return None;
        }

        Some(ReplaySnapshot {
            headers,
            packets,
            duration_ms: max_rebased_ts,
            bytes,
        })
    }
}

/// Genera una ruta única `<output_dir>/clips/vantalive-clip-YYYY-MM-DD-HH-MM-SS.mp4`.
pub fn unique_clip_path(output_dir: &Path) -> PathBuf {
    let clips_dir = output_dir.join("clips");
    let stamp = chrono::Local::now().format("%Y-%m-%d-%H-%M-%S").to_string();
    let mut path = clips_dir.join(format!("vantalive-clip-{stamp}.mp4"));
    let mut n = 2u32;
    while path.exists() {
        path = clips_dir.join(format!("vantalive-clip-{stamp}-{n}.mp4"));
        n += 1;
    }
    path
}

/// Formatea el nombre base (sin extensión) de un clip del Replay Buffer:
/// `VALORANT Clip 2026-12-25 04h03m [60s · Gaming · HEVC]`.
pub fn format_clip_stem(
    subject: Option<&str>,
    duration_secs: u32,
    preset_tag: Option<&str>,
    hevc: bool,
    stamp: &str,
) -> String {
    let subj = subject
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Desktop");
    let mut tags: Vec<String> = Vec::with_capacity(3);
    if duration_secs > 0 {
        tags.push(format!("{duration_secs}s"));
    }
    if let Some(preset) = preset_tag.map(str::trim).filter(|s| !s.is_empty()) {
        tags.push(preset.to_string());
    }
    tags.push(if hevc { "HEVC" } else { "H264" }.to_string());
    format!("{subj} Clip {stamp} [{}]", tags.join(" · "))
}

/// Genera una ruta única dentro de `<output_dir>/clips/` con juego/app, duración, preset y códec.
pub fn unique_clip_path_with_meta(
    output_dir: &Path,
    duration_secs: u32,
    info: &StreamInfo,
    subject: Option<&str>,
    preset_tag: Option<&str>,
) -> PathBuf {
    let clips_dir = output_dir.join("clips");
    let stamp = chrono::Local::now().format("%Y-%m-%d %Hh%Mm").to_string();
    let stem = format_clip_stem(subject, duration_secs, preset_tag, info.hevc, &stamp);
    let mut path = clips_dir.join(format!("{stem}.mp4"));
    let mut n = 2u32;
    while path.exists() {
        path = clips_dir.join(format!("{stem} ({n}).mp4"));
        n += 1;
    }
    path
}

/// Vuelca una instantánea del Replay Buffer a `<output_dir>/clips/vantalive-clip-*.mp4`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn save_snapshot_to_dir(
    snapshot: &ReplaySnapshot,
    output_dir: &Path,
    info: &StreamInfo,
) -> Result<PathBuf> {
    let path = unique_clip_path(output_dir);
    write_mp4_packets(&path, info, &snapshot.headers, &snapshot.packets)?;
    Ok(path)
}

/// Vuelca una instantánea del Replay Buffer a `<output_dir>/clips/` con nombre descriptivo.
pub fn save_snapshot_to_dir_with_meta(
    snapshot: &ReplaySnapshot,
    output_dir: &Path,
    info: &StreamInfo,
    duration_secs: u32,
    subject: Option<&str>,
    preset_tag: Option<&str>,
) -> Result<PathBuf> {
    let path = unique_clip_path_with_meta(output_dir, duration_secs, info, subject, preset_tag);
    write_mp4_packets(&path, info, &snapshot.headers, &snapshot.packets)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::flv;

    fn make_video_hdr() -> MediaPacket {
        // Mínima AVCDecoderConfigurationRecord sintética válida para pruebas MP4.
        let avcc = [
            0x01, 0x64, 0x00, 0x28, 0xFF, 0xE1, 0x00, 0x04, 0x67, 0x64, 0x00, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xEE,
        ];
        flv::video_sequence_header_track(&avcc, false, 0)
    }

    fn make_audio_hdr() -> MediaPacket {
        flv::audio_sequence_header()
    }

    fn make_video_pkt(ts_ms: u32, keyframe: bool) -> MediaPacket {
        let payload = [0x00, 0x00, 0x00, 0x04, 0x65, 0x88, 0x84, 0x21];
        flv::video_frame_track(payload.len(), keyframe, ts_ms, 0, false, 0, |dst| {
            dst.extend_from_slice(&payload);
            true
        })
        .expect("video packet should build")
    }

    fn make_audio_pkt(ts_ms: u32) -> MediaPacket {
        flv::audio_frame_track(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C], ts_ms, 0)
    }

    fn parse_top_level_mp4_boxes(data: &[u8]) -> Vec<[u8; 4]> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos + 8 <= data.len() {
            let size32 = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            let kind: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
            out.push(kind);
            let box_size = if size32 == 1 && pos + 16 <= data.len() {
                u64::from_be_bytes(data[pos + 8..pos + 16].try_into().unwrap()) as usize
            } else if size32 == 0 {
                data.len() - pos
            } else {
                size32
            };
            if box_size < 8 {
                break;
            }
            pos = pos.saturating_add(box_size);
        }
        out
    }

    #[test]
    fn prunes_by_window_and_always_starts_on_keyframe() {
        // Ventana de 30 s; inyectamos 65 s con GOP de 2 s (keyframe cada 2000 ms).
        let mut buf = ReplayBuffer::new(30);
        buf.push(&make_video_hdr());
        buf.push(&make_audio_hdr());

        for sec in 0..=65u32 {
            let ts = sec * 1000;
            buf.push(&make_video_pkt(ts, sec % 2 == 0));
            buf.push(&make_audio_pkt(ts));
        }

        let first = buf.packets.front().expect("buffer should not be empty");
        assert_eq!(first.kind, PacketKind::Video);
        assert!(first.keyframe, "buffer must always start on a video keyframe");
        // Latest = 65_000, cutoff = 35_000, último keyframe <= 35_000 es 34_000.
        assert_eq!(first.ts_ms, 34_000);
        assert!(buf.buffered_ms() >= 30_000 && buf.buffered_ms() <= 32_000);
    }

    #[test]
    fn snapshot_starts_at_keyframe_and_rebases_timestamps_to_zero() {
        let mut buf = ReplayBuffer::new(30);
        buf.push(&make_video_hdr());
        buf.push(&make_audio_hdr());

        // Paquetes previos sin keyframe deben quedar fuera del snapshot.
        buf.push(&make_audio_pkt(49_500));
        buf.push(&make_video_pkt(49_800, false));
        // Primer keyframe en 50_000 ms.
        buf.push(&make_video_pkt(50_000, true));
        buf.push(&make_audio_pkt(50_021));
        buf.push(&make_video_pkt(50_033, false));
        buf.push(&make_video_pkt(51_000, false));

        let snap = buf.snapshot_for_save(None).expect("snapshot should succeed");
        assert_eq!(snap.packets[0].kind, PacketKind::Video);
        assert!(snap.packets[0].keyframe);
        assert_eq!(snap.packets[0].ts_ms, 0);
        assert_eq!(snap.packets[1].ts_ms, 21);
        assert_eq!(snap.packets[2].ts_ms, 33);
        assert_eq!(snap.packets[3].ts_ms, 1_000);
        assert_eq!(snap.duration_ms, 1_000);
    }

    #[test]
    fn saves_valid_mp4_clip_with_ftyp_mdat_moov() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut buf = ReplayBuffer::new(30);
        buf.push(&make_video_hdr());
        buf.push(&make_audio_hdr());

        for i in 0..60u32 {
            let ts = 10_000 + i * 33;
            buf.push(&make_video_pkt(ts, i % 30 == 0));
            if i % 2 == 0 {
                buf.push(&make_audio_pkt(ts));
            }
        }

        let snap = buf.snapshot_for_save(None).expect("snapshot");
        let info = StreamInfo {
            width: 1920,
            height: 1080,
            fps: 30,
            video_kbps: 8000,
            audio_kbps: 160,
            hevc: false,
        };
        let path = save_snapshot_to_dir(&snap, dir.path(), &info).expect("save mp4");
        assert!(path.exists(), "clip file should exist");
        let file_name = path.file_name().unwrap().to_string_lossy();
        assert!(
            file_name.starts_with("vantalive-clip-") && file_name.ends_with(".mp4"),
            "unexpected clip filename: {file_name}"
        );
        assert_eq!(path.parent().unwrap().file_name().unwrap(), "clips");

        let bytes = std::fs::read(&path).expect("read clip bytes");
        let boxes = parse_top_level_mp4_boxes(&bytes);
        assert!(boxes.contains(&*b"ftyp"), "MP4 missing ftyp box: {boxes:?}");
        assert!(boxes.contains(&*b"mdat"), "MP4 missing mdat box: {boxes:?}");
        assert!(boxes.contains(&*b"moov"), "MP4 missing moov box: {boxes:?}");
    }

    #[test]
    fn estimated_ram_mb_is_reasonable() {
        // 120 s a 10_000 kbps vídeo + 160 kbps audio ≈ 156 MB
        let mb = estimated_ram_mb(120, 10_000, 160);
        assert!((140..=170).contains(&mb), "expected ~150 MB, got {mb}");
    }

    #[test]
    fn format_clip_stem_includes_subject_duration_preset_and_codec() {
        assert_eq!(
            format_clip_stem(Some("VALORANT"), 60, Some("Gaming"), true, "2026-12-25 04h03m"),
            "VALORANT Clip 2026-12-25 04h03m [60s · Gaming · HEVC]"
        );
        assert_eq!(
            format_clip_stem(None, 30, Some("Custom"), false, "2026-12-25 04h03m"),
            "Desktop Clip 2026-12-25 04h03m [30s · Custom · H264]"
        );
    }
}
