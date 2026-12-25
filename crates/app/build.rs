//! Build script for `ringclip.exe`.
//!
//! It embeds the application manifest and the Windows version info block into
//! the executable. Antivirus scanners score unsigned files higher when they
//! carry no publisher or version metadata.
//!
//! The version comes from `CARGO_PKG_VERSION`, so it always matches
//! `Cargo.toml`.

use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=ringclip.manifest");

    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let parts: Vec<u32> = version
        .split('.')
        .take(3)
        .map(|part| {
            let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse().unwrap_or(0)
        })
        .collect();
    let get = |i: usize| parts.get(i).copied().unwrap_or(0);
    let (major, minor, patch) = (get(0), get(1), get(2));
    let numeric = format!("{major},{minor},{patch},0");
    let text = format!("{major}.{minor}.{patch}");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR")?);
    let manifest_path = out_dir.join("ringclip.manifest");
    std::fs::write(&manifest_path, include_str!("ringclip.manifest"))?;
    // rc.exe wants forward slashes in quoted paths.
    let manifest_rc = manifest_path.to_string_lossy().replace('\\', "/");

    // 24 = RT_MANIFEST. winver.h defines VOS_NT_WINDOWS32 and VFT_APP.
    let rc = format!(
        "#include <winver.h>\n\
         1 24 \"{manifest_rc}\"\n\
         1 VERSIONINFO\n\
         FILEVERSION {numeric}\n\
         PRODUCTVERSION {numeric}\n\
         FILEOS VOS_NT_WINDOWS32\n\
         FILETYPE VFT_APP\n\
         BEGIN\n\
         \x20 BLOCK \"StringFileInfo\"\n\
         \x20 BEGIN\n\
         \x20   BLOCK \"040904b0\"\n\
         \x20   BEGIN\n\
         \x20     VALUE \"CompanyName\", \"ringclip\"\n\
         \x20     VALUE \"FileDescription\", \"ringclip game clip recorder\"\n\
         \x20     VALUE \"FileVersion\", \"{text}\"\n\
         \x20     VALUE \"InternalName\", \"ringclip\"\n\
         \x20     VALUE \"LegalCopyright\", \"MIT License\"\n\
         \x20     VALUE \"OriginalFilename\", \"ringclip.exe\"\n\
         \x20     VALUE \"ProductName\", \"ringclip\"\n\
         \x20     VALUE \"ProductVersion\", \"{text}\"\n\
         \x20   END\n\
         \x20 END\n\
         \x20 BLOCK \"VarFileInfo\"\n\
         \x20 BEGIN\n\
         \x20   VALUE \"Translation\", 0x409, 1200\n\
         \x20 END\n\
         END\n"
    );

    let rc_path = out_dir.join("ringclip.rc");
    std::fs::write(&rc_path, rc)?;

    embed_resource::compile(&rc_path, embed_resource::NONE).manifest_required()?;
    Ok(())
}
