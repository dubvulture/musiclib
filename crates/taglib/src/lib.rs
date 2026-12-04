//! Safe Rust bindings for the parts of TagLib this app uses.

#[cxx::bridge(namespace = "shim")]
mod ffi {
    unsafe extern "C++" {
        include!("taglib/src/shim.h");

        fn version() -> String;
    }
}

/// Version of the TagLib library linked at run time, e.g. "2.3.2".
pub fn version() -> String {
    ffi::version()
}

#[cfg(test)]
mod tests {
    #[test]
    fn links_taglib_2() {
        let version = super::version();
        assert!(version.starts_with("2."), "{version}");
    }
}
