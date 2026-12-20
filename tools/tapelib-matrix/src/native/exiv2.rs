//! Optional fallback: the `exiv2` command-line tool (GPL), run as a separate program and never
//! linked, so tapelib stays permissively licensed (Invariant 16). Off unless `--exiv2` is given;
//! the binary is not bundled. Use it where the own readers (`mp4`, `xmp`, nom-exif) show gaps.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::field::{Fields, Val, exif_orientation, parse_time, text};
use crate::native::xmp;

pub fn read(bin: &Path, path: &Path) -> Result<Fields> {
    let out = Command::new(bin)
        .args(["-q", "-Pkv"])
        .arg(path)
        .output()
        .with_context(|| format!("running {}", bin.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    // exiv2 exits non-zero when one metadata group is absent; only no output at all is a failure.
    if stdout.trim().is_empty() {
        let err = String::from_utf8_lossy(&out.stderr);
        if out.status.success() || err.trim().is_empty() {
            return Ok(Fields::new());
        }
        bail!("exiv2: {}", err.trim());
    }
    let kv: BTreeMap<&str, &str> = stdout
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(char::is_whitespace)?;
            Some((k, v.trim()))
        })
        .collect();
    Ok(fields(&kv))
}

fn fields(kv: &BTreeMap<&str, &str>) -> Fields {
    let g = |k: &str| kv.get(k).copied();
    let mut out = Fields::new();
    let exif_time = g("Exif.Photo.DateTimeOriginal").and_then(|t| {
        parse_time(
            &format!("{t}{}", g("Exif.Photo.OffsetTimeOriginal").unwrap_or("")),
            false,
        )
    });
    if let Some(t) = exif_time.or_else(|| {
        [
            "Xmp.exif.DateTimeOriginal",
            "Xmp.photoshop.DateCreated",
            "Xmp.xmp.CreateDate",
        ]
        .iter()
        .find_map(|k| parse_time(g(k)?, false))
    }) {
        out.insert("create_time".into(), Val::Time(t));
    }
    for (keys, field) in [
        (["Exif.Image.Make", "Xmp.tiff.Make"], "make"),
        (["Exif.Image.Model", "Xmp.tiff.Model"], "model"),
    ] {
        if let Some(v) = keys.iter().find_map(|k| text(g(k)?)) {
            out.insert(field.into(), v);
        }
    }
    if let Some(v) = ["Exif.Image.Orientation", "Xmp.tiff.Orientation"]
        .iter()
        .find_map(|k| exif_orientation(g(k)?.parse().ok()?))
    {
        out.insert("rotation_cw".into(), v);
    }
    let coord = |axis: &str| {
        exif_gps(
            g(&format!("Exif.GPSInfo.GPS{axis}"))?,
            g(&format!("Exif.GPSInfo.GPS{axis}Ref"))?,
        )
        .or_else(|| xmp::coord(g(&format!("Xmp.exif.GPS{axis}"))?))
    };
    if let (Some(lat), Some(lon)) = (coord("Latitude"), coord("Longitude")) {
        out.insert("gps_lat".into(), Val::Num(lat));
        out.insert("gps_lon".into(), Val::Num(lon));
    }
    out
}

/// EXIF GPS as exiv2 prints it plainly: `48/1 6/1 0/1` and a reference `N`/`S`/`E`/`W`.
fn exif_gps(value: &str, reference: &str) -> Option<f64> {
    let parts: Vec<f64> = value
        .split_whitespace()
        .map(|p| {
            let (n, d) = p.split_once('/')?;
            let d: f64 = d.parse().ok()?;
            (d != 0.0).then(|| n.parse::<f64>().ok().map(|n| n / d))?
        })
        .collect::<Option<_>>()?;
    let [deg, min, sec] = parts.as_slice() else {
        return None;
    };
    let v = deg + min / 60.0 + sec / 3600.0;
    Some(if reference.starts_with(['S', 'W']) {
        -v
    } else {
        v
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_exif_keys() {
        let kv = BTreeMap::from([
            ("Exif.Photo.DateTimeOriginal", "2024:05:01 12:00:00"),
            ("Exif.Photo.OffsetTimeOriginal", "+02:00"),
            ("Exif.Image.Make", "TestCam"),
            ("Exif.Image.Orientation", "6"),
            ("Exif.GPSInfo.GPSLatitude", "48/1 6/1 0/1"),
            ("Exif.GPSInfo.GPSLatitudeRef", "N"),
            ("Exif.GPSInfo.GPSLongitude", "11/1 30/1 0/1"),
            ("Exif.GPSInfo.GPSLongitudeRef", "W"),
        ]);
        let f = fields(&kv);
        assert_eq!(f["make"], Val::Text("TestCam".into()));
        assert_eq!(f["rotation_cw"], Val::Num(90.0));
        assert_eq!(f["gps_lat"], Val::Num(48.1));
        assert_eq!(f["gps_lon"], Val::Num(-11.5));
        let Val::Time(t) = &f["create_time"] else {
            panic!()
        };
        assert_eq!(t.offset_min, Some(120));
    }
}
