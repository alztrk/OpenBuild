//! Build script of the `build-script-demo` fixture.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(demo_flag)");
    println!("cargo::rustc-cfg=demo_flag");
    println!("cargo::rerun-if-changed=build.rs");
}
