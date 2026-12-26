//! Écrit le logo dans les formats qu'attendent les installeurs :
//! `cargo run --release --example icones -- <dossier>`.

use std::error::Error;
use std::fs::File;
use std::path::PathBuf;

#[path = "../src/logo.rs"]
mod logo;

fn main() -> Result<(), Box<dyn Error>> {
    let folder = PathBuf::from(std::env::args_os().nth(1).ok_or("dossier manquant")?);
    std::fs::create_dir_all(&folder)?;
    let mut icon = ico::IconDir::new(ico::ResourceType::Icon);
    for side in [16, 32, 48, 64, 128, 256, 512, 1024] {
        let image = ico::IconImage::from_rgba_data(side, side, logo::draw(side as usize));
        image.write_png(File::create(folder.join(format!("{side}.png")))?)?;
        if side <= 256 {
            icon.add_entry(ico::IconDirEntry::encode(&image)?);
        }
    }
    icon.write(File::create(folder.join("memento.ico"))?)?;
    Ok(())
}
