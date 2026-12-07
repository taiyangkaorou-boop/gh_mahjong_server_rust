use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=cpp_engine");
    let mut native = cc::Build::new();
    native
        .cpp(true)
        .std("c++14")
        .include("cpp_engine/include")
        .include("cpp_engine/vendor/mahjong")
        .include("cpp_engine/vendor/console")
        .files([
            "cpp_engine/src/rule_engine.cpp",
            "cpp_engine/vendor/mahjong/fan.cpp",
            "cpp_engine/vendor/mahjong/tile.cpp",
            "cpp_engine/vendor/mahjong/pack.cpp",
            "cpp_engine/vendor/mahjong/handtiles.cpp",
            "cpp_engine/vendor/console/console.cpp",
            "cpp_engine/vendor/console/print.cpp",
        ]);
    if native.get_compiler().is_like_msvc() {
        native.flag("/utf-8").flag("/EHsc");
    }
    if std::env::var("TARGET")?.ends_with("windows-gnullvm") {
        native.cpp_link_stdlib("c++");
    }
    native.compile("gbmj");
    println!("cargo:rerun-if-changed=proto/gbmj.proto");
    prost_build::Config::new()
        .protoc_executable(protoc_bin_vendored::protoc_bin_path()?)
        .compile_protos(&["proto/gbmj.proto"], &["proto"])?;
    Ok(())
}
