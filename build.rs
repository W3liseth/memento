//! Donne au programme son nom et son icône dans Windows : Gestionnaire des tâches, Explorateur,
//! barre des tâches. Sous macOS, dit ce dont il peut se passer.

use std::error::Error;
use std::fs::File;
use std::path::Path;

#[path = "src/logo.rs"]
mod logo;

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=src/logo.rs");
    let system = std::env::var("CARGO_CFG_TARGET_OS")?;
    if system == "macos" {
        // Absent avant macOS 12.3 : le mixage doit s'y ouvrir quand même.
        println!("cargo::rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
    }
    if system != "windows" {
        return Ok(());
    }
    let path = Path::new(&std::env::var("OUT_DIR")?).join("memento.ico");
    let mut icon = ico::IconDir::new(ico::ResourceType::Icon);
    for side in [16, 20, 24, 32, 40, 48, 64, 256] {
        let image = ico::IconImage::from_rgba_data(side, side, logo::draw(side as usize));
        icon.add_entry(ico::IconDirEntry::encode(&image)?);
    }
    icon.write(File::create(&path)?)?;

    const FRENCH: u16 = 0x040C;
    winresource::WindowsResource::new()
        .set_icon(path.to_str().ok_or("chemin de compilation illisible")?)
        .set_language(FRENCH)
        // Le Gestionnaire des tâches affiche la description comme nom de l'application.
        .set("FileDescription", "Memento")
        .set("ProductName", "Memento")
        .set("InternalName", "Memento")
        .set("OriginalFilename", "memento.exe")
        .compile()?;
    Ok(())
}
