use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The contract lives in the repo next to this crate; protox compiles it
    // in pure Rust, so no system protoc is needed. The whole proto dir is
    // watched, not one file: a new or edited .proto must regenerate the types.
    let proto_root = Path::new("../bmcloud-proto/proto");
    println!("cargo:rerun-if-changed={}", proto_root.display());

    let fds = protox::compile(
        [
            proto_root.join("bmcloud/device.proto"),
            proto_root.join("bmcloud/streams.proto"),
        ],
        [proto_root],
    )?;
    prost_build::Config::new().compile_fds(fds)?;
    Ok(())
}
