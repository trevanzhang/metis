fn main() {
    println!("cargo:rerun-if-changed=resources/metis.rc");
    println!("cargo:rerun-if-changed=../../assets/branding/metis.ico");

    #[cfg(target_os = "windows")]
    {
        embed_resource::compile_for("resources/metis.rc", ["metis"], embed_resource::NONE)
            .manifest_required()
            .expect("failed to compile Windows icon resource for metis.exe");
    }
}
