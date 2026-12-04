#pragma once
#include <rust/cxx.h>

/// @brief C++ side of the bridge in src/lib.rs: signatures must match it exactly.
namespace shim {

/// @brief Version of the TagLib library loaded at run time.
rust::String version();

} // namespace shim
