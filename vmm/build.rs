use std::process::Command;

fn main() {
    // Rust plugins must be built with the same compiler as the VM: see builtin/native/rust.rs.
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let version = Command::new(rustc)
        .arg("-vV")
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|text| {
            let release = text.lines().next().unwrap_or("rustc").trim().to_string();
            let host = text.lines().find_map(|line| line.strip_prefix("host: ")).unwrap_or("").trim().to_string();
            format!("{release} {host}")
        })
        .unwrap_or_else(|| "rustc unknown".to_string());
    println!("cargo:rustc-env=IONVM_RUSTC={version}");
    println!("cargo:rerun-if-env-changed=RUSTC");
}
