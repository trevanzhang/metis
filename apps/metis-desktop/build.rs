fn main() {
    println!("cargo:rerun-if-changed=resources/metis.rc");
    println!("cargo:rerun-if-changed=../../assets/branding/metis.ico");
    println!("cargo:rerun-if-changed=../../assets/branding/metis-tray-32.png");
    println!("cargo:rerun-if-changed=../../assets/branding/metis-icon-512.png");
    println!("cargo:rerun-if-changed=../../assets/branding/metis-icon-dark-512.png");

    #[cfg(target_os = "windows")]
    {
        embed_resource::compile_for("resources/metis.rc", ["metis"], embed_resource::NONE)
            .manifest_required()
            .expect("failed to compile Windows icon resource for metis.exe");
    }
}
