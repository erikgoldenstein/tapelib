use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=TAPELIB_GIT_REV");
    if let Ok(rev) = std::env::var("TAPELIB_GIT_REV")
        && !rev.trim().is_empty()
    {
        println!("cargo:rustc-env=TAPELIB_GIT_REV={}", rev.trim());
        return;
    }
    if let Ok(out) = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        && out.status.success()
    {
        let rev = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !rev.is_empty() {
            println!("cargo:rustc-env=TAPELIB_GIT_REV={rev}");
        }
    }
}
