#include "taglib/src/shim.h"

#include <taglib/tstring.h>
#include <taglib/tversionnumber.h>

namespace shim {

namespace {
/// @brief Converts a TagLib string to UTF-8.
rust::String asRustString(TagLib::String const& s)
{
    return rust::String(s.to8Bit(true));
}
} // namespace

rust::String version()
{
    return asRustString(TagLib::runtimeVersion().toString());
}

} // namespace shim
