use std::env;
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=cow_node.c");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        let out = env::var_os("OUT_DIR").unwrap();
        let status = cc::Build::new().get_compiler().to_command()
            .args(["-shared", "-fPIC", "-fno-builtin", "-U_FORTIFY_SOURCE", "-Wall", "-Wextra", "-Werror", "cow_node.c", "-o"])
            .arg(Path::new(&out).join("libskyward_cow_node.so"))
            .status().expect("start the Android C compiler");
        assert!(status.success(), "build the recovery COW-node wait library");
    }
}
