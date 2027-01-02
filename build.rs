fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto");
    // protox compiles the schemas in Rust, so building does not need protoc.
    for (file, include) in [
        ("studio.proto", "proto/zmk"),
        ("trackball.proto", "proto/rokibo"),
        ("runtime_behaviors.proto", "proto/ihiroky"),
        ("display.proto", "proto/rokibo"),
        ("virtual_touchpad.proto", "proto/ihiroky"),
        ("pmw3610.proto", "proto/cormoran"),
        ("runtime_combo.proto", "proto/cormoran"),
        ("runtime_macro.proto", "proto/cormoran"),
        ("ble_management.proto", "proto/cormoran"),
    ] {
        prost_build::compile_fds(protox::compile([file], [include])?)?;
    }
    Ok(())
}
