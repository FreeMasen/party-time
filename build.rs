//! Sets `cfg(browser)` for the browser-only demo build
//! (`wasm32-unknown-emscripten`, see .cargo/config.toml): no sockets, threads
//! or outgoing email/push there, so code that needs them is left out.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(browser)");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("emscripten") {
        println!("cargo::rustc-cfg=browser");
    }
}
