//! Pieces of a file read and written by the host itself, as the session's user. A copy made of
//! commands starts a process for each few kilobytes; these move a piece in one call.
use crate::{RpcError, RpcResult, invalid};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::json;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The most bytes one call reads or writes. As base64 in JSON a piece stays under the 1 MiB a
/// request may be.
pub const MAX_PIECE: u64 = 512 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    offset: u64,
    #[serde(default = "piece")]
    length: u64,
}
fn piece() -> u64 {
    MAX_PIECE
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    data: String,
    #[serde(default)]
    append: bool,
}

/// A path is taken as written, so it names the whole of it: the host's own working directory
/// means nothing to a caller.
fn absolute(path: &str) -> Result<PathBuf, RpcError> {
    let path = Path::new(path);
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err(invalid("The path must be absolute."));
    }
    Ok(path.to_owned())
}

fn failed(what: &str, path: &Path, error: std::io::Error) -> RpcError {
    RpcError::unsent("file_error", &format!("{what} {}: {error}", path.display()))
}

/// Reads up to `length` bytes of the file from `offset`: the bytes as base64, how many, and the
/// file's whole size, so a caller knows when it has them all. Past the end it reads none.
pub fn read(args: serde_json::Value) -> RpcResult {
    let args: ReadArgs =
        serde_json::from_value(args).map_err(|_| invalid("Invalid read schema."))?;
    if !(1..=MAX_PIECE).contains(&args.length) {
        return Err(invalid("Invalid length."));
    }
    let path = absolute(&args.path)?;
    let open = |error| failed("Cannot read", &path, error);
    let mut file = File::open(&path).map_err(open)?;
    let meta = file.metadata().map_err(open)?;
    if !meta.is_file() {
        return Err(RpcError::unsent(
            "file_error",
            &format!("{} is not a file.", path.display()),
        ));
    }
    file.seek(SeekFrom::Start(args.offset)).map_err(open)?;
    let mut data = Vec::new();
    file.take(args.length)
        .read_to_end(&mut data)
        .map_err(open)?;
    Ok(json!({
        "size": meta.len(),
        "offset": args.offset,
        "bytes": data.len(),
        "data": STANDARD.encode(&data),
    }))
}

/// Writes the bytes as a new file, replacing one that is there and making the folders that are
/// missing, or with `append` adds them to the end of the file that is there. Returns the file's
/// size afterwards. A piece that failed part way may have been written in part: the size tells.
pub fn write(args: serde_json::Value) -> RpcResult {
    let args: WriteArgs =
        serde_json::from_value(args).map_err(|_| invalid("Invalid write schema."))?;
    let data = STANDARD
        .decode(args.data.as_bytes())
        .map_err(|_| invalid("The data is not base64."))?;
    if data.len() as u64 > MAX_PIECE {
        return Err(invalid("The data is more than one call writes."));
    }
    let path = absolute(&args.path)?;
    let unsent = |error| failed("Cannot write", &path, error);
    let mut options = OpenOptions::new();
    if args.append {
        options.append(true);
    } else {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder).map_err(unsent)?;
        }
        options.write(true).create(true).truncate(true);
    }
    let mut file = options.open(&path).map_err(unsent)?;
    let written = |error| RpcError {
        delivery: "unknown".into(),
        ..failed("Cannot write", &path, error)
    };
    file.write_all(&data).map_err(written)?;
    file.flush().map_err(written)?;
    let size = file.metadata().map_err(written)?.len();
    Ok(json!({"size": size, "bytes": data.len()}))
}
