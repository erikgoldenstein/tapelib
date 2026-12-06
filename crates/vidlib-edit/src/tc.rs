//! SMPTE timecode ↔ frame counts (non-drop and drop-frame for 29.97/59.94).

/// Frames of `HH:MM:SS:FF` (`;` or `.` before the frames marks drop-frame) at `rate`.
#[must_use]
#[allow(clippy::many_single_char_names)]
pub fn frames(tc: &str, rate: f64) -> Option<f64> {
    let drop = tc.contains(';') || tc.contains('.');
    let parts: Vec<i64> = tc
        .split([':', ';', '.'])
        .map(|p| p.trim().parse().ok())
        .collect::<Option<_>>()?;
    let [h, m, s, f] = parts[..] else { return None };
    #[allow(clippy::cast_possible_truncation)]
    let fps = rate.round() as i64;
    // A timecode names a frame within a second within a minute: anything else is not one
    // (and would overflow the arithmetic below).
    if !(1..=1000).contains(&fps)
        || !(0..100).contains(&h)
        || !(0..60).contains(&m)
        || !(0..60).contains(&s)
        || !(0..fps).contains(&f)
    {
        return None;
    }
    let nominal = ((h * 60 + m) * 60 + s) * fps + f;
    if !drop || fps % 30 != 0 {
        #[allow(clippy::cast_precision_loss)]
        return Some(nominal as f64);
    }
    // Drop-frame: 2 (or 4 at 59.94) frame numbers skipped each minute except every tenth.
    let d = fps / 15;
    let minutes = h * 60 + m;
    #[allow(clippy::cast_precision_loss)]
    Some((nominal - d * (minutes - minutes / 10)) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ndf_and_df() {
        assert_eq!(frames("01:00:00:00", 25.0), Some(90_000.0));
        assert_eq!(frames("00:00:01:05", 25.0), Some(30.0));
        // 29.97 DF: 01:00:00;00 is 107892 frames.
        assert_eq!(frames("01:00:00;00", 29.97), Some(107_892.0));
        assert_eq!(frames("00:01:00;02", 29.97), Some(1800.0));
        assert_eq!(frames("garbage", 25.0), None);
        // Fuzz finds: out-of-range fields overflowed; they are not timecodes.
        assert_eq!(frames("9223372036854775807:00:00:00", 25.0), None);
        assert_eq!(frames("00:00:00:25", 25.0), None);
        assert_eq!(frames("00:61:00:00", 25.0), None);
        assert_eq!(frames("00:00:00:00", 0.0), None);
        assert_eq!(frames("00:00:00:00", f64::NAN), None);
    }
}
