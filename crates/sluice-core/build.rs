//! Packs the shipped search plugins (`plugins/nova3` at the workspace root) into the
//! program, so a fresh PC gets the reviewed search plugins without extra setup.

use std::fmt::Write as _;
use std::path::PathBuf;

// Only embed reviewed sources. Never walk a developer's local plugin folder
// for account settings, downloaded scripts, icons or cache files.
const BUNDLE: &[&str] = &[
    "__init__.py", "helpers.py", "nova2.py", "nova2dl.py", "novaprinter.py",
    "socks.py", "tracker_scrape.py", "sitelists.py", "COPYING-GPL-3.0.txt",
    "engines/__init__.py", "engines/acgrip.py", "engines/animetosho.py",
    "engines/bitsearch.py", "engines/mikanani.py", "engines/nyaasi.py",
    "engines/piratebay.py", "engines/torrentscsv.py", "engines/tsukihime.py",
];

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let root = manifest.join("..").join("..").join("plugins").join("nova3");
    println!("cargo:rerun-if-changed={}", root.display());
    let mut code = String::from("pub static BUNDLED_NOVA3: &[(&str, &[u8])] = &[\n");
    for rel in BUNDLE {
        let f = root.join(rel);
        println!("cargo:rerun-if-changed={}", f.display());
        let abs = f.canonicalize().unwrap().to_string_lossy().replace('\\', "/");
        let abs = abs.trim_start_matches("//?/");
        writeln!(code, "    ({rel:?}, include_bytes!({abs:?})),").unwrap();
    }
    let font_license = manifest.join("../../app/assets/fonts/OFL.txt");
    println!("cargo:rerun-if-changed={}", font_license.display());
    writeln!(code, r#"    ("OFL.txt", include_bytes!({font_license:?})),"#).unwrap();
    code.push_str("];\n");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("bundled_nova3.rs");
    std::fs::write(out, code).unwrap();
}
