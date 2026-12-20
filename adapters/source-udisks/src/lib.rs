//! Removable volumes through `UDisks2` on the system bus.
//!
//! [`Volumes::poll`] lists filesystems on removable drives; [`Volumes::mount_read_only`]
//! mounts one with `ro,nosuid,nodev,noexec` through `UDisks` (no root needed with the usual
//! polkit rules) and returns a [`FolderSource`] with the carrier facts; [`Volumes::unmount`]
//! releases it. Carrier facts are provenance only (D7).

use std::collections::{BTreeSet, HashMap};

use tapelib_core::ingest::CarrierFacts;
use tapelib_source_folder::FolderSource;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const DEST: &str = "org.freedesktop.UDisks2";

type Managed = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

/// A filesystem on a removable drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    pub object: String,
    pub device: String,
    pub label: Option<String>,
    pub uuid: Option<String>,
    pub fs_type: Option<String>,
    pub mount_points: Vec<String>,
}

#[derive(Debug)]
pub struct Volumes {
    bus: Connection,
}

fn s(v: Option<&OwnedValue>) -> Option<String> {
    let v = v?;
    let st: String = v.try_clone().ok()?.try_into().ok()?;
    (!st.is_empty()).then_some(st)
}

fn bytes_str(v: Option<&OwnedValue>) -> Option<String> {
    let b: Vec<u8> = v?.try_clone().ok()?.try_into().ok()?;
    let b: Vec<u8> = b.into_iter().take_while(|&c| c != 0).collect();
    (!b.is_empty()).then(|| String::from_utf8_lossy(&b).into_owned())
}

fn mounts(v: Option<&OwnedValue>) -> Vec<String> {
    let Some(v) = v else { return vec![] };
    let Ok(list) =
        <Vec<Vec<u8>>>::try_from(v.try_clone().unwrap_or_else(|_| OwnedValue::from(0u8)))
    else {
        return vec![];
    };
    list.into_iter()
        .map(|b| {
            String::from_utf8_lossy(&b.into_iter().take_while(|&c| c != 0).collect::<Vec<_>>())
                .into_owned()
        })
        .collect()
}

fn err(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

impl Volumes {
    pub fn system() -> std::io::Result<Self> {
        Ok(Self {
            bus: Connection::system().map_err(err)?,
        })
    }

    fn managed(&self) -> std::io::Result<Managed> {
        let p = Proxy::new(
            &self.bus,
            DEST,
            "/org/freedesktop/UDisks2",
            "org.freedesktop.DBus.ObjectManager",
        )
        .map_err(err)?;
        p.call("GetManagedObjects", &()).map_err(err)
    }

    /// Filesystems on removable drives, right now.
    pub fn poll(&self) -> std::io::Result<Vec<Volume>> {
        let objs = self.managed()?;
        let removable: BTreeSet<String> = objs
            .iter()
            .filter_map(|(path, ifs)| {
                let d = ifs.get("org.freedesktop.UDisks2.Drive")?;
                let yes = |k: &str| {
                    d.get(k)
                        .and_then(|v| bool::try_from(v).ok())
                        .unwrap_or(false)
                };
                (yes("Removable") || yes("MediaRemovable") || yes("Ejectable"))
                    .then(|| path.to_string())
            })
            .collect();
        let mut out = Vec::new();
        for (path, ifs) in &objs {
            let (Some(block), Some(fs)) = (
                ifs.get("org.freedesktop.UDisks2.Block"),
                ifs.get("org.freedesktop.UDisks2.Filesystem"),
            ) else {
                continue;
            };
            let drive: Option<String> = block
                .get("Drive")
                .and_then(|v| OwnedObjectPath::try_from(v.try_clone().ok()?).ok())
                .map(|p| p.to_string());
            let hint_system = block
                .get("HintSystem")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(true);
            if !drive.as_ref().is_some_and(|d| removable.contains(d)) && hint_system {
                continue;
            }
            out.push(Volume {
                object: path.to_string(),
                device: bytes_str(block.get("PreferredDevice"))
                    .or_else(|| bytes_str(block.get("Device")))
                    .unwrap_or_default(),
                label: s(block.get("IdLabel")),
                uuid: s(block.get("IdUUID")),
                fs_type: s(block.get("IdType")),
                mount_points: mounts(fs.get("MountPoints")),
            });
        }
        out.sort_by(|a, b| a.object.cmp(&b.object));
        Ok(out)
    }

    /// Mounts read-only (or reuses a read-only mount) and returns the source.
    pub fn mount_read_only(&self, v: &Volume) -> std::io::Result<FolderSource> {
        let mp = if let Some(m) = v.mount_points.first() {
            m.clone()
        } else {
            let p = Proxy::new(
                &self.bus,
                DEST,
                v.object.as_str(),
                "org.freedesktop.UDisks2.Filesystem",
            )
            .map_err(err)?;
            let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
            opts.insert("options", Value::from("ro,nosuid,nodev,noexec"));
            opts.insert("auth.no_user_interaction", Value::from(true));
            let path: String = p.call("Mount", &(opts,)).map_err(err)?;
            path
        };
        let facts = CarrierFacts {
            source_kind: "card".into(),
            filesystem: v.fs_type.clone(),
            label: v.label.clone(),
            volume_serial: v.uuid.clone(),
            sd_cid: sd_cid(&v.device),
        };
        // FolderSource checks ST_RDONLY itself: a writable existing mount is refused later.
        Ok(FolderSource::new(mp, "card").with_facts(facts))
    }

    pub fn unmount(&self, v: &Volume) -> std::io::Result<()> {
        let p = Proxy::new(
            &self.bus,
            DEST,
            v.object.as_str(),
            "org.freedesktop.UDisks2.Filesystem",
        )
        .map_err(err)?;
        let opts: HashMap<&str, Value<'_>> = HashMap::new();
        p.call::<_, _, ()>("Unmount", &(opts,)).map_err(err)
    }
}

/// The SD card CID (`/sys/class/block/mmcblkN/device/cid`), when the reader exposes it.
fn sd_cid(device: &str) -> Option<String> {
    let name = device.rsplit('/').next()?;
    let disk = name.split_once('p').map_or(name, |(d, _)| d);
    std::fs::read_to_string(format!("/sys/class/block/{disk}/device/cid"))
        .ok()
        .map(|s| s.trim().to_owned())
}
