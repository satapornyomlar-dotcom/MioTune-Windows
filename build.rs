fn main() {
    println!("cargo:rerun-if-changed=assets/app_icon.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/app_icon.ico");
        res.compile().expect("Failed to embed Windows application icon");
    }
}
