#include "taglib/src/shim.h"
#include "taglib/src/lib.rs.h" // shared struct definitions

#include <taglib/flacfile.h>
#include <taglib/flacpicture.h>
#include <taglib/flacproperties.h>
#include <taglib/mp4file.h>
#include <taglib/mp4item.h>
#include <taglib/mp4tag.h>
#include <taglib/opusfile.h>
#include <taglib/tstring.h>
#include <taglib/tversionnumber.h>
#include <taglib/xiphcomment.h>

#include <algorithm>
#include <charconv>
#include <cstdint>
#include <iterator>
#include <limits>
#include <memory>
#include <optional>
#include <stdexcept>
#include <string>
#include <system_error>
#include <vector>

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

/// @brief Converts a Rust string to a UTF-8 TagLib string.
/// @throws std::runtime_error If the string contains a NUL byte.
TagLib::String asTagLibString(rust::String const& s)
{
    if (std::find(s.begin(), s.end(), '\0') != s.end()) {
        throw std::runtime_error("NUL byte in key or value " + std::string(s));
    }

    // Via std::string: TagLib's char* constructor reads up to a NUL, and rust::String has none.
    auto const tmp = std::string(s.data(), s.size());
    return TagLib::String(tmp, TagLib::String::Type::UTF8);
}

/// @brief Copies TagLib bytes into a Rust vector.
rust::Vec<rust::u8> asRustBytes(TagLib::ByteVector const& bytes)
{
    rust::Vec<rust::u8> res{};
    res.reserve(bytes.size());
    std::copy(bytes.begin(), bytes.end(), std::back_inserter(res));
    return res;
}

/// @brief Metadata of one picture, without its bytes.
Picture asPicture(TagLib::FLAC::Picture const& picture, bool inComment)
{
    return Picture{
        picture.type(),
        asRustString(picture.mimeType()),
        asRustString(picture.description()),
        static_cast<rust::u32>(picture.width()),
        static_cast<rust::u32>(picture.height()),
        picture.data().size(),
        inComment,
    };
}

/// @brief An item with its values as text, as Mp4Item documents them; nothing for the types that
/// have no text form: pictures, binary data, Apple's stem data and invalid items.
std::optional<Mp4Item> asMp4Item(TagLib::String const& name, TagLib::MP4::Item const& item)
{
    Mp4Item res{
        asRustString(name),
        {},
    };

    switch (item.type()) {
        case TagLib::MP4::Item::Type::StringList: {
            for (auto const& string : item.toStringList()) {
                res.values.push_back(asRustString(string));
            }
            break;
        }
        case TagLib::MP4::Item::Type::IntPair: {
            auto const pair = item.toIntPair();
            res.values = {std::to_string(pair.first) + "/" + std::to_string(pair.second)};
            break;
        }
        case TagLib::MP4::Item::Type::Bool: {
            res.values = {item.toBool() ? "1" : "0"};
            break;
        }
        case TagLib::MP4::Item::Type::Byte: {
            res.values = {std::to_string(item.toByte())};
            break;
        }
        case TagLib::MP4::Item::Type::Int: {
            res.values = {std::to_string(item.toInt())};
            break;
        }
        case TagLib::MP4::Item::Type::UInt: {
            res.values = {std::to_string(item.toUInt())};
            break;
        }
        case TagLib::MP4::Item::Type::LongLong: {
            res.values = {std::to_string(item.toLongLong())};
            break;
        }
        default:
            return std::nullopt;
    }

    return res;
}

/// @brief Checks that TagLib can save an atom named `name`: four Latin-1 characters, such as
/// `©ART`, or a freeform `----:<mean>:<name>`. TagLib has no check of its own: it saves any other
/// name as a malformed atom, and drops a malformed freeform name without a word.
/// @throws std::invalid_argument If `name` is neither.
void checkAtomName(TagLib::String const& name)
{
    auto const parts = name.split(":");
    bool const freeform =
        name.startsWith("----:") && parts.size() == 3 && !parts[1].isEmpty() && !parts[2].isEmpty();
    bool const plain = name.size() == 4
                    && !name.startsWith("----")
                    && std::all_of(name.begin(), name.end(), [](wchar_t c) { return c <= 0xFF; });
    if (!freeform && !plain) {
        throw std::invalid_argument("Invalid MP4 atom name: " + name.to8Bit(true));
    }
}

/// @brief The item of a `trkn` or `disk` atom from its value, "number/total".
/// @throws std::invalid_argument If `value` is not of that form.
TagLib::MP4::Item asIntPair(rust::String const& value)
{
    auto const fail = [&] {
        throw std::invalid_argument("Expected \"number/total\", got: " + std::string(value));
    };
    // The whole range must be one number, not negative: from_chars stops at the first character it
    // can't parse, and takes a minus sign.
    auto const parse = [&](char const* first, char const* last) {
        int number = -1;
        auto const [end, error] = std::from_chars(first, last, number);
        // TagLib saves each number as a 16-bit integer.
        if (error != std::errc{}
            || end != last
            || number < 0
            || number > std::numeric_limits<std::int16_t>::max()) {
            fail();
        }
        return number;
    };

    auto const* first = value.data();
    auto const* last = first + value.size();
    auto const* slash = std::find(first, last, '/');
    if (slash == last) {
        fail();
    }
    return TagLib::MP4::Item(parse(first, slash), parse(slash + 1, last));
}

/// @brief Every field of a Vorbis comment: keys upper-cased and sorted by TagLib, values in file
/// order.
rust::Vec<Field> asFields(TagLib::Ogg::XiphComment const& comment)
{
    rust::Vec<Field> fields{};
    for (auto const& [key, values] : comment.fieldListMap()) {
        rust::Vec<rust::String> rustValues{};
        std::transform(values.begin(), values.end(), std::back_inserter(rustValues), asRustString);
        fields.push_back(Field{asRustString(key), std::move(rustValues)});
    }
    return fields;
}

/// @brief Applies `changes` to a Vorbis comment in memory; the caller saves the file.
/// @throws std::invalid_argument If a key is invalid or a value empty. As edits stay in memory
///         until the save, a throw leaves the file untouched, though `comment` is half changed.
void applyChanges(TagLib::Ogg::XiphComment& comment, rust::Slice<FieldChange const> changes)
{
    // Every change is checked before any is made, so a bad one leaves the comment as it was.
    for (auto const& [key, values] : changes) {
        if (!comment.checkKey(asTagLibString(key))) {
            throw std::invalid_argument("Invalid key: " + std::string(key));
        }
        // addField() would drop an empty value without telling.
        if (std::any_of(values.begin(), values.end(), [](auto const& v) { return v.empty(); })) {
            throw std::invalid_argument("Key should not have empty value: " + std::string(key));
        }
    }
    for (auto const& [key, values] : changes) {
        auto const tlKey = asTagLibString(key);
        comment.removeFields(tlKey);
        for (auto const& value : values) {
            comment.addField(tlKey, asTagLibString(value), false); // false: append, keeping every value
        }
    }
}

/// @brief A TagLib::FLAC::File wrapper guaranteed to be valid.
class FlacFile
{
public:
    explicit FlacFile(rust::Slice<rust::u8 const> path)
      : name(asStdString(path))
      , file(name.c_str())
    {
        if (!file.isValid()) {
            throw std::runtime_error("Invalid file " + name);
        }
    }

    /// @brief Every picture: PICTURE blocks first, then those in the Vorbis comments, which
    /// TagLib parses out of METADATA_BLOCK_PICTURE and COVERART. The file owns the pointers.
    TagLib::List<TagLib::FLAC::Picture*> pictures()
    {
        auto all = file.pictureList();
        if (auto* comment = file.xiphComment(); comment != nullptr) {
            all.append(comment->pictureList());
        }
        return all;
    }

    /// @brief The `index`-th picture, counted as in pictures().
    /// @throws std::out_of_range If the file has no picture at `index`.
    TagLib::FLAC::Picture const& picture(rust::usize index)
    {
        auto const all = pictures();
        if (index >= all.size()) {
            throw std::out_of_range("No picture at index " + std::to_string(index) + " in " + name);
        }
        return *all[index];
    }

    void save()
    {
        if (!file.save()) {
            throw std::runtime_error("Could not save FLAC file " + name);
        }
    }

    std::string name;
    TagLib::FLAC::File file;
};

/// @brief A TagLib::MP4::File wrapper guaranteed to be valid.
class Mp4File
{
public:
    explicit Mp4File(rust::Slice<rust::u8 const> path)
      : name(asStdString(path))
      , file(name.c_str())
    {
        if (!file.isValid() || file.tag() == nullptr) {
            throw std::runtime_error("Invalid file " + name);
        }
    }

    void save()
    {
        if (!file.save()) {
            throw std::runtime_error("Could not save MP4 file " + name);
        }
    }

    std::string name;
    TagLib::MP4::File file;
};
/// @brief A TagLib::Ogg::Opus::File wrapper guaranteed to be valid, with its comment.
class OpusFile
{
public:
    explicit OpusFile(rust::Slice<rust::u8 const> path)
      : name(asStdString(path))
      , file(name.c_str())
    {
        if (!file.isValid() || file.tag() == nullptr) {
            throw std::runtime_error("Invalid file " + name);
        }
    }

    void save()
    {
        if (!file.save()) {
            throw std::runtime_error("Could not save Opus file " + name);
        }
    }

    std::string name;
    TagLib::Ogg::Opus::File file;
};
} // namespace

rust::String version()
{
    return asRustString(TagLib::runtimeVersion().toString());
}

FlacInfo read_flac(rust::Slice<rust::u8 const> path)
{
    auto flac = FlacFile(path);

    FlacInfo info{};
    // Vorbis comments: keys upper-cased and sorted by TagLib, values in file order.
    // The header allows nullptr, though TagLib 2.3 returns an empty comment.
    auto* comment = flac.file.xiphComment();
    if (comment != nullptr) {
        info.fields = asFields(*comment);
    }
    // Picture metadata only, in the order of FlacFile::pictures(), which picture_data() counts in.
    for (auto const* picture : flac.file.pictureList()) {
        info.pictures.push_back(asPicture(*picture, false));
    }
    if (comment != nullptr) {
        for (auto const* picture : comment->pictureList()) {
            info.pictures.push_back(asPicture(*picture, true));
        }
    }
    // STREAMINFO. MD5 of the decoded audio; all zeros if the encoder skipped it.
    auto const* audioProps = flac.file.audioProperties();
    if (audioProps == nullptr) {
        throw std::runtime_error("No audio properties for " + flac.name);
    }
    auto const signature = audioProps->signature();
    if (signature.size() != 16) {
        throw std::runtime_error("Invalid signature for " + flac.name);
    }
    std::copy(signature.begin(), signature.end(), info.audio.md5.begin());
    info.audio.sample_rate = audioProps->sampleRate();
    info.audio.bits = audioProps->bitsPerSample();
    info.audio.channels = audioProps->channels();
    info.audio.duration_ms = audioProps->lengthInMilliseconds();

    return info;
}

void write_flac(rust::Slice<rust::u8 const> path, rust::Slice<FieldChange const> changes)
{
    auto flac = FlacFile(path);

    auto* comment = flac.file.xiphComment(true);
    if (comment == nullptr) {
        throw std::runtime_error("Cannot create comments for " + flac.name);
    }
    applyChanges(*comment, changes);
    flac.save();
}

rust::Vec<rust::u8> picture_data(rust::Slice<rust::u8 const> path, rust::usize index)
{
    auto flac = FlacFile(path);
    return asRustBytes(flac.picture(index).data());
}

rust::Vec<rust::u8> picture_block(rust::Slice<rust::u8 const> path, rust::usize index)
{
    auto flac = FlacFile(path);
    return asRustBytes(flac.picture(index).render());
}

void add_pictures(rust::Slice<rust::u8 const> path, rust::Slice<NewPicture const> pictures)
{
    auto flac = FlacFile(path);

    // Every block parsed before any is added, so a bad one leaves the file untouched.
    std::vector<std::unique_ptr<TagLib::FLAC::Picture>> parsed{};
    for (auto const& picture : pictures) {
        auto const block = TagLib::ByteVector(
            reinterpret_cast<char const*>(picture.block.data()),
            static_cast<unsigned int>(picture.block.size())
        );
        auto next = std::make_unique<TagLib::FLAC::Picture>();
        if (!next->parse(block)) {
            throw std::invalid_argument("Not a FLAC picture block, for " + flac.name);
        }
        parsed.push_back(std::move(next));
    }
    auto* comment = flac.file.xiphComment(true);
    if (comment == nullptr) {
        throw std::runtime_error("Cannot create comments for " + flac.name);
    }
    // The file or the comment takes ownership of each picture it is given.
    for (std::size_t i = 0; i < parsed.size(); ++i) {
        if (pictures[i].in_comment) {
            comment->addPicture(parsed[i].release());
        } else {
            flac.file.addPicture(parsed[i].release());
        }
    }
    flac.save();
}

void remove_pictures(rust::Slice<rust::u8 const> path)
{
    auto flac = FlacFile(path);
    // save() would rewrite the file even with nothing to remove.
    if (flac.pictures().isEmpty()) {
        return;
    }
    flac.file.removePictures();
    if (auto* comment = flac.file.xiphComment(); comment != nullptr) {
        comment->removeAllPictures();
        // TagLib drops COVERART but not the MIME type old rippers stored
        // beside it, which would describe a picture no longer there.
        comment->removeFields("COVERARTMIME");
    }
    flac.save();
}

rust::Vec<Mp4Item> read_mp4(rust::Slice<rust::u8 const> path)
{
    rust::Vec<Mp4Item> res{};

    auto mp4 = Mp4File(path);
    auto* tag = mp4.file.tag();
    for (auto const& [name, item] : tag->itemMap()) {
        auto maybeItem = asMp4Item(name, item);
        if (maybeItem.has_value()) {
            res.push_back(std::move(maybeItem.value()));
        }
    }

    return res;
}

void write_mp4(rust::Slice<rust::u8 const> path, rust::Slice<Mp4Item const> changes)
{
    auto mp4 = Mp4File(path);
    auto* tag = mp4.file.tag();

    // Edits stay in memory until save(), so a throw below leaves the file untouched.
    for (auto const& [key, values] : changes) {
        auto const tlKey = asTagLibString(key);
        checkAtomName(tlKey);
        // TagLib saves a known atom by the type its name implies, not by the item's type: a text
        // item under `trkn` would be saved as 0/0. Hence the typed items below.
        if (values.empty()) {
            tag->removeItem(tlKey);
        } else if (key == "trkn" || key == "disk") {
            if (values.size() > 1) {
                throw std::invalid_argument("\"" + std::string(key) + "\" atom requires one value");
            }
            tag->setItem(tlKey, asIntPair(values[0]));
        } else if (key == "cpil") {
            auto const& value = values[0];
            if (values.size() > 1) {
                throw std::invalid_argument("\"cpil\" atom requires only one value");
            }
            if (value != "0" && value != "1") {
                throw std::invalid_argument("\"cpil\" atom requires only 0 or 1 as a value");
            }
            tag->setItem(tlKey, TagLib::MP4::Item(value == "1"));
        } else {
            auto tlList = TagLib::StringList{};
            for (auto const& value : values) {
                tlList.append(asTagLibString(value));
            }
            tag->setItem(tlKey, tlList);
        }
    }

    mp4.save();
}

rust::Vec<Field> read_opus(rust::Slice<rust::u8 const> path)
{
    auto opus = OpusFile(path);
    return asFields(*opus.file.tag());
}

void write_opus(rust::Slice<rust::u8 const> path, rust::Slice<FieldChange const> changes)
{
    auto opus = OpusFile(path);
    applyChanges(*opus.file.tag(), changes);
    opus.save();
}
} // namespace shim
