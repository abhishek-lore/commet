fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/commet.ico");
        res.set_manifest_file("assets/commet.exe.manifest");
        res.compile()
            .expect("Failed to compile Windows icon resource");
    }
}
