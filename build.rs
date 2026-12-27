fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    winresource::WindowsResource::new()
        .set_icon("assets/icon.ico")
        .set("ProductName", "SSX SystemInfo")
        .set("FileDescription", "SSX SystemInfo")
        .compile()
        .expect("could not embed the icon");
}
