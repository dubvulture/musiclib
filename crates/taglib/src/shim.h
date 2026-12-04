#pragma once
#include <rust/cxx.h>

/// @brief C++ side of the bridge in src/lib.rs: signatures must match it exactly.
namespace shim {

// Defined in the generated lib.rs.h, which includes this header.
struct FlacInfo;

/// @brief Version of the TagLib library loaded at run time.
rust::String version();

/// @brief Reads the Vorbis comments, picture metadata and STREAMINFO of a FLAC file.
/// @param path File path as raw bytes.
/// @throws std::runtime_error If the path contains a NUL byte or the file is not a readable FLAC.
FlacInfo read_flac(rust::Slice<rust::u8 const> path);

} // namespace shim
