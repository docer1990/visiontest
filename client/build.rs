use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=VISIONTEST_BUILD_METADATA");
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let metadata = env::var_os("VISIONTEST_BUILD_METADATA").map(PathBuf::from);
    for name in ["daemon-build.sha256", "version", "help"] {
        let contents = metadata.as_ref().map_or_else(Vec::new, |dir| {
            let path = dir.join(name);
            println!("cargo:rerun-if-changed={}", path.display());
            fs::read(path).expect("read bundled CLI metadata")
        });
        fs::write(output.join(name), contents).unwrap();
    }
}
