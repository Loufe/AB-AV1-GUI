fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=icons/app.rc");
        println!("cargo:rerun-if-changed=icons/icon.ico");
        if let Err(error) =
            embed_resource::compile("icons/app.rc", embed_resource::NONE).manifest_required()
        {
            panic!("Windows icon compilation failed: {error:?}");
        }
    }
}
