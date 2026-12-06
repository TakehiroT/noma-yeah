fn main() {
    println!("cargo:rerun-if-changed=assets/icons/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    compile_binary_resource("nomayeah", "NomaYeah", "nomayeah.exe");
    compile_binary_resource("nomayeah-mcp", "NomaYeah MCP Server", "nomayeah-mcp.exe");
}

fn compile_binary_resource(bin_name: &str, file_description: &str, original_filename: &str) {
    let mut resource = winresource::WindowsResource::new();
    resource
        .set_icon("assets/icons/icon.ico")
        // Task Manager and the file properties show these instead of the crate name.
        .set("ProductName", "NomaYeah")
        .set("FileDescription", file_description)
        .set("OriginalFilename", original_filename)
        .set("InternalName", bin_name)
        .set("LegalCopyright", "Copyright (c) 2026 nayuengin");
    resource
        .compile_for(bin_name)
        .expect("the Windows SDK resource compiler (rc.exe) embeds the icon");
}
