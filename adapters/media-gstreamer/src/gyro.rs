//! Fast, zero-dependency embedded camera gyro / IMU telemetry extractor for MP4 / MOV files.
//!
//! Reads only the container `moov` index and the tiny telemetry track samples (skipping `mdat`
//! video payload completely — `< 1 ms` even on multi-gigabyte files):
//! - **GoPro GPMF (`gpmd`)**: Hero 5–13, Max, Bones (`DEVC` → `STRM` → `SCAL` + `GYRO` in `rad/s`).
//! - **Sony RTMD (`rtmd`)**: XAVC / ZV-1 / ZV-E10 / A7 / FX3 / FX30 SMPTE-KLV angular-velocity tags.
//!
//! When embedded gyro telemetry is present, fusing it into clip analysis provides exact,
//! parallax-free, scene-independent rotational motion & shake even in pitch darkness, fog,
//! or full-frame choppy water where optical flow is blind.

#![allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Maximum `moov` box size we will read into memory (32 MiB guard against malformed files).
const MAX_MOOV_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum single telemetry sample size we will read (2 MiB).
const MAX_SAMPLE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum total telemetry samples we will read per clip (caps worst-case I/O).
const MAX_META_SAMPLES: usize = 20_000;

/// One timestamped 3-axis camera angular-velocity sample in `rad/s`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GyroSample {
    pub time_s: f64,
    /// Pitch rate (`rad/s`, vertical tilt).
    pub wx: f32,
    /// Yaw rate (`rad/s`, horizontal pan).
    pub wy: f32,
    /// Roll rate (`rad/s`, optical-axis roll).
    pub wz: f32,
}

/// Source format of an extracted gyro track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GyroSource {
    GoProGpmf,
    SonyRtmd,
}

/// Extracted time-ordered camera gyro telemetry track.
#[derive(Debug, Clone)]
pub struct GyroTrack {
    pub source: GyroSource,
    pub samples: Vec<GyroSample>,
}

impl GyroTrack {
    /// Averages angular velocity `(wx, wy, wz)` in `rad/s` over `[t0, t1]` and projects it into
    /// normalized camera frame velocities `(vel_tx, vel_ty, vel_rot)` (in `frame-widths/sec` for
    /// pan/tilt and `rad/s` for roll) using horizontal field of view `fov_h_rad`.
    #[must_use]
    pub fn frame_velocity_in_window(&self, t0: f64, t1: f64, fov_h_rad: f32) -> Option<(f32, f32, f32)> {
        if self.samples.is_empty() || t1 <= t0 {
            return None;
        }
        let lo = self.samples.partition_point(|s| s.time_s < t0);
        let hi = self.samples.partition_point(|s| s.time_s <= t1);
        if hi <= lo {
            return None;
        }
        let mut sx = 0.0_f64;
        let mut sy = 0.0_f64;
        let mut sz = 0.0_f64;
        let cnt = (hi - lo) as f64;
        for s in &self.samples[lo..hi] {
            sx += f64::from(s.wx);
            sy += f64::from(s.wy);
            sz += f64::from(s.wz);
        }
        let wx = (sx / cnt) as f32;
        let wy = (sy / cnt) as f32;
        let wz = (sz / cnt) as f32;
        // Exact small-angle pinhole projection: `1 frame-width = 2 * tan(fov_h / 2)` radians.
        let half_fov = (fov_h_rad.clamp(0.15, 2.6)) * 0.5;
        let fw_rad = (2.0 * half_fov.tan()).max(0.20);
        Some((wy / fw_rad, wx / fw_rad, wz))
    }
}

/// Extracts an embedded camera gyro track (`gpmd` or `rtmd`) from an MP4 / MOV file, if present.
/// Returns `None` quickly (`< 1 ms`) for files without embedded gyro metadata.
#[must_use]
pub fn extract_mp4_gyro(path: &Path) -> Option<GyroTrack> {
    let mut f = File::open(path).ok()?;
    let file_len = f.metadata().ok()?.len();
    if file_len < 32 {
        return None;
    }

    // Locate top-level `moov` box without reading `mdat`.
    let moov = read_top_level_box(&mut f, file_len, *b"moov")?;

    for (kind, trak) in mp4_children(&moov) {
        if &kind != b"trak" {
            continue;
        }
        let Some(mdia) = mp4_find(trak, &[b"mdia"]) else {
            continue;
        };
        let Some(stbl) = mp4_find(mdia, &[b"minf", b"stbl"]) else {
            continue;
        };
        let Some(stsd) = mp4_find(stbl, &[b"stsd"]) else {
            continue;
        };
        let fourcc = stsd_first_fourcc(stsd)?;
        let source = match &fourcc {
            b"gpmd" => GyroSource::GoProGpmf,
            b"rtmd" => GyroSource::SonyRtmd,
            _ => continue,
        };

        let timescale = mp4_find(mdia, &[b"mdhd"]).and_then(parse_mdhd_timescale)?;
        if timescale == 0 {
            continue;
        }
        let sample_table = parse_sample_table(stbl, timescale)?;
        if sample_table.is_empty() {
            continue;
        }

        let mut samples = Vec::new();
        let mut buf = Vec::new();
        for &(offset, size, t_start, t_end) in sample_table.iter().take(MAX_META_SAMPLES) {
            if size == 0 || size > MAX_SAMPLE_BYTES || offset.saturating_add(size as u64) > file_len
            {
                continue;
            }
            buf.resize(size, 0);
            if f.seek(SeekFrom::Start(offset)).is_err() || f.read_exact(&mut buf).is_err() {
                continue;
            }
            match source {
                GyroSource::GoProGpmf => parse_gpmf_packet(&buf, t_start, t_end, &mut samples),
                GyroSource::SonyRtmd => parse_rtmd_packet(&buf, t_start, t_end, &mut samples),
            }
        }
        if samples.len() >= 10 {
            samples.sort_by(|a, b| a.time_s.total_cmp(&b.time_s));
            return Some(GyroTrack { source, samples });
        }
    }
    None
}

// ── Minimal MP4 Box Reader ───────────────────────────────────────────────────────────────────

fn read_top_level_box(f: &mut File, file_len: u64, want: [u8; 4]) -> Option<Vec<u8>> {
    let mut pos = 0u64;
    let mut hdr = [0u8; 16];
    while pos + 8 <= file_len {
        f.seek(SeekFrom::Start(pos)).ok()?;
        let n = f.read(&mut hdr).ok()?;
        if n < 8 {
            break;
        }
        let sz32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, hdr_len) = if sz32 == 1 {
            if n < 16 {
                break;
            }
            let sz64 = u64::from_be_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ]);
            (sz64, 16u64)
        } else if sz32 == 0 {
            (file_len - pos, 8u64)
        } else {
            (u64::from(sz32), 8u64)
        };
        if box_size < hdr_len || pos.saturating_add(box_size) > file_len {
            break;
        }
        let payload_len = box_size - hdr_len;
        if kind == want {
            if payload_len > MAX_MOOV_BYTES {
                return None;
            }
            f.seek(SeekFrom::Start(pos + hdr_len)).ok()?;
            let mut out = vec![0u8; payload_len as usize];
            f.read_exact(&mut out).ok()?;
            return Some(out);
        }
        pos = pos.saturating_add(box_size);
    }
    None
}

fn mp4_children(mut buf: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    while buf.len() >= 8 {
        let sz32 = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let kind = [buf[4], buf[5], buf[6], buf[7]];
        let (size, hdr) = if sz32 == 1 {
            if buf.len() < 16 {
                break;
            }
            let sz64 = u64::from_be_bytes([
                buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
            ]);
            (usize::try_from(sz64).unwrap_or(usize::MAX), 16usize)
        } else if sz32 == 0 {
            (buf.len(), 8usize)
        } else {
            (sz32 as usize, 8usize)
        };
        if size < hdr || size > buf.len() {
            break;
        }
        out.push((kind, &buf[hdr..size]));
        buf = &buf[size..];
    }
    out
}

fn mp4_find<'a>(mut buf: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    for &want in path {
        let found = mp4_children(buf).into_iter().find(|(k, _)| k == want)?;
        buf = found.1;
    }
    Some(buf)
}

fn be32(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

fn stsd_first_fourcc(stsd: &[u8]) -> Option<[u8; 4]> {
    // FullBox: version(1) + flags(3) + entry_count(4) + entry_size(4) + fourcc(4)
    if stsd.len() < 16 || be32(stsd, 4)? == 0 {
        return None;
    }
    Some([stsd[12], stsd[13], stsd[14], stsd[15]])
}

fn parse_mdhd_timescale(mdhd: &[u8]) -> Option<u32> {
    match *mdhd.first()? {
        0 => be32(mdhd, 12),
        1 => be32(mdhd, 20),
        _ => None,
    }
}

/// Returns `(file_offset, byte_size, t_start_s, t_end_s)` for each sample in `stbl`.
fn parse_sample_table(stbl: &[u8], timescale: u32) -> Option<Vec<(u64, usize, f64, f64)>> {
    // 1. Sample sizes (`stsz`)
    let stsz = mp4_find(stbl, &[b"stsz"])?;
    let uniform_size = be32(stsz, 4)?;
    let sample_count = (be32(stsz, 8)? as usize).min(MAX_META_SAMPLES);
    if sample_count == 0 {
        return None;
    }
    let mut sizes = Vec::with_capacity(sample_count);
    if uniform_size != 0 {
        sizes.resize(sample_count, uniform_size as usize);
    } else {
        for i in 0..sample_count {
            sizes.push(be32(stsz, 12 + i * 4)? as usize);
        }
    }

    // 2. Chunk offsets (`stco` or `co64`)
    let chunk_offsets: Vec<u64> = if let Some(stco) = mp4_find(stbl, &[b"stco"]) {
        let n = (be32(stco, 4)? as usize).min(MAX_META_SAMPLES);
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            out.push(u64::from(be32(stco, 8 + i * 4)?));
        }
        out
    } else {
        let co64 = mp4_find(stbl, &[b"co64"])?;
        let n = (be32(co64, 4)? as usize).min(MAX_META_SAMPLES);
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            out.push(be64(co64, 8 + i * 8)?);
        }
        out
    };
    if chunk_offsets.is_empty() {
        return None;
    }

    // 3. Sample-to-chunk (`stsc`)
    let chunk_map = mp4_find(stbl, &[b"stsc"])?;
    let stsc_n = (be32(chunk_map, 4)? as usize).min(MAX_META_SAMPLES);
    let mut stsc_entries = Vec::with_capacity(stsc_n);
    for i in 0..stsc_n {
        let base = 8 + i * 12;
        let first_chunk = be32(chunk_map, base)? as usize;
        let samples_per_chunk = be32(chunk_map, base + 4)? as usize;
        stsc_entries.push((first_chunk.max(1), samples_per_chunk));
    }

    // 4. Time-to-sample (`stts`)
    let stts_box = mp4_find(stbl, &[b"stts"])?;
    let stts_n = (be32(stts_box, 4)? as usize).min(MAX_META_SAMPLES);
    let mut durs_ticks = Vec::with_capacity(sample_count);
    for i in 0..stts_n {
        let base = 8 + i * 8;
        let cnt = be32(stts_box, base)? as usize;
        let delta = be32(stts_box, base + 4)?;
        for _ in 0..cnt {
            if durs_ticks.len() >= sample_count {
                break;
            }
            durs_ticks.push(u64::from(delta));
        }
    }
    while durs_ticks.len() < sample_count {
        durs_ticks.push(durs_ticks.last().copied().unwrap_or(u64::from(timescale)));
    }

    // 5. Expand into per-sample `(offset, size, t_start, t_end)`.
    let mut out = Vec::with_capacity(sample_count);
    let mut s_idx = 0usize;
    let mut cur_ticks = 0u64;
    let inv_ts = 1.0 / f64::from(timescale);

    for (c_idx, &chunk_off) in chunk_offsets.iter().enumerate() {
        if s_idx >= sample_count {
            break;
        }
        let chunk_1 = c_idx + 1;
        let mut spc = 1usize;
        for &(fc, n) in &stsc_entries {
            if fc <= chunk_1 {
                spc = n;
            } else {
                break;
            }
        }
        let mut off = chunk_off;
        for _ in 0..spc {
            if s_idx >= sample_count {
                break;
            }
            let sz = sizes[s_idx];
            let dt_ticks = durs_ticks[s_idx].max(1);
            let t0 = cur_ticks as f64 * inv_ts;
            cur_ticks = cur_ticks.saturating_add(dt_ticks);
            let t1 = cur_ticks as f64 * inv_ts;
            out.push((off, sz, t0, t1));
            off = off.saturating_add(sz as u64);
            s_idx += 1;
        }
    }
    Some(out)
}

// ── GoPro GPMF KLV Parser ────────────────────────────────────────────────────────────────────

fn parse_gpmf_packet(data: &[u8], t_start: f64, t_end: f64, out: &mut Vec<GyroSample>) {
    let mut scal = [1.0_f32; 3];
    walk_gpmf(data, t_start, t_end, &mut scal, out, 0);
}

fn walk_gpmf(
    mut buf: &[u8],
    t_start: f64,
    t_end: f64,
    scal: &mut [f32; 3],
    out: &mut Vec<GyroSample>,
    depth: usize,
) {
    if depth > 6 {
        return;
    }
    while buf.len() >= 8 {
        let fourcc = [buf[0], buf[1], buf[2], buf[3]];
        let typ = buf[4];
        let struct_sz = usize::from(buf[5]);
        let repeat = usize::from(u16::from_be_bytes([buf[6], buf[7]]));
        let payload_len = struct_sz.saturating_mul(repeat);
        let padded = (payload_len + 3) & !3;
        if 8 + payload_len > buf.len() {
            break;
        }
        let payload = &buf[8..8 + payload_len];
        if typ == 0 {
            // Nested container (`DEVC`, `STRM`, etc.) — isolate `scal` per `STRM`.
            let mut sub_scal = *scal;
            walk_gpmf(payload, t_start, t_end, &mut sub_scal, out, depth + 1);
        } else if &fourcc == b"SCAL" {
            parse_gpmf_scal(typ, struct_sz, repeat, payload, scal);
        } else if &fourcc == b"GYRO" && typ == b's' && struct_sz == 6 && repeat > 0 {
            let span = (t_end - t_start).max(1e-3);
            for i in 0..repeat {
                let off = i * 6;
                if off + 6 > payload.len() {
                    break;
                }
                let rx = f32::from(i16::from_be_bytes([payload[off], payload[off + 1]])) / scal[0];
                let ry =
                    f32::from(i16::from_be_bytes([payload[off + 2], payload[off + 3]])) / scal[1];
                let rz =
                    f32::from(i16::from_be_bytes([payload[off + 4], payload[off + 5]])) / scal[2];
                if rx.is_finite() && ry.is_finite() && rz.is_finite() {
                    let frac = (i as f64 + 0.5) / repeat as f64;
                    out.push(GyroSample {
                        time_s: t_start + frac * span,
                        wx: rx,
                        wy: ry,
                        wz: rz,
                    });
                }
            }
        }
        let advance = (8 + padded).min(buf.len());
        buf = &buf[advance..];
    }
}

fn parse_gpmf_scal(typ: u8, struct_sz: usize, repeat: usize, payload: &[u8], scal: &mut [f32; 3]) {
    let mut vals = Vec::new();
    match (typ, struct_sz) {
        (b's', 2) => {
            for i in 0..repeat.min(3) {
                if let Some(b) = payload.get(i * 2..i * 2 + 2) {
                    let v = f32::from(i16::from_be_bytes([b[0], b[1]]));
                    if v.abs() > 1e-4 {
                        vals.push(v);
                    }
                }
            }
        }
        (b'l', 4) => {
            for i in 0..repeat.min(3) {
                if let Some(b) = payload.get(i * 4..i * 4 + 4) {
                    let v = i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f32;
                    if v.abs() > 1e-4 {
                        vals.push(v);
                    }
                }
            }
        }
        (b'f', 4) => {
            for i in 0..repeat.min(3) {
                if let Some(b) = payload.get(i * 4..i * 4 + 4) {
                    let v = f32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                    if v.is_finite() && v.abs() > 1e-4 {
                        vals.push(v);
                    }
                }
            }
        }
        _ => {}
    }
    if vals.len() == 1 {
        *scal = [vals[0]; 3];
    } else if vals.len() >= 3 {
        *scal = [vals[0], vals[1], vals[2]];
    }
}

// ── Sony RTMD SMPTE-KLV Parser ───────────────────────────────────────────────────────────────

fn parse_rtmd_packet(data: &[u8], t_start: f64, t_end: f64, out: &mut Vec<GyroSample>) {
    // Sony RTMD embeds 2-byte local tags (e.g. `0x8316`..`0x8318` or `0x8310` angular velocity
    // triples) inside SMPTE KLV packets. Scan for the `0x8316` 12-byte 3×f32 rad/s payload when
    // present; harmlessly skips frames without angular-velocity tags.
    let mut i = 0usize;
    while i + 16 <= data.len() {
        if data[i] == 0x83 && data[i + 1] == 0x16 {
            let len = usize::from(u16::from_be_bytes([data[i + 2], data[i + 3]]));
            if len == 12 && i + 16 <= data.len() {
                let p = &data[i + 4..i + 16];
                let wx = f32::from_be_bytes([p[0], p[1], p[2], p[3]]);
                let wy = f32::from_be_bytes([p[4], p[5], p[6], p[7]]);
                let wz = f32::from_be_bytes([p[8], p[9], p[10], p[11]]);
                if wx.is_finite()
                    && wy.is_finite()
                    && wz.is_finite()
                    && wx.abs() < 40.0
                    && wy.abs() < 40.0
                    && wz.abs() < 40.0
                {
                    out.push(GyroSample {
                        time_s: f64::midpoint(t_start, t_end),
                        wx,
                        wy,
                        wz,
                    });
                    return;
                }
            }
        }
        i += 1;
    }
}

#[cfg(test)]
#[allow(clippy::similar_names)]
mod tests {
    use super::*;

    fn mp4_box(fourcc: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(&fourcc);
        out.extend_from_slice(payload);
        out
    }

    fn gpmf_item(fourcc: [u8; 4], typ: u8, struct_sz: u8, repeat: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&fourcc);
        out.push(typ);
        out.push(struct_sz);
        out.extend_from_slice(&repeat.to_be_bytes());
        out.extend_from_slice(payload);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        out
    }

    #[test]
    fn extracts_gopro_gpmd_gyro_track_from_mp4() {
        // Build 3 seconds (3 × 1-second GPMF packets, 10 gyro samples/sec = 30 samples)
        let mut mdat_payload = Vec::new();
        let mut sample_sizes = Vec::new();
        for sec in 0..3u32 {
            let scal = gpmf_item(*b"SCAL", b's', 2, 1, &1000i16.to_be_bytes());
            let mut gyro_bytes = Vec::new();
            for _ in 0..10 {
                // Constant yaw = 0.50 rad/s, pitch = -0.20 rad/s, roll = 0.10 rad/s
                let wx = (-200i16).to_be_bytes();
                let wy = (500i16 + sec as i16 * 100).to_be_bytes();
                let wz = (100i16).to_be_bytes();
                gyro_bytes.extend_from_slice(&wx);
                gyro_bytes.extend_from_slice(&wy);
                gyro_bytes.extend_from_slice(&wz);
            }
            let gyro = gpmf_item(*b"GYRO", b's', 6, 10, &gyro_bytes);
            let mut strm_body = Vec::new();
            strm_body.extend_from_slice(&scal);
            strm_body.extend_from_slice(&gyro);
            let strm = gpmf_item(*b"STRM", 0, 1, strm_body.len() as u16, &strm_body);
            let devc = gpmf_item(*b"DEVC", 0, 1, strm.len() as u16, &strm);
            sample_sizes.push(devc.len() as u32);
            mdat_payload.extend_from_slice(&devc);
        }

        let ftyp = mp4_box(*b"ftyp", b"isom\0\0\0\0isom");
        let mdat_data_offset = (ftyp.len() + 8) as u32;
        let mdat = mp4_box(*b"mdat", &mdat_payload);

        // Build `moov` -> `trak` (`gpmd`)
        let mut mdhd_body = vec![0u8; 24];
        mdhd_body[12..16].copy_from_slice(&1000u32.to_be_bytes()); // timescale = 1000
        let mdhd = mp4_box(*b"mdhd", &mdhd_body);

        let mut stsd_body = vec![0u8; 16];
        stsd_body[4..8].copy_from_slice(&1u32.to_be_bytes()); // 1 entry
        stsd_body[8..12].copy_from_slice(&8u32.to_be_bytes());
        stsd_body[12..16].copy_from_slice(b"gpmd");
        let stsd = mp4_box(*b"stsd", &stsd_body);

        let mut stts_body = vec![0u8; 16];
        stts_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        stts_body[8..12].copy_from_slice(&3u32.to_be_bytes()); // 3 samples
        stts_body[12..16].copy_from_slice(&1000u32.to_be_bytes()); // 1.0 s each
        let stts = mp4_box(*b"stts", &stts_body);

        let mut stsc_body = vec![0u8; 20];
        stsc_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsc_body[8..12].copy_from_slice(&1u32.to_be_bytes()); // first_chunk = 1
        stsc_body[12..16].copy_from_slice(&3u32.to_be_bytes()); // 3 samples in chunk 1
        let stsc = mp4_box(*b"stsc", &stsc_body);

        let mut stsz_body = vec![0u8; 12 + sample_sizes.len() * 4];
        stsz_body[8..12].copy_from_slice(&(sample_sizes.len() as u32).to_be_bytes());
        for (i, &sz) in sample_sizes.iter().enumerate() {
            stsz_body[12 + i * 4..16 + i * 4].copy_from_slice(&sz.to_be_bytes());
        }
        let stsz = mp4_box(*b"stsz", &stsz_body);

        let mut stco_body = vec![0u8; 12];
        stco_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        stco_body[8..12].copy_from_slice(&mdat_data_offset.to_be_bytes());
        let stco = mp4_box(*b"stco", &stco_body);

        let mut stbl_body = Vec::new();
        stbl_body.extend_from_slice(&stsd);
        stbl_body.extend_from_slice(&stts);
        stbl_body.extend_from_slice(&stsc);
        stbl_body.extend_from_slice(&stsz);
        stbl_body.extend_from_slice(&stco);
        let stbl = mp4_box(*b"stbl", &stbl_body);
        let minf = mp4_box(*b"minf", &stbl);
        let mut mdia_body = Vec::new();
        mdia_body.extend_from_slice(&mdhd);
        mdia_body.extend_from_slice(&minf);
        let mdia = mp4_box(*b"mdia", &mdia_body);
        let trak = mp4_box(*b"trak", &mdia);
        let moov = mp4_box(*b"moov", &trak);

        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut file_bytes = Vec::new();
        file_bytes.extend_from_slice(&ftyp);
        file_bytes.extend_from_slice(&mdat);
        file_bytes.extend_from_slice(&moov);
        std::fs::write(tmp.path(), &file_bytes).unwrap();

        let track = extract_mp4_gyro(tmp.path()).expect("expected GoPro GPMF gyro track");
        assert_eq!(track.source, GyroSource::GoProGpmf);
        assert_eq!(track.samples.len(), 30);
        assert!((track.samples[0].wx - (-0.20)).abs() < 1e-3);
        assert!((track.samples[0].wy - 0.50).abs() < 1e-3);
        assert!((track.samples[0].wz - 0.10).abs() < 1e-3);
        assert!((track.samples[25].wy - 0.70).abs() < 1e-3);

        // Verify frame-velocity projection at 90° FoV (`2 * tan(45°) = 2.0 rad/fw`)
        let (vtx, vty, vrot) = track
            .frame_velocity_in_window(0.0, 1.0, std::f32::consts::FRAC_PI_2)
            .unwrap();
        assert!((vtx - 0.25).abs() < 1e-3, "vtx={vtx}");
        assert!((vty - (-0.10)).abs() < 1e-3, "vty={vty}");
        assert!((vrot - 0.10).abs() < 1e-3, "vrot={vrot}");
    }
}
