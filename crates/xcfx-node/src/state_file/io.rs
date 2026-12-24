//! File resolution, transparent gzip, streaming JSON decode, and atomic replacement.

use std::{
  fs::{self, File},
  io::{BufRead, BufReader, BufWriter, ErrorKind, Seek, SeekFrom, Write},
  path::{Path, PathBuf},
};

use flate2::{Compression, bufread::MultiGzDecoder, write::GzEncoder};
use serde::{Serialize, de::DeserializeOwned};

use super::{
  StateDumpError, StateLoadError,
  schema::{FORMAT_VERSION, FileVersion, StateFile},
};

fn target_path(path: &Path) -> std::io::Result<PathBuf> {
  let path = std::path::absolute(path)?;
  match path.metadata() {
    Ok(metadata) if metadata.is_dir() => Ok(path.join("state.json")),
    Ok(_) => Ok(path),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(path),
    Err(error) => Err(error),
  }
}

fn deserialize_file<T: DeserializeOwned>(file: &File) -> Result<T, serde_json::Error> {
  let mut input = BufReader::new(file);
  let gzip = input
    .fill_buf()
    .map_err(serde_json::Error::io)?
    .starts_with(&[0x1f, 0x8b]);
  if gzip {
    // `serde_json::from_reader` reads one byte at a time; buffer the decompressed stream
    // so `MultiGzDecoder` inflates in chunks instead of per byte.
    serde_json::from_reader(BufReader::new(MultiGzDecoder::new(input)))
  } else {
    serde_json::from_reader(input)
  }
}

/// Streams and deserializes a state file in a single pass on the happy path.
///
/// Falls back to reading only `formatVersion` when deserialization fails so
/// unsupported future versions still report `UnsupportedVersion` cleanly.
pub(super) fn read_state_file(
  path: &Path,
  load_if_exists: bool,
) -> Result<Option<StateFile>, StateLoadError> {
  let target = target_path(path).map_err(StateLoadError::Io)?;
  let mut file = match File::open(&target) {
    Ok(file) => file,
    Err(error) if load_if_exists && error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(StateLoadError::Io(error)),
  };

  match deserialize_file::<StateFile>(&file) {
    Ok(state_file) => {
      if state_file.format_version != FORMAT_VERSION {
        return Err(StateLoadError::UnsupportedVersion(
          state_file.format_version,
        ));
      }
      Ok(Some(state_file))
    }
    Err(error) if error.is_io() => Err(StateLoadError::Io(error.into())),
    Err(decode_error) => {
      if file.seek(SeekFrom::Start(0)).is_ok()
        && let Ok(version) = deserialize_file::<FileVersion>(&file)
        && version.format_version != FORMAT_VERSION
      {
        return Err(StateLoadError::UnsupportedVersion(version.format_version));
      }
      Err(StateLoadError::Decode(decode_error))
    }
  }
}

pub(super) fn write_file(
  path: &Path,
  contents: &impl Serialize,
) -> Result<PathBuf, StateDumpError> {
  let target = target_path(path).map_err(StateDumpError::Io)?;
  let parent = target.parent().ok_or(StateDumpError::EmptyPath)?;
  fs::create_dir_all(parent).map_err(StateDumpError::Io)?;
  let mut temporary = tempfile::Builder::new()
    .prefix(".state-")
    .suffix(".tmp")
    .tempfile_in(parent)
    .map_err(StateDumpError::Io)?;
  {
    let mut output = BufWriter::new(temporary.as_file_mut());
    if target
      .extension()
      .is_some_and(|ext| ext.eq_ignore_ascii_case("gz"))
    {
      let mut encoder = GzEncoder::new(&mut output, Compression::default());
      serde_json::to_writer(&mut encoder, contents).map_err(write_error)?;
      encoder.finish().map_err(StateDumpError::Io)?;
    } else {
      serde_json::to_writer(&mut output, contents).map_err(write_error)?;
    }
    output.flush().map_err(StateDumpError::Io)?;
  }
  temporary.as_file().sync_all().map_err(StateDumpError::Io)?;
  temporary
    .persist(&target)
    .map_err(|error| StateDumpError::Io(error.error))?;
  Ok(target)
}

fn write_error(error: serde_json::Error) -> StateDumpError {
  if error.is_io() {
    StateDumpError::Io(error.into())
  } else {
    StateDumpError::Encode(error)
  }
}
