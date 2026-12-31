//! Gives the program its icon and version on Windows.

fn main() {
    println!("cargo::rerun-if-changed=../../assets/relay.ico");
    println!("cargo::rerun-if-changed=build.rs");
    #[cfg(windows)]
    winresource::WindowsResource::new()
        .set_icon("../../assets/relay.ico")
        .set("ProductName", "Relay")
        .set("FileDescription", "Relay")
        .compile().expect("the icon is added");
}
