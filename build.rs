fn main() {
    println!("cargo::rerun-if-changed=assets/icons/icon.ico");
    configure_test_shard();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    compile_binary_resource("nomayeah", "NomaYeah", "nomayeah.exe");
    compile_binary_resource("nomayeah-mcp", "NomaYeah MCP Server", "nomayeah-mcp.exe");
}

/// Optional CI unit-test sharding hook (`NOMAYEAH_TEST_SHARD`).
///
/// When unset (local development, `cargo xtask verify`, CI `clippy`), zero shard
/// cfgs are emitted so the entire crate compiles and lints identically.
/// When set by a dedicated CI unit-test shard job (`matrix`, `ui-tests`, or `core`),
/// only this root crate receives the skip cfgs — keeping all third-party dependency
/// fingerprints in the shared `app-test` cache 100% reusable while skipping unrelated
/// heavy test modules (`ui/tests.rs`, `ui/matrix_tests.rs`, `ui/tier2_harness.rs`,
/// `session/tests.rs`) from root-crate codegen.
fn configure_test_shard() {
    println!("cargo::rerun-if-env-changed=NOMAYEAH_TEST_SHARD");
    for cfg in [
        "nomayeah_test_shard",
        "nomayeah_shard_skip_matrix",
        "nomayeah_shard_skip_ui_tests",
        "nomayeah_shard_skip_tier2_harness",
        "nomayeah_shard_skip_session_tests",
    ] {
        println!("cargo::rustc-check-cfg=cfg({cfg})");
    }

    let raw = match std::env::var("NOMAYEAH_TEST_SHARD") {
        Ok(value) => value,
        Err(_) => return,
    };
    let shard = raw.trim();
    if shard.is_empty() {
        return;
    }

    println!("cargo::rustc-cfg=nomayeah_test_shard");
    match shard {
        "matrix" => {
            println!("cargo::rustc-cfg=nomayeah_shard_skip_ui_tests");
            println!("cargo::rustc-cfg=nomayeah_shard_skip_tier2_harness");
            println!("cargo::rustc-cfg=nomayeah_shard_skip_session_tests");
        }
        "ui-tests" => {
            println!("cargo::rustc-cfg=nomayeah_shard_skip_matrix");
            println!("cargo::rustc-cfg=nomayeah_shard_skip_tier2_harness");
            println!("cargo::rustc-cfg=nomayeah_shard_skip_session_tests");
        }
        "core" => {
            println!("cargo::rustc-cfg=nomayeah_shard_skip_matrix");
            println!("cargo::rustc-cfg=nomayeah_shard_skip_ui_tests");
        }
        other => {
            panic!(
                "unknown NOMAYEAH_TEST_SHARD value {other:?}; expected one of: matrix, ui-tests, core"
            );
        }
    }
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
