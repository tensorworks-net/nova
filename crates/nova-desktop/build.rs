fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    println!("cargo:rerun-if-changed=icons/nova.ico");
    winresource::WindowsResource::new()
        .set("CompanyName", "Tensorworks")
        .set("ProductName", "Nova")
        .set("FileDescription", "Nova")
        .set_icon("icons/nova.ico")
        .compile()
        .expect("compile Nova's Windows icon resources");

    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'");
    }
}
