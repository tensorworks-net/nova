fn main() {
    // The unoptimized CLI command dispatcher exceeds the MSVC default 1 MiB stack.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && std::env::var("OPT_LEVEL").as_deref() == Ok("0")
    {
        println!("cargo:rustc-link-arg-bin=nova-cli=/STACK:8388608");
    }
}
