fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    embed_resource::compile("assets/app.rc", embed_resource::NONE).manifest_required().unwrap();
    // Only the copy that captures the screen uses these: the program opens without them, faster and lighter, and also on
    // the editions of Windows that come without Media Foundation ("N").
    for dll in ["mfplat.dll", "d3d12.dll", "d3d11.dll", "dxgi.dll", "avrt.dll"] {
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}");
    }
    println!("cargo:rustc-link-arg-bins=delayimp.lib");
}
