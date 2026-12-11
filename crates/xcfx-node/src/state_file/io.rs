//! File resolution, transparent gzip and atomic replacement.

use std::{
  fs::{self, File},
  io::{BufRead, BufReader, BufWriter, ErrorKind, Read, Write},
  path::{Path, PathBuf},
};

use flate2::{Compression, bufread::MultiGzDecoder, write::GzEncoder};
use serde::Serialize;

use super::{StateDumpError, StateLoadError};

fn target_path(path: &Path) -> std::io::Result<PathBuf> {
  let path = std::path::absolute(path)?;
  match path.metadata() {
    Ok(metadata) if metadata.is_dir() => Ok(path.join("state.json")),
    Ok(_) => Ok(path),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(path),
    Err(error) => Err(error),
  }
}

pub(super) fn read_file(
  path: &Path,
  load_if_exists: bool,
) -> Result<Option<Vec<u8>>, StateLoadError> {
  let path = target_path(path).map_err(StateLoadError::Io)?;
  let file = match File::open(path) {
    Ok(file) => file,
    Err(error) if load_if_exists && error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(StateLoadError::Io(error)),
  };
  let mut input = BufReader::new(file);
  let gzip = input
    .fill_buf()
    .map_err(StateLoadError::Io)?
    .starts_with(&[0x1f, 0x8b]);
  let mut contents = Vec::new();
  if gzip {
    MultiGzDecoder::new(input)
      .read_to_end(&mut contents)
      .map_err(StateLoadError::Io)?;
  } else {
    input
      .read_to_end(&mut contents)
      .map_err(StateLoadError::Io)?;
  }
  Ok(Some(contents))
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
