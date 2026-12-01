fn main() {
    println!("cargo:rerun-if-changed=resources/huaji.rc");
    println!("cargo:rerun-if-changed=resources/huaji.ico");
    println!("cargo:rerun-if-changed=resources/huaji.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("resources/huaji.rc", embed_resource::NONE)
            .manifest_required()
            .expect("could not embed the Windows application manifest and icon");
    }
}
