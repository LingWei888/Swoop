//! Embed Windows application icon (crystal origami butterfly) and Per-Monitor V2 DPI manifest.

fn main() {
    println!("cargo:rerun-if-changed=assets/icons/swoop-butterfly.ico");
    println!("cargo:rerun-if-changed=assets/icons/swoop-butterfly.png");
    println!("cargo:rerun-if-changed=assets/icons/swoop-butterfly.svg");
    println!("cargo:rerun-if-changed=swoop-desktop.manifest");

    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icons/swoop-butterfly.ico");
        res.set_manifest_file("swoop-desktop.manifest");
        res.set("ProductName", "Swoop");
        res.set("FileDescription", "Swoop Desktop AI Assistant");
        res.set("LegalCopyright", "Copyright (c) Swoop Contributors");
        if let Err(err) = res.compile() {
            panic!("failed to compile Windows icon/manifest resource: {err}");
        }
    }
}
