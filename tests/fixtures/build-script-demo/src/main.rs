fn main() {
    if cfg!(demo_flag) {
        println!("build-script-demo: demo_flag is set by build.rs");
    } else {
        println!("build-script-demo: demo_flag is not set");
    }
}
