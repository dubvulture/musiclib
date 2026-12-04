fn main() {
    // Find the system TagLib. pkg-config tells cargo how to link it and
    // returns the include paths the C++ compiler needs.
    let taglib = pkg_config::Config::new()
        .atleast_version("2.0")
        .probe("taglib")
        .unwrap_or_else(|err| {
            panic!("cannot find TagLib >= 2.0 via pkg-config: {err}")
        });

    // Generate the C++ half of the bridge declared in src/lib.rs, and compile it together with our
    // shim into one static library.
    cxx_build::bridge("src/lib.rs")
        .file("src/shim.cpp")
        .includes(&taglib.include_paths)
        .std("c++17")
        .compile("taglib-shim");

    println!("cargo:rerun-if-changed=src/shim.cpp");
    println!("cargo:rerun-if-changed=src/shim.h");
}
