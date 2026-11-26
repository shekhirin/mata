fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let _ = cc::Build::new;
}
