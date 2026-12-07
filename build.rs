fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    let mut r = winresource::WindowsResource::new();
    r.set_icon("assets/icon.ico").set("ProductName", "Robo-Paste").set("FileDescription", "Robo-Paste");
    r.compile().unwrap();
}
