fn main() {
    // Find the system TagLib (Alpine: taglib-dev). pkg-config returns the include paths the C++
    // compiler needs and, with `cargo_metadata`, tells cargo how to link it.
    let probe = |cargo_metadata| {
        pkg_config::Config::new()
            .atleast_version("2.0")
            .cargo_metadata(cargo_metadata)
            .probe("taglib")
            .unwrap_or_else(|err| {
                panic!("cannot find TagLib >= 2.0 via pkg-config (taglib-dev): {err}")
            })
    };
    let taglib = probe(false);

    // Generate the C++ half of the bridge declared in src/lib.rs, and compile it together with our
    // shim into one static library.
    cxx_build::bridge("src/lib.rs")
        .file("src/shim.cpp")
        .includes(&taglib.include_paths)
        .std("c++17")
        .compile("taglib-shim");

    // TagLib must come after the shim that uses it on the link line: a linker that drops shared
    // libraries nothing before them needs (`--as-needed`, as on Alpine) would drop it otherwise.
    probe(true);

    println!("cargo:rerun-if-changed=src/shim.cpp");
    println!("cargo:rerun-if-changed=src/shim.h");
}
