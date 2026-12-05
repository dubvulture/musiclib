#pragma once
#include <rust/cxx.h>

/// @brief C++ side of the bridge in src/lib.rs: signatures must match it exactly.
namespace shim {

// Defined in the generated lib.rs.h, which includes this header.
struct FieldChange;
struct FlacInfo;
struct NewPicture;

/// @brief Version of the TagLib library loaded at run time.
rust::String version();

/// @brief Reads the Vorbis comments, picture metadata and STREAMINFO of a FLAC file.
/// @param path File path as raw bytes.
/// @throws std::runtime_error If the path contains a NUL byte or the file is not a readable FLAC.
FlacInfo read_flac(rust::Slice<rust::u8 const> path);

/// @brief Applies `changes` to the Vorbis comments of a FLAC file; a change with no values removes
/// its key.
/// @param path File path as raw bytes.
/// @throws std::invalid_argument If a key is not a valid Vorbis comment key or a value is empty.
/// @throws std::runtime_error If the path, a key or a value contains a NUL byte, the file is not a
///         readable FLAC, or it cannot be saved.
void write_flac(rust::Slice<rust::u8 const> path, rust::Slice<FieldChange const> changes);

/// @brief Bytes of the `index`-th embedded picture, counted as in FlacInfo::pictures.
/// @param path File path as raw bytes.
/// @throws std::out_of_range If the file has no picture at `index`.
/// @throws std::runtime_error If the path contains a NUL byte or the file is not a readable FLAC.
rust::Vec<rust::u8> picture_data(rust::Slice<rust::u8 const> path, rust::usize index);

/// @brief The `index`-th embedded picture as a FLAC PICTURE block, metadata and bytes, as
/// add_pictures() takes it back.
/// @param path File path as raw bytes.
/// @throws std::out_of_range If the file has no picture at `index`.
/// @throws std::runtime_error If the path contains a NUL byte or the file is not a readable FLAC.
rust::Vec<rust::u8> picture_block(rust::Slice<rust::u8 const> path, rust::usize index);

/// @brief Adds `pictures` to a FLAC file, after those it has.
/// @param path File path as raw bytes.
/// @throws std::invalid_argument If a block is not a FLAC PICTURE block; nothing is added then.
/// @throws std::runtime_error If the path contains a NUL byte, the file is not a readable FLAC, or
///         it cannot be saved.
void add_pictures(rust::Slice<rust::u8 const> path, rust::Slice<NewPicture const> pictures);

/// @brief Removes every embedded picture from a FLAC file, in PICTURE blocks or in the comments.
/// A file without pictures is left untouched.
/// @param path File path as raw bytes.
/// @throws std::runtime_error If the path contains a NUL byte, the file is not a readable FLAC, or
///         it cannot be saved.
void remove_pictures(rust::Slice<rust::u8 const> path);

} // namespace shim
