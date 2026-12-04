#include "taglib/src/shim.h"
#include "taglib/src/lib.rs.h" // shared struct definitions

#include <taglib/flacfile.h>
#include <taglib/flacpicture.h>
#include <taglib/flacproperties.h>
#include <taglib/tstring.h>
#include <taglib/tversionnumber.h>
#include <taglib/xiphcomment.h>

#include <algorithm>
#include <iterator>
#include <stdexcept>
#include <string>

namespace shim {

namespace {
/// @brief Converts a TagLib string to UTF-8.
rust::String asRustString(TagLib::String const& s)
{
    return rust::String(s.to8Bit(true));
}

/// @brief Converts path from Rust into a NUL-terminated string for TagLib.
/// @throws std::runtime_error If the path contains a NUL byte.
std::string asStdString(rust::Slice<rust::u8 const> s)
{
    if (std::find(s.begin(), s.end(), '\0') != s.end()) {
        // what() stops at the NUL, so the message shows the path up to it.
        throw std::runtime_error(
            "NUL byte in path " + std::string(reinterpret_cast<char const*>(s.data()), s.size())
        );
    }

    return std::string(reinterpret_cast<char const*>(s.data()), s.size());
}
} // namespace

rust::String version()
{
    return asRustString(TagLib::runtimeVersion().toString());
}

FlacInfo read_flac(rust::Slice<rust::u8 const> path)
{
    FlacInfo info{};
    auto const name = asStdString(path);
    auto file = TagLib::FLAC::File(name.c_str());
    if (!file.isValid()) {
        throw std::runtime_error("Invalid file " + name);
    }
    // Vorbis comments: keys upper-cased and sorted by TagLib, values in file order.
    // The header allows nullptr, though TagLib 2.3 returns an empty comment.
    auto const* comment = file.xiphComment();
    if (comment != nullptr) {
        for (auto const& [key, values] : comment->fieldListMap()) {
            rust::Vec<rust::String> rustValues{};
            std::transform(
                values.begin(),
                values.end(),
                std::back_inserter(rustValues),
                asRustString
            );
            info.fields.push_back(
                Field{
                    asRustString(key),
                    std::move(rustValues),
                }
            );
        }
    }
    // Picture metadata only; `file` owns the pointers.
    for (auto const* picture : file.pictureList()) {
        info.pictures.push_back(
            Picture{
                picture->type(),
                asRustString(picture->mimeType()),
                asRustString(picture->description()),
                static_cast<rust::u32>(picture->width()),
                static_cast<rust::u32>(picture->height()),
                picture->data().size()
            }
        );
    }
    // STREAMINFO. MD5 of the decoded audio; all zeros if the encoder skipped it.
    auto const* audioProps = file.audioProperties();
    if (audioProps == nullptr) {
        throw std::runtime_error("No audio properties for " + name);
    }
    auto const signature = audioProps->signature();
    if (signature.size() != 16) {
        throw std::runtime_error("Invalid signature for " + name);
    }
    std::copy(signature.begin(), signature.end(), info.audio.md5.begin());
    info.audio.sample_rate = audioProps->sampleRate();
    info.audio.bits = audioProps->bitsPerSample();
    info.audio.channels = audioProps->channels();
    info.audio.duration_ms = audioProps->lengthInMilliseconds();

    return info;
}

} // namespace shim
