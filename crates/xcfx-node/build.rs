use std::{env, fs, path::Path};

fn main() {
  let root = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("../..");
  let target = env::var("TARGET").unwrap();

  let pkg = fs::read_to_string(root.join("package.json")).unwrap();
  let lock = fs::read_to_string(root.join("Cargo.lock")).unwrap();

  let version = pkg
    .lines()
    .find_map(|l| l.strip_prefix("  \"version\": \"")?.split('"').next())
    .expect("version in package.json");
  let conflux = lock
    .split_once("name = \"cfx-rpc-cfx-types\"")
    .and_then(|(_, rest)| {
      rest
        .lines()
        .nth(1)?
        .strip_prefix("version = \"")?
        .strip_suffix('"')
    })
    .expect("cfx-rpc-cfx-types version in Cargo.lock");

  println!("cargo::rerun-if-changed=build.rs");
  println!("cargo::rerun-if-changed=../../package.json");
  println!("cargo::rerun-if-changed=../../Cargo.lock");
  println!("cargo::rustc-env=XCFX_NODE_BUILD_TARGET={target}");
  println!("cargo::rustc-env=XCFX_NODE_VERSION={version}");
  println!("cargo::rustc-env=XCFX_NODE_CONFLUX_VERSION={conflux}");
}
