// embeds the icon and version info into the .exe
// reads from there (winresource takes it from Cargo.toml).
fn main() {
    println!("cargo:rerun-if-changed=assets/clip.ico");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/clip.ico")
        .set("ProductName", "Clip")
        .set("FileDescription", "Clip - instant replay and screen recorder")
        .set("OriginalFilename", "Clip.exe");
    if let Err(e) = res.compile() {
        println!("cargo:warning=could not embed Windows resources: {e}");
    }
}
