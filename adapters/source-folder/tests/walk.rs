#![allow(clippy::unwrap_used)]

use tapelib_ports::Source;
use tapelib_source_folder::{FolderSource, accounted};

#[test]
fn walk_accounts_for_everything_and_never_follows_links() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    std::fs::create_dir_all(r.join("DCIM/100")).unwrap();
    std::fs::write(r.join("DCIM/100/A.MP4"), b"a").unwrap();
    std::fs::write(r.join("x.txt"), b"xx").unwrap();
    std::os::unix::fs::symlink("/etc", r.join("link")).unwrap();
    let s = FolderSource::new(r, "folder");
    assert!(!s.read_only(), "a tempdir is writable");
    let w = s.walk().unwrap();
    assert!(accounted(&w.accounting), "{:?}", w.accounting);
    assert_eq!(
        w.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>(),
        vec![b"DCIM/100/A.MP4".to_vec(), b"x.txt".to_vec()]
    );
    assert_eq!(w.symlinks, vec![b"link".to_vec()]);
    assert_eq!((w.accounting.dirs, w.accounting.symlinks), (2, 1));
    assert!(s.open(b"../etc/passwd").is_err());
    assert_eq!(
        s.reread_uncached(b"x.txt").unwrap().digests.id,
        tapelib_core::id::ContentId::of(b"xx")
    );
}
