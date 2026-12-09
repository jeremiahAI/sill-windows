#!/usr/bin/env python3
"""Type-check real Windows modules on a Mac without installing a Windows C toolchain.

Like the stage 2 harness, substitutes identity/TLS construction only. FDK's exact
cached Rust bindings are copied into a build-script-free crate: no FDK signatures
are mocked. Native FDK linking is exercised by `cargo --offline test` on the Mac;
a linked Windows build and desktop runtime tests must be performed on Windows.
"""
import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
STUBS = 'pub mod tls { pub fn config(_: &crate::identity::Identity)->anyhow::Result<rustls::ServerConfig>{unimplemented!()} }\npub mod identity {\nuse std::path::{Path,PathBuf};\nuse anyhow::Result;\n#[derive(Clone)]pub struct Device{pub fingerprint:String,pub name:String,pub model:Option<String>,pub paired_at:f64}\npub struct Identity{pub private_key:Vec<u8>,pub recognition_key:[u8;32],pub fingerprint:[u8;32],pub devices:Vec<Device>,pub directory:PathBuf}\nimpl Identity {\npub fn load(_: &Path)->Result<Self>{unimplemented!()}\npub fn save_devices(&self)->Result<()>{Ok(())}\npub fn read_devices(_: &Path)->Result<Vec<Device>>{Ok(vec![])}\npub fn paired(&self,_:&[u8;32])->bool{true}\npub fn add_device(&mut self,_:&[u8;32],_:String,_:Option<String>)->Result<()>{Ok(())}\n}\npub fn default_directory()->Result<PathBuf>{unimplemented!()}\npub fn read_secret(_: &Path)->Result<Vec<u8>>{unimplemented!()}\npub fn fingerprint(_: &[u8])->Result<[u8;32]>{Ok([0;32])}\npub fn mac_id(_: &[u8;32])->String{String::new()}\npub fn encode(b: &[u8])->String{use base64::Engine;base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)}\npub fn decode(_: &str,_:usize)->Result<Vec<u8>>{Ok(vec![0;32])}\npub fn atomic_write(_: &Path,_: &[u8])->Result<()>{Ok(())}\npub fn write_secret(_: &Path,_: &[u8])->Result<()>{Ok(())}\n}\n'

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, default=Path(tempfile.gettempdir()) / "sill-windows-check")
    args = parser.parse_args()
    destination = args.directory.resolve()
    if destination == ROOT or ROOT in destination.parents:
        parser.error("choose a directory outside the source checkout")
    (destination / "src").mkdir(parents=True, exist_ok=True)
    manifest = (ROOT / "Cargo.toml").read_text()
    manifest = manifest.replace('name = "sill-windows"', 'name = "sill-windows-check"', 1)
    manifest = re.sub(r'^build = .*\n', '', manifest, flags=re.M)
    manifest = re.sub(r'^(rcgen|x509-parser) = .*\n', '', manifest, flags=re.M)
    manifest = manifest.replace('features = ["ring", "std"]', 'features = ["std"]')
    manifest = manifest.replace('features = ["ring"]', 'features = []')
    manifest = re.sub(r'\[build-dependencies\]\n.*?(?=\[|\Z)', '', manifest, flags=re.S)
    manifest = manifest.replace('fdk-aac-sys = "0.5.0"', 'fdk-aac-sys = { path = "fdk-bindings" }')
    manifest += '\n[lib]\nname = "sill_windows"\n\n[[bin]]\nname = "sill-windows-main-check"\npath = ' + repr(str(ROOT / 'src/main.rs')).replace("'", '"') + '\n'
    (destination / "Cargo.toml").write_text(manifest)
    shutil.copyfile(ROOT / "Cargo.lock", destination / "Cargo.lock")
    library = (ROOT / "src/lib.rs").read_text()
    def module(match):
        name = match.group(1)
        if name in ("identity", "tls"):
            return ""
        return '#[path = "' + str(ROOT / "src" / (name + ".rs")) + '"] pub mod ' + name + ';'
    library = re.sub(r'^pub mod (\w+);', module, library, flags=re.M)
    (destination / "src/lib.rs").write_text(library + "\n" + STUBS)
    cargo_home = Path(os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")))
    cached = sorted((cargo_home / "registry/src").glob("*/fdk-aac-sys-0.5.0/src"))
    if not cached:
        parser.error("fdk-aac-sys 0.5.0 must already be fetched; this harness installs nothing")
    bindings = destination / "fdk-bindings"
    (bindings / "src").mkdir(parents=True, exist_ok=True)
    (bindings / "Cargo.toml").write_text('[package]\nname="fdk-aac-sys"\nversion="0.5.0"\nedition="2021"\n')
    for name in ("lib.rs", "bindings.rs"):
        shutil.copyfile(cached[0] / name, bindings / "src" / name)
    subprocess.run(["cargo", "--offline", "clippy", "--manifest-path", str(destination / "Cargo.toml"),
                    "--target", "x86_64-pc-windows-msvc", "--", "-D", "warnings"], cwd=ROOT, check=True)

if __name__ == "__main__":
    main()
