//! Pieces of a file read and written by the host itself, as the session's user. A copy made of
//! commands starts a process for each few kilobytes; these move a piece in one call.
use crate::{Disks, RpcError, RpcResult, invalid};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, RecvTimeoutError},
};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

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

/// The most files one call lists.
pub const MAX_LISTED: usize = 2000;
/// How long one listing may take: a folder on a computer that does not answer can hold a question
/// for longer.
const LIST_TIME: Duration = Duration::from_secs(10);
/// The most folders a pattern in the middle of a path may name.
const MAX_FOLDERS: usize = 100_000;
/// A time this much later than the clock is taken as now: the two are not read at one instant.
const CLOCK_SLACK: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    paths: Vec<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    deep: bool,
    #[serde(default = "listed")]
    most: usize,
    #[serde(default)]
    literal: bool,
}
fn listed() -> usize {
    MAX_LISTED
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    path: String,
    folder: bool,
    size: u64,
    made_ms_ago: u64,
    written_ms_ago: u64,
    link: bool,
}

/// What a listing has found so far.
#[derive(Default)]
struct Listed {
    items: Vec<Item>,
    missing: Vec<String>,
    /// An age that cannot be trusted was given.
    untold: bool,
    cut: Option<&'static str>,
}

/// One piece of a PowerShell wildcard pattern, over the units of UTF-16 that PowerShell matches by.
enum Piece {
    One(u16),
    Any,
    Run,
    /// The ranges between `[` and `]`, each as written.
    Of(Vec<(u16, u16)>),
}
/// One part of a path: a name as written, or a pattern for the names in a folder.
enum Part {
    Name(String),
    Pattern(Vec<Piece>),
}
/// A path as asked for: the folder it starts in, and the parts below it.
struct Asked {
    base: PathBuf,
    parts: Vec<Part>,
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The four letters i of Turkish. A session in that language takes `I` and the i without a dot
/// for one letter, and other sessions do not: here all four are one, so that no session finds a
/// name the host does not.
const TURKISH: [u16; 4] = [0x49, 0x69, 0x130, 0x131];

/// The unit as written, small and capital, where each of those is one unit, as .NET compares
/// letters: a character outside the first plane has no other case to it.
fn cases(unit: u16) -> [u16; 3] {
    let one = |letters: &mut dyn Iterator<Item = char>| {
        let first = letters.next()?;
        let code = u16::try_from(first as u32).ok()?;
        letters.next().is_none().then_some(code)
    };
    let Some(letter) = char::from_u32(unit.into()) else {
        return [unit; 3];
    };
    [
        unit,
        one(&mut letter.to_lowercase()).unwrap_or(unit),
        one(&mut letter.to_uppercase()).unwrap_or(unit),
    ]
}
/// The same letter in either case.
fn alike(one: u16, other: u16) -> bool {
    let (ones, others) = (cases(one), cases(other));
    ones.iter().any(|unit| others.contains(unit))
        || (TURKISH.contains(&one) && TURKISH.contains(&other))
}
/// Whether the letter, in either case, is in the range as it is written.
fn within(range: &(u16, u16), unit: u16) -> bool {
    let inside = |unit: &u16| (range.0..=range.1).contains(unit);
    cases(unit).iter().any(inside) || (TURKISH.contains(&unit) && TURKISH.iter().any(inside))
}
/// The units of a name as the disk holds it.
fn units(name: &std::ffi::OsStr) -> Vec<u16> {
    #[cfg(windows)]
    {
        std::os::windows::ffi::OsStrExt::encode_wide(name).collect()
    }
    #[cfg(not(windows))]
    {
        name.to_string_lossy().encode_utf16().collect()
    }
}

/// A part of a path as PowerShell reads it: `*`, `?` and `[a-c]` are patterns, and a backtick
/// before one of those characters takes it as written. A backtick anywhere else is refused:
/// PowerShell keeps it there, or reads it in more than one way.
fn part(text: &str) -> Result<Part, RpcError> {
    let unclosed = || invalid("A [ in a path has no ] after it; write `[ for the character.");
    let kept = || {
        invalid(
            "A backtick in a path is read only before * ? [ or ]; with literal a path is taken \
             as written.",
        )
    };
    let special = |unit: &u16| "*?[]".encode_utf16().any(|each| each == *unit);
    const TICK: u16 = b'`' as u16;
    let text: Vec<u16> = text.encode_utf16().collect();
    let mut pieces = Vec::new();
    let mut units = text.iter().copied();
    // The character a backtick stands before.
    let written =
        |units: &mut dyn Iterator<Item = u16>| units.next().filter(special).ok_or_else(kept);
    while let Some(unit) = units.next() {
        pieces.push(match unit {
            TICK => Piece::One(written(&mut units)?),
            unit if unit == u16::from(b'*') => Piece::Run,
            unit if unit == u16::from(b'?') => Piece::Any,
            unit if unit == u16::from(b'[') => {
                let mut inside = Vec::new();
                loop {
                    let first = match units.next().ok_or_else(unclosed)? {
                        unit if unit == u16::from(b']') => break,
                        TICK => written(&mut units)?,
                        other => other,
                    };
                    let mut ahead = units.clone();
                    let range = ahead.next() == Some(u16::from(b'-'))
                        && ahead.next().is_some_and(|unit| unit != u16::from(b']'));
                    let last = if range {
                        units.next();
                        match units.next().ok_or_else(unclosed)? {
                            TICK => written(&mut units)?,
                            other => other,
                        }
                    } else {
                        first
                    };
                    // PowerShell takes no pattern at all with a range that runs backwards.
                    if first > last {
                        return Err(invalid(
                            "A range between [ and ] runs backwards; PowerShell reads no such \
                             pattern.",
                        ));
                    }
                    inside.push((first, last));
                }
                if inside.is_empty() {
                    return Err(unclosed());
                }
                Piece::Of(inside)
            }
            other => Piece::One(other),
        });
    }
    if pieces.iter().all(|piece| matches!(piece, Piece::One(_))) {
        let name: Vec<u16> = pieces
            .iter()
            .map(|piece| match piece {
                Piece::One(unit) => *unit,
                _ => unreachable!(),
            })
            .collect();
        // The backticks taken away stood before characters of their own, so the rest is text.
        return Ok(Part::Name(String::from_utf16_lossy(&name)));
    }
    Ok(Part::Pattern(pieces))
}

/// Whether the pattern names the whole of `name`, in either case.
fn fits(pattern: &[Piece], name: &[u16]) -> bool {
    let (mut piece, mut unit) = (0, 0);
    // Where to go on from when what follows the last `*` does not fit.
    let mut again: Option<(usize, usize)> = None;
    while unit < name.len() {
        let fit = match pattern.get(piece) {
            Some(Piece::Run) => {
                again = Some((piece, unit));
                piece += 1;
                continue;
            }
            Some(Piece::Any) => true,
            Some(Piece::One(wanted)) => alike(*wanted, name[unit]),
            Some(Piece::Of(inside)) => inside.iter().any(|range| within(range, name[unit])),
            None => false,
        };
        if fit {
            piece += 1;
            unit += 1;
        } else if let Some((run, taken)) = again {
            again = Some((run, taken + 1));
            piece = run + 1;
            unit = taken + 1;
        } else {
            return false;
        }
    }
    pattern[piece..]
        .iter()
        .all(|piece| matches!(piece, Piece::Run))
}

/// The path as asked for. Nothing on a disk is touched to tell: what PowerShell would read in
/// another way than the file system does is refused, not guessed at.
fn asked(path: &str, from: Option<&Path>, literal: bool) -> Result<Asked, RpcError> {
    if path.is_empty() || path.contains('\0') {
        return Err(invalid("A path is empty."));
    }
    let written = Path::new(path);
    let mut base = if written.is_absolute() {
        PathBuf::new()
    } else {
        let anchored = written
            .components()
            .next()
            .is_some_and(|first| matches!(first, Component::Prefix(_) | Component::RootDir));
        match from {
            Some(from) if !anchored => from.to_owned(),
            _ => return Err(invalid("A path must be absolute, or relative to from.")),
        }
    };
    let mut parts = Vec::new();
    for (place, component) in written.components().enumerate() {
        let name = match component {
            Component::Normal(name) => name.to_string_lossy(),
            // PowerShell takes `..` away with the part before it by their letters, whatever names
            // a pattern there would find, and the host looks for those names first.
            Component::ParentDir if !parts.is_empty() => {
                return Err(invalid(
                    "A .. after a part with a wildcard is not read as PowerShell reads it; give \
                     the path without it.",
                ));
            }
            // Before any pattern it is taken away by the letters too, as Windows does: nothing
            // is looked up, and above the root there is nothing.
            Component::ParentDir => {
                if matches!(base.components().next_back(), Some(Component::Normal(_))) {
                    base.pop();
                }
                continue;
            }
            Component::CurDir => continue,
            // The drive and the root.
            other => {
                base.push(other);
                continue;
            }
        };
        if place == 0 && name == "~" {
            return Err(invalid(
                "PowerShell reads ~ as the home folder; give the folder itself.",
            ));
        }
        // On Windows a colon in a name is a stream of a file or a PowerShell drive: no file's name.
        if cfg!(windows) && name.contains(':') {
            return Err(invalid("A path names files on a drive, by its letter."));
        }
        let read = if literal {
            Part::Name(name.into())
        } else {
            part(&name)?
        };
        match read {
            Part::Name(name) if parts.is_empty() => base.push(name),
            // Windows drops the dots and spaces a name ends in, so the name it opens is not the
            // one that was matched against the pattern before it.
            Part::Name(name) if name.ends_with(['.', ' ']) => {
                return Err(invalid(
                    "A name that ends in a dot or a space, after a part with a wildcard, is not \
                     read as PowerShell reads it.",
                ));
            }
            other => parts.push(other),
        }
    }
    // As the system reads it, nothing looked up.
    let base = std::path::absolute(&base).map_err(|_| invalid("A path is not valid."))?;
    local(&base)?;
    Ok(Asked { base, parts })
}

/// Only what is on a drive of this computer is looked at. A path that names another computer would
/// have the host ask that computer, as the session's user, before anyone has seen the path.
fn local(path: &Path) -> Result<(), RpcError> {
    match path.components().next() {
        Some(Component::Prefix(prefix)) if !matches!(prefix.kind(), Prefix::Disk(_)) => {
            Err(invalid(
                "A path names files on a drive, by its letter: the host asks no other computer.",
            ))
        }
        _ => Ok(()),
    }
}

/// Whether an error says that a path names nothing: also one that no file can be named by.
fn absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::InvalidFilename
    )
}

/// Whether it is a folder, or a link to one; a link is not followed to tell.
fn folder(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const DIRECTORY: u32 = 0x10;
        meta.file_attributes() & DIRECTORY != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_dir()
    }
}

/// How long ago, by this computer's clock. None when the system gives no such time, or one later
/// than its clock.
fn ago(time: io::Result<SystemTime>) -> Option<u64> {
    match SystemTime::now().duration_since(time.ok()?) {
        Ok(past) => Some(past.as_millis() as u64),
        Err(ahead) if ahead.duration() <= CLOCK_SLACK => Some(0),
        Err(_) => None,
    }
}

struct Walk {
    deep: bool,
    most: usize,
    disks: Arc<dyn Disks>,
    listed: Arc<Mutex<Listed>>,
    ended: Arc<AtomicBool>,
    /// The paths listed, so that one named twice is told of once.
    seen: HashSet<PathBuf>,
    /// Whether a folder's disk keeps times that tell an age.
    kept: HashMap<PathBuf, bool>,
}
impl Walk {
    fn over(&self) -> bool {
        self.ended.load(Ordering::SeqCst) || lock(&self.listed).cut.is_some()
    }

    /// What is in the folder of what is `wanted`, by name; None when there is no such folder. The
    /// folder is read to its end. When more than `room` are wanted, only so many are given and the
    /// listing is said to be cut: which of them were read is the disk's to choose.
    fn inside(
        &self,
        folder: &Path,
        room: usize,
        wanted: impl Fn(&Path) -> bool,
    ) -> Result<Option<Vec<(PathBuf, Metadata)>>, RpcError> {
        let entries = match fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) if absent(&error) => return Ok(None),
            Err(error) => return Err(failed("Cannot list", folder, error)),
        };
        let mut inside = Vec::new();
        for entry in entries {
            // Stopped, or out of time: the caller says which.
            if self.ended.load(Ordering::SeqCst) {
                break;
            }
            let entry = entry.map_err(|error| failed("Cannot list", folder, error))?;
            let path = entry.path();
            if !wanted(&path) {
                continue;
            }
            if inside.len() >= room {
                lock(&self.listed).cut = Some("count");
                break;
            }
            match entry.metadata() {
                Ok(meta) => inside.push((path, meta)),
                // Gone since it was listed.
                Err(error) if absent(&error) => {}
                Err(error) => return Err(failed("Cannot list", &path, error)),
            }
        }
        inside.sort_by(|one, other| one.0.cmp(&other.0));
        Ok(Some(inside))
    }

    /// The paths the parts name below the base. Ones named by a pattern exist; the others may not.
    fn named(&self, asked: &Asked) -> Result<Vec<PathBuf>, RpcError> {
        let mut found = vec![asked.base.clone()];
        for part in &asked.parts {
            match part {
                Part::Name(name) => found.iter_mut().for_each(|path| path.push(name)),
                Part::Pattern(pattern) => {
                    let mut next: Vec<PathBuf> = Vec::new();
                    for folder in &found {
                        if self.over() {
                            return Ok(Vec::new());
                        }
                        let fitting = |path: &Path| {
                            path.file_name()
                                .is_some_and(|name| fits(pattern, &units(name)))
                        };
                        let room = MAX_FOLDERS - next.len();
                        let inside = self.inside(folder, room, fitting)?.unwrap_or_default();
                        next.extend(inside.into_iter().map(|(path, _)| path));
                    }
                    found = next;
                }
            }
        }
        if self.over() {
            return Ok(Vec::new());
        }
        Ok(found)
    }

    /// Adds one file or folder; false when there is no room for it.
    fn add(&mut self, path: &Path, meta: &Metadata) -> Result<bool, RpcError> {
        // A name that is no text cannot be told as it is, and another must not be told for it.
        let Some(told) = path.to_str() else {
            return Err(RpcError::unsent(
                "file_error",
                &format!("A name in {} is not text.", path.display()),
            ));
        };
        if !self.seen.insert(path.to_owned()) {
            return Ok(true);
        }
        let (made, written) = (ago(meta.created()), ago(meta.modified()));
        let link = meta.file_type().is_symlink();
        let item = Item {
            path: told.to_owned(),
            folder: folder(meta),
            size: if meta.is_file() { meta.len() } else { 0 },
            made_ms_ago: made.unwrap_or(0),
            written_ms_ago: written.unwrap_or(0),
            link,
        };
        let mut listed = lock(&self.listed);
        if listed.items.len() >= self.most {
            listed.cut = Some("count");
            return Ok(false);
        }
        listed.untold |= made.is_none() || written.is_none();
        listed.items.push(item);
        Ok(true)
    }

    /// Lists what one asked path names, and with `deep` all that is beneath a folder it names. A link
    /// is listed and not followed.
    fn list(&mut self, asked: &Asked) -> Result<(), RpcError> {
        let exact = asked.parts.iter().all(|part| matches!(part, Part::Name(_)));
        for path in self.named(asked)? {
            if self.over() {
                return Ok(());
            }
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(error) if absent(&error) => {
                    if exact {
                        lock(&self.listed).missing.push(path.display().to_string());
                    }
                    continue;
                }
                Err(error) => return Err(failed("Cannot list", &path, error)),
            };
            // What is beneath a folder is on its disk: a disk put in a folder is a link.
            let within = path.parent().unwrap_or(&path).to_owned();
            let disks = &self.disks;
            let kept = *self
                .kept
                .entry(within)
                .or_insert_with_key(|within| disks.keeps_times(within));
            lock(&self.listed).untold |= !kept;
            if !self.add(&path, &meta)? {
                return Ok(());
            }
            if !self.deep || !meta.is_dir() {
                continue;
            }
            // The folders still to list; the next is last.
            let mut waiting = vec![path];
            while let Some(folder) = waiting.pop() {
                // What an earlier path listed is passed over, and takes no room.
                let room = self.most - lock(&self.listed).items.len().min(self.most);
                let unseen = |path: &Path| !self.seen.contains(path);
                let inside = self.inside(&folder, room, unseen)?.unwrap_or_default();
                let mut beneath = Vec::new();
                for (path, meta) in inside {
                    if !self.add(&path, &meta)? {
                        return Ok(());
                    }
                    if meta.is_dir() {
                        beneath.push(path);
                    }
                }
                // The folder was not read to its end.
                if self.over() {
                    return Ok(());
                }
                waiting.extend(beneath.into_iter().rev());
            }
        }
        Ok(())
    }
}

/// Lists the files and folders the paths name, PowerShell's wildcards resolved, each with its size
/// and how long ago it was made and last written. `told` says whether those times tell an age.
/// Reads only. A folder that cannot be read fails the call: what it holds is not known.
pub fn list(args: serde_json::Value, disks: Arc<dyn Disks>, stop: &dyn Fn() -> bool) -> RpcResult {
    let args: ListArgs =
        serde_json::from_value(args).map_err(|_| invalid("Invalid list schema."))?;
    if !(1..=MAX_LISTED).contains(&args.most) {
        return Err(invalid("Invalid most."));
    }
    let from = match &args.from {
        Some(from) => {
            let from = absolute(from)?;
            local(&from)?;
            Some(from)
        }
        None => None,
    };
    let asked = args
        .paths
        .iter()
        .map(|path| asked(path, from.as_deref(), args.literal))
        .collect::<Result<Vec<_>, _>>()?;

    // A disk that does not answer can hold a question for long, so the listing has a thread of its
    // own, which is left to end by itself once the time is up or the caller stops.
    let listed = Arc::new(Mutex::new(Listed::default()));
    let ended = Arc::new(AtomicBool::new(false));
    let (told, answer) = mpsc::channel();
    let mut walk = Walk {
        deep: args.deep,
        most: args.most,
        disks,
        listed: listed.clone(),
        ended: ended.clone(),
        seen: HashSet::new(),
        kept: HashMap::new(),
    };
    thread::spawn(move || {
        let done = asked.iter().try_for_each(|asked| walk.list(asked));
        let _ = told.send(done);
    });
    let until = Instant::now() + LIST_TIME;
    let cut = loop {
        if stop() {
            break Some("stopped");
        }
        if Instant::now() >= until {
            break Some("time");
        }
        match answer.recv_timeout(Duration::from_millis(20)) {
            Ok(done) => {
                done?;
                break lock(&listed).cut;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(RpcError::unsent("file_error", "Listing the files failed."));
            }
        }
    };
    ended.store(true, Ordering::SeqCst);
    let listed = lock(&listed);
    Ok(json!({
        "items": listed.items,
        "missing": listed.missing,
        "told": !listed.untold,
        "cut": cut,
    }))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// The host's matcher against PowerShell's own, on patterns and names made of the characters
    /// that mean something to either. A pattern the host refuses is not compared.
    #[test]
    fn a_pattern_the_host_reads_fits_the_names_it_fits_in_powershell() {
        let plain: Vec<char> = "aAbBzZ_^!-. 1\u{e9}\u{1F600}".chars().collect();
        let odd: Vec<char> = "[]*?`".chars().collect();
        // The same pairs on every run.
        let mut state = 7u64;
        let mut next = |below: usize| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize % below
        };
        let mut pairs: Vec<(String, String)> = Vec::new();
        for _ in 0..8000 {
            let mut pattern = String::new();
            for _ in 0..1 + next(4) {
                match next(10) {
                    0..=3 => pattern.push(plain[next(plain.len())]),
                    4 => pattern.push('*'),
                    5 => pattern.push('?'),
                    // A set of letters and ranges, as written between brackets.
                    6..=8 => {
                        pattern.push('[');
                        for _ in 0..1 + next(3) {
                            pattern.push(plain[next(plain.len() - 1)]);
                            if next(5) < 3 {
                                pattern.push('-');
                                pattern.push(plain[next(plain.len() - 1)]);
                            }
                        }
                        pattern.push(']');
                    }
                    _ => pattern.push(odd[next(odd.len())]),
                }
            }
            let name = (0..next(5)).map(|_| match next(12) {
                0 => odd[next(2)],
                _ => plain[next(plain.len())],
            });
            pairs.push((pattern, name.collect()));
        }

        let folder = std::env::temp_dir();
        let asked = folder.join(format!("windows-tools-{}-pairs.txt", std::process::id()));
        let answered = asked.with_extension("out");
        // UTF-16 with its mark, which Windows PowerShell reads as it is.
        let mut text = vec![0xFEFFu16];
        for (pattern, name) in &pairs {
            text.extend(format!("{pattern}\t{name}\r\n").encode_utf16());
        }
        let bytes: Vec<u8> = text.iter().flat_map(|unit| unit.to_le_bytes()).collect();
        fs::write(&asked, bytes).unwrap();
        let script = "$out = New-Object Text.StringBuilder; \
            foreach ($line in [IO.File]::ReadAllLines($env:WT_PAIRS)) { \
            $at = $line.IndexOf([char]9); $p = $line.Substring(0, $at); $n = $line.Substring($at + 1); \
            try { if ((New-Object Management.Automation.WildcardPattern($p, 'IgnoreCase')).IsMatch($n)) \
            { $r = 'T' } else { $r = 'F' } } catch { $r = 'E' }; [void]$out.Append($r) }; \
            [IO.File]::WriteAllText($env:WT_ANSWERS, $out.ToString())";
        let ran = std::process::Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                script,
            ])
            .env("WT_PAIRS", &asked)
            .env("WT_ANSWERS", &answered)
            .output()
            .unwrap();
        assert!(ran.status.success(), "{ran:?}");
        let answers = fs::read_to_string(&answered).unwrap();
        assert_eq!(answers.len(), pairs.len());
        let _ = (fs::remove_file(&asked), fs::remove_file(&answered));

        let (mut compared, mut unlike) = (0, Vec::new());
        for ((pattern, name), theirs) in pairs.iter().zip(answers.chars()) {
            let name_units: Vec<u16> = name.encode_utf16().collect();
            let ours = match part(pattern) {
                Err(_) => continue,
                Ok(Part::Pattern(pieces)) => fits(&pieces, &name_units),
                Ok(Part::Name(written)) => {
                    let written: Vec<u16> = written.encode_utf16().collect();
                    written.len() == name_units.len()
                        && written
                            .iter()
                            .zip(&name_units)
                            .all(|(one, other)| alike(*one, *other))
                }
            };
            compared += 1;
            if theirs != if ours { 'T' } else { 'F' } {
                unlike.push(format!(
                    "{pattern:?} {name:?}: PowerShell {theirs}, the host {ours}"
                ));
            }
        }
        assert!(compared > 4000, "{compared}");
        assert!(
            unlike.is_empty(),
            "{} of {compared}: {:#?}",
            unlike.len(),
            &unlike[..unlike.len().min(40)]
        );
    }
}
