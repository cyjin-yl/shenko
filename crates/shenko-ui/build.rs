use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest as _, Sha256};

fn main() -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").ok_or("missing crate root")?);
    let output = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("missing build output")?);
    let assets = root.join("src/static");
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(assets.join("build-manifest.json"))?)?;
    let artifacts = manifest["artifacts"].as_object().ok_or("asset manifest lacks artifacts")?;
    // The browser build owns membership. No directory scan can admit an old
    // generation or an unrelated local file into the served product.
    let mut source = String::from("static ASSETS: &[Asset] = &[\n");
    for (index, name) in artifacts.keys().map(String::as_str).chain(["build-manifest.json"]).enumerate() {
        if name.is_empty() || name.split('/').any(|part| part.is_empty() || part.starts_with('.')
            || !part.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)))
        {
            return Err(format!("invalid browser asset name: {name}").into());
        }
        let path = assets.join(name);
        let bytes = fs::read(&path)?;
        let digest = format!("{:x}", Sha256::digest(&bytes));
        if let Some(artifact) = artifacts.get(name)
            && (artifact["bytes"].as_u64() != Some(bytes.len() as u64)
                || artifact["sha256"].as_str() != Some(digest.as_str()))
        {
            return Err(format!("browser asset bytes differ from manifest: {name}").into());
        }
        let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
        encoder.write_all(&bytes)?;
        let gzip = output.join(format!("asset-{index}.gz"));
        fs::write(&gzip, encoder.finish()?)?;
        println!("cargo:rerun-if-changed={}", path.display());
        writeln!(source, "    Asset {{ name: {name:?}, sha256: {digest:?}, body: include_bytes!({path:?}), gzip: include_bytes!({gzip:?}) }},")?;
    }
    source.push_str("];\n");
    fs::write(output.join("assets.rs"), source)?;
    Ok(())
}
