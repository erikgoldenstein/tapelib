//! Print what the own readers find in each file given.
fn main() {
    for a in std::env::args().skip(1) {
        let p = tapelib_media::probe(std::path::Path::new(&a));
        println!("{a}: {:?} {:?}\n  {:?}", p.readers, p.errors, p.fields);
    }
}
