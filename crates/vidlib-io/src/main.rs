//! `vidlib-io hash <file>…`: prints `<content id> <method> <path>` per file, reading from the
//! medium (used by the VM test that corrupts blocks underneath the page cache).

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_none_or(|a| a != "hash") {
        eprintln!("usage: vidlib-io hash <file>...");
        return ExitCode::from(64);
    }
    let mut code = ExitCode::SUCCESS;
    for p in args.map(PathBuf::from) {
        match vidlib_io::hash_uncached(&p) {
            Ok(r) => println!(
                "{} {:?} {} {}",
                r.digests.id,
                r.method,
                if r.is_guaranteed() {
                    "guaranteed"
                } else {
                    "reduced"
                },
                p.display()
            ),
            Err(e) => {
                eprintln!("{}: {e}", p.display());
                code = ExitCode::FAILURE;
            }
        }
    }
    code
}
