use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=assets/bubbletty.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let icon =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo sets manifest dir"))
            .join("assets")
            .join("bubbletty.ico");
    let icon = icon.to_string_lossy();

    let mut resource = winresource::WindowsResource::new();
    resource.set_icon(&icon);
    resource
        .compile()
        .expect("embedding the Windows executable icon");
}
