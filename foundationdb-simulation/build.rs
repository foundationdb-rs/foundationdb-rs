use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rustc-check-cfg=cfg(coverage)");

    let bindings = bindgen::Builder::default()
        .header("src/headers/CWorkload.h")
        .generate()
        .expect("generate bindings");

    let out_path = PathBuf::from(env::var("OUT_DIR").unwrap());
    bindings
        .write_to_file(out_path.join("bindings.rs"))
        .expect("write bindings");
}
