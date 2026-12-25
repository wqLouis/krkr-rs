//! The streams a save and a load read and write.
//!
//! A save member writes a file and a load member reads one. The file is
//! reached through **one seam**: a host installs a [`StreamHost`], which
//! answers an open stream for a name and a mode. The object model asks for one
//! of the four streams it needs — a text or a binary one, for reading or for
//! writing — and never opens anything itself. The hosts below are the seam's
//! implementations.
//!
//! # Why a factory and not an open file
//!
//! The name and the mode are script values. The mode selects the container a
//! save writes (the cipher digit, the compression flag, the `oN` offset) and
//! the name is resolved by the storage the host owns — an archive member, a
//! media-prefixed name, a relative path under the game's data directory. Both
//! decisions belong to the host, so the object model hands the two texts over
//! unchanged and the host answers an open stream, positioned however the mode
//! says.
//!
//! The four streams are the four the members actually use:
//!
//! | member | stream |
//! |---|---|
//! | `Array.save` | text write |
//! | `Array.load` | text read |
//! | `Array.saveStruct` | text write, or binary write for a mode holding `b` |
//! | `Array.loadStruct` | binary read |
//!
//! # The installation
//!
//! The host is installed once, by the composition root, and the members find
//! it there. It is the one piece of process state this runtime keeps, and it is
//! the seam itself: a member call carries no host argument, and a script
//! reaches a member through a dispatch that has no room for one. Installing a
//! host answers the one it replaced, so a caller that installs a host for one
//! check can put the previous one back.
//!
//! A member that needs a stream and finds no host installed refuses with
//! [`StreamError::NotInstalled`] rather than writing nowhere: a missing host is
//! a defect of the composition root, not an answer a script can read.
//!
//! [`MemoryStreams`] is an in-memory host: every stream it opens reads and
//! writes a table this process owns, so a check drives the members without a
//! file and reads back exactly what they wrote.
//!
//! [`FileStreams`] is the host a composition root installs when it has a file
//! system but no storage namespace: it owns the save formats and asks a
//! [`StreamStore`] for the bytes and paths. The compatibility binding supplies
//! a store over the attached storage, and a bare engine supplies one over the
//! local file system.

use std::collections::BTreeMap;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use super::string::TjsString;

/// A text stream a load reads in one piece.
pub trait TextReadStream {
    /// Reads the whole stream.
    ///
    /// # Errors
    ///
    /// [`StreamError::Read`] when the text cannot be read.
    fn read_all(&mut self) -> Result<TjsString, StreamError>;
}

/// A text stream a save appends to.
pub trait TextWriteStream {
    /// Appends `text`.
    ///
    /// # Errors
    ///
    /// [`StreamError::Write`] when the text cannot be written.
    fn write(&mut self, text: &TjsString) -> Result<(), StreamError>;
}

/// A binary stream a structured save writes.
pub trait BinaryWriteStream {
    /// Appends `bytes`.
    ///
    /// # Errors
    ///
    /// [`StreamError::Write`] when the bytes cannot be written.
    fn write(&mut self, bytes: &[u8]) -> Result<(), StreamError>;
}

/// A binary stream a structured load reads.
pub trait BinaryReadStream {
    /// The size of the whole stream, from its first byte.
    ///
    /// # Errors
    ///
    /// [`StreamError::Seek`] when the size cannot be read.
    fn size(&self) -> Result<u64, StreamError>;

    /// The position the next read takes its byte from.
    ///
    /// # Errors
    ///
    /// [`StreamError::Seek`] when the position cannot be read.
    fn position(&self) -> Result<u64, StreamError>;

    /// Reads into `bytes`, answering how many bytes were read.
    ///
    /// A shorter answer is not an error: the callers that need a whole buffer
    /// compare the count themselves.
    ///
    /// # Errors
    ///
    /// [`StreamError::Read`] when the stream cannot be read.
    fn read(&mut self, bytes: &mut [u8]) -> Result<usize, StreamError>;
}

/// The stream factories a host supplies.
///
/// One method per stream kind, and each takes the name and the mode the script
/// gave, unchanged: what the mode selects and what the name names is the
/// host's business.
pub trait StreamHost {
    /// Opens a text stream for reading.
    ///
    /// # Errors
    ///
    /// [`StreamError::CannotOpen`] when the host cannot place the name.
    fn open_text_read(
        &self,
        name: &TjsString,
        mode: &TjsString,
    ) -> Result<Box<dyn TextReadStream>, StreamError>;

    /// Opens a text stream for writing.
    ///
    /// # Errors
    ///
    /// [`StreamError::CannotOpen`] when the host cannot create the name.
    fn open_text_write(
        &self,
        name: &TjsString,
        mode: &TjsString,
    ) -> Result<Box<dyn TextWriteStream>, StreamError>;

    /// Opens a binary stream for reading.
    ///
    /// # Errors
    ///
    /// [`StreamError::CannotOpen`] when the host cannot place the name.
    fn open_binary_read(
        &self,
        name: &TjsString,
        mode: &TjsString,
    ) -> Result<Box<dyn BinaryReadStream>, StreamError>;

    /// Opens a binary stream for writing.
    ///
    /// # Errors
    ///
    /// [`StreamError::CannotOpen`] when the host cannot create the name.
    fn open_binary_write(
        &self,
        name: &TjsString,
        mode: &TjsString,
    ) -> Result<Box<dyn BinaryWriteStream>, StreamError>;
}

/// The failure of a stream.
///
/// The messages are the ones a script reads when a save or a load fails, so
/// the text of each one is the engine's and not a summary of it.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum StreamError {
    /// The host cannot open the name.
    #[error("Cannot open storage {name}")]
    CannotOpen {
        /// The name the member asked for.
        name: TjsString,
    },

    /// A write named a member inside an archive.
    #[error("Cannot write to archive")]
    CannotWriteToArchive,

    /// The storage reported a failure; the message is its own.
    #[error("{0}")]
    Storage(String),

    /// A read did not answer the bytes it was asked for.
    #[error("Read error")]
    Read,

    /// A write did not take the bytes it was given.
    #[error("Write error")]
    Write,

    /// A stream cannot be positioned.
    #[error("Seek error")]
    Seek,

    /// The mode string names a value the stream does not support.
    #[error("{0} is unsupported mode string")]
    UnsupportedModeString(String),

    /// No host is installed.
    #[error("the stream host is not installed")]
    NotInstalled,

    /// A text payload has no byte-order mark or container, and no charset
    /// decoder is installed.
    #[error("no text decoder is installed for a BOM-less text stream")]
    NoTextDecoder,
}

/// An installed stream host.
pub type SharedHost = Arc<dyn StreamHost + Send + Sync>;

/// The host the members reach, once a composition root installs one.
static HOST: Mutex<Option<SharedHost>> = Mutex::new(None);

/// The lock on the installed host.
///
/// A panic while the host was held leaves the host itself intact — it is a
/// table of factories — so the value is taken back rather than the call
/// failing.
fn slot() -> MutexGuard<'static, Option<SharedHost>> {
    match HOST.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Installs `host` and answers the one it replaced.
pub fn install(host: SharedHost) -> Option<SharedHost> {
    slot().replace(host)
}

/// Removes the installed host and answers it.
pub fn uninstall() -> Option<SharedHost> {
    slot().take()
}

/// The installed host, when there is one.
pub fn host() -> Option<SharedHost> {
    slot().clone()
}

/// The installed host, or the refusal a member answers when there is none.
///
/// # Errors
///
/// [`StreamError::NotInstalled`] when no host is installed.
pub fn installed() -> Result<SharedHost, StreamError> {
    host().ok_or(StreamError::NotInstalled)
}

/// The one entry the object model needs: a host, or the typed refusal.
///
/// # Errors
///
/// [`StreamError::NotInstalled`] when no host is installed.
pub fn open_text_read(
    name: &TjsString,
    mode: &TjsString,
) -> Result<Box<dyn TextReadStream>, StreamError> {
    installed()?.open_text_read(name, mode)
}

/// [`StreamHost::open_text_write`] on the installed host.
///
/// # Errors
///
/// [`StreamError::NotInstalled`] when no host is installed, and the host's own
/// refusal otherwise.
pub fn open_text_write(
    name: &TjsString,
    mode: &TjsString,
) -> Result<Box<dyn TextWriteStream>, StreamError> {
    installed()?.open_text_write(name, mode)
}

/// [`StreamHost::open_binary_read`] on the installed host.
///
/// # Errors
///
/// [`StreamError::NotInstalled`] when no host is installed, and the host's own
/// refusal otherwise.
pub fn open_binary_read(
    name: &TjsString,
    mode: &TjsString,
) -> Result<Box<dyn BinaryReadStream>, StreamError> {
    installed()?.open_binary_read(name, mode)
}

/// [`StreamHost::open_binary_write`] on the installed host.
///
/// # Errors
///
/// [`StreamError::NotInstalled`] when no host is installed, and the host's own
/// refusal otherwise.
pub fn open_binary_write(
    name: &TjsString,
    mode: &TjsString,
) -> Result<Box<dyn BinaryWriteStream>, StreamError> {
    installed()?.open_binary_write(name, mode)
}

/// A file a host writes for a text or a binary save.
pub trait StreamFile: Send {
    /// Writes `bytes` at `position`, answering how many were written.
    ///
    /// # Errors
    ///
    /// [`StreamError::Write`] when the bytes cannot be written.
    fn write_at(&mut self, position: u64, bytes: &[u8]) -> Result<usize, StreamError>;

    /// Appends `bytes` at the current end of the file.
    ///
    /// # Errors
    ///
    /// [`StreamError::Write`] when the bytes cannot be written.
    fn append(&mut self, bytes: &[u8]) -> Result<usize, StreamError>;

    /// The size of the whole file, in bytes.
    ///
    /// # Errors
    ///
    /// [`StreamError::Seek`] when the size cannot be read.
    fn size(&self) -> Result<u64, StreamError>;
}

/// Where a [`FileStreams`] host finds the bytes and paths a stream names.
///
/// The host owns the member protocol and the save formats; the store owns the
/// placement and charset decisions that belong to the composition root.
pub trait StreamStore: Send + Sync {
    /// Reads the whole entry `name` resolves to.
    ///
    /// # Errors
    ///
    /// [`StreamError::CannotOpen`] when the name cannot be placed.
    fn read(&self, name: &TjsString) -> Result<Vec<u8>, StreamError>;

    /// Resolves the local path a write names.
    ///
    /// # Errors
    ///
    /// [`StreamError::CannotOpen`] when the name names no writable local path.
    fn write_path(&self, name: &TjsString) -> Result<PathBuf, StreamError>;

    /// Creates the missing parent folders of `path`.
    ///
    /// # Errors
    ///
    /// [`StreamError::CannotOpen`] when a folder cannot be created.
    fn create_parents(&self, path: &Path, name: &TjsString) -> Result<(), StreamError>;

    /// Opens `path` for writing.
    ///
    /// `offset` is the byte the stream starts at; `append` selects the mode
    /// that writes at the current end of the file.
    ///
    /// # Errors
    ///
    /// [`StreamError::Write`] when the target cannot be created or opened.
    fn open_write(
        &self,
        path: &Path,
        offset: u64,
        append: bool,
    ) -> Result<Box<dyn StreamFile>, StreamError>;

    /// Decodes a whole text entry, container and byte-order mark included.
    ///
    /// # Errors
    ///
    /// [`StreamError::Read`] when the payload cannot be decoded, and
    /// [`StreamError::NoTextDecoder`] when a BOM-less payload has no decoder.
    fn decode_text(&self, bytes: &[u8]) -> Result<TjsString, StreamError>;
}

/// A host over a [`StreamStore`].
///
/// The host owns the four stream kinds and the save formats — the `FE FE`
/// container, its zlib payload, the byte-order mark, the `oN` offset and the
/// write access a mode selects. A store that reads mounted archives and one
/// that reads the local file system therefore share exactly one format.
pub struct FileStreams {
    /// Where the bytes and paths come from.
    store: Arc<dyn StreamStore>,
}

impl FileStreams {
    /// A host over the process file system, resolving relative names under
    /// `data_dir`.
    ///
    /// An empty `data_dir` keeps a relative name relative to the process
    /// working directory.
    pub fn local(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            store: Arc::new(LocalStore {
                data_dir: data_dir.into(),
            }),
        }
    }

    /// A host over `store`.
    pub fn with_store(store: Arc<dyn StreamStore>) -> Self {
        Self { store }
    }
}

impl StreamHost for FileStreams {
    fn open_text_read(
        &self,
        name: &TjsString,
        mode: &TjsString,
    ) -> Result<Box<dyn TextReadStream>, StreamError> {
        let mode_text = tjs_text(mode).map_err(|_| StreamError::Read)?;
        let raw = self.store.read(name)?;
        let offset = mode_offset(&mode_text).map_err(|_| StreamError::Seek)?;
        let raw = offset_bytes(raw, offset)?;
        let text = self.store.decode_text(&raw)?;
        Ok(Box::new(FileTextRead { text }))
    }

    fn open_text_write(
        &self,
        name: &TjsString,
        mode: &TjsString,
    ) -> Result<Box<dyn TextWriteStream>, StreamError> {
        let mode_text = tjs_text(mode).map_err(|_| StreamError::Write)?;
        let path = self.store.write_path(name)?;
        let format = text_write_format(&mode_text)
            .map_err(|_| StreamError::UnsupportedModeString("unsupported cipher mode".into()))?;
        let offset = mode_offset(&mode_text).map_err(|_| StreamError::Write)?;
        self.store.create_parents(&path, name)?;
        let file = self
            .store
            .open_write(&path, offset, false)
            .map_err(|_| StreamError::CannotOpen { name: name.clone() })?;
        FileTextWrite::open(file, offset, format)
    }

    fn open_binary_read(
        &self,
        name: &TjsString,
        mode: &TjsString,
    ) -> Result<Box<dyn BinaryReadStream>, StreamError> {
        let mode_text = tjs_text(mode).map_err(|_| StreamError::Read)?;
        let raw = self.store.read(name)?;
        let offset = mode_offset(&mode_text).map_err(|_| StreamError::Seek)?;
        let position = usize::try_from(offset).map_err(|_| StreamError::Seek)?;
        if position > raw.len() {
            return Err(StreamError::Seek);
        }
        Ok(Box::new(FileBinaryRead {
            bytes: raw,
            position,
        }))
    }

    fn open_binary_write(
        &self,
        name: &TjsString,
        mode: &TjsString,
    ) -> Result<Box<dyn BinaryWriteStream>, StreamError> {
        let mode_text = tjs_text(mode).map_err(|_| StreamError::Write)?;
        let path = self.store.write_path(name)?;
        let offset = mode_offset(&mode_text).map_err(|_| StreamError::Write)?;
        let append = mode_text.contains('a');
        self.store.create_parents(&path, name)?;
        let file = self
            .store
            .open_write(&path, offset, append)
            .map_err(|_| StreamError::CannotOpen { name: name.clone() })?;
        let position = if append { file.size()? } else { offset };
        Ok(Box::new(FileBinaryWrite {
            file,
            position,
            append,
        }))
    }
}

/// The outcome of reading a mode number.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ModeNumber {
    /// The key is absent.
    Absent,
    /// The key is present but no digit follows it.
    NoNumber,
    /// The key is followed by a digit; the value is the parsed number.
    Value(u64),
}

/// Finds `key` and, when it is directly followed by up to `max_digits`
/// decimal digits, parses them.
fn parse_mode_number(mode: &str, key: char, max_digits: usize) -> Option<ModeNumber> {
    let Some(position) = mode.find(key) else {
        return Some(ModeNumber::Absent);
    };
    let rest = &mode[position + key.len_utf8()..];
    let mut value = 0u64;
    let mut digits = 0usize;
    for character in rest.chars() {
        if digits >= max_digits || !character.is_ascii_digit() {
            break;
        }
        value = value
            .checked_mul(10)?
            .checked_add(u64::from(character as u8 - b'0'))?;
        digits += 1;
    }
    if digits == 0 {
        Some(ModeNumber::NoNumber)
    } else {
        Some(ModeNumber::Value(value))
    }
}

/// The byte offset a mode's `oN` selects.
fn mode_offset(mode: &str) -> Result<u64, ()> {
    match parse_mode_number(mode, 'o', 255).ok_or(())? {
        ModeNumber::Value(value) => Ok(value),
        ModeNumber::Absent | ModeNumber::NoNumber => Ok(0),
    }
}

/// The output form a text write mode selects.
#[derive(Clone, Copy, Debug)]
struct TextWriteFormat {
    /// The `c` cipher mode: -1 (plain), 1 (simple cipher) or 2 (zlib).
    crypt_mode: i32,
    /// The zlib level a `z` number selects.
    compression_level: u32,
}

/// Decides the output form of a text write stream from its mode string.
fn text_write_format(mode: &str) -> Result<TextWriteFormat, ()> {
    let mut crypt_mode = -1i32;
    match parse_mode_number(mode, 'c', 1).ok_or(())? {
        ModeNumber::Absent => {}
        ModeNumber::NoNumber => crypt_mode = 1,
        ModeNumber::Value(value) => {
            crypt_mode = i32::try_from(value).map_err(|_| ())?;
        }
    }
    let mut compression_level = 6u32;
    match parse_mode_number(mode, 'z', 1).ok_or(())? {
        ModeNumber::Absent => {}
        ModeNumber::NoNumber => crypt_mode = 2,
        ModeNumber::Value(value) => {
            compression_level = u32::try_from(value).map_err(|_| ())?;
            if compression_level > 9 {
                return Err(());
            }
        }
    }
    if crypt_mode != -1 && crypt_mode != 1 && crypt_mode != 2 {
        return Err(());
    }
    Ok(TextWriteFormat {
        crypt_mode,
        compression_level,
    })
}

/// Drops the first `offset` bytes, refusing an offset past the end.
fn offset_bytes(bytes: Vec<u8>, offset: u64) -> Result<Vec<u8>, StreamError> {
    let start = usize::try_from(offset).map_err(|_| StreamError::Seek)?;
    if start > bytes.len() {
        return Err(StreamError::Seek);
    }
    Ok(bytes[start..].to_vec())
}

/// A text load reading the whole entry.
struct FileTextRead {
    /// The decoded text.
    text: TjsString,
}

impl TextReadStream for FileTextRead {
    fn read_all(&mut self) -> Result<TjsString, StreamError> {
        Ok(self.text.clone())
    }
}

/// A text save writing the target the mode selects.
struct FileTextWrite {
    /// The opened file.
    file: Box<dyn StreamFile>,
    /// The first byte the save owns.
    offset: u64,
    /// Where the next plain or cipher write lands.
    position: u64,
    /// The `c` cipher mode: -1 (plain), 1 (simple cipher) or 2 (zlib).
    crypt_mode: i32,
    /// The zlib level a `z` number selected.
    compression_level: u32,
    /// The text written so far, for the zlib payload the next write emits.
    units: Vec<u16>,
}

impl FileTextWrite {
    /// Writes the header the mode selects and opens the stream.
    fn open(
        file: Box<dyn StreamFile>,
        offset: u64,
        format: TextWriteFormat,
    ) -> Result<Box<dyn TextWriteStream>, StreamError> {
        let mut stream = Self {
            file,
            offset,
            position: offset,
            crypt_mode: format.crypt_mode,
            compression_level: format.compression_level,
            units: Vec::new(),
        };
        match stream.crypt_mode {
            2 => stream.flush_zlib()?,
            1 => {
                stream.write_raw(&[0xFE, 0xFE, 0x01, 0xFF, 0xFE])?;
            }
            _ => {
                stream.write_raw(&[0xFF, 0xFE])?;
            }
        }
        Ok(Box::new(stream))
    }

    /// Writes bytes at the current position and moves it.
    fn write_raw(&mut self, bytes: &[u8]) -> Result<(), StreamError> {
        let written = self.file.write_at(self.position, bytes)?;
        if written != bytes.len() {
            return Err(StreamError::Write);
        }
        self.position = self
            .position
            .checked_add(u64::try_from(bytes.len()).map_err(|_| StreamError::Write)?)
            .ok_or(StreamError::Write)?;
        Ok(())
    }

    /// Emits the whole zlib container for the text written so far.
    fn flush_zlib(&mut self) -> Result<(), StreamError> {
        let mut raw = Vec::with_capacity(self.units.len().saturating_mul(2));
        for unit in &self.units {
            raw.extend_from_slice(&unit.to_le_bytes());
        }
        let mut encoder = flate2::write::ZlibEncoder::new(
            Vec::new(),
            flate2::Compression::new(self.compression_level),
        );
        encoder.write_all(&raw).map_err(|_| StreamError::Write)?;
        let compressed = encoder.finish().map_err(|_| StreamError::Write)?;
        let mut header = vec![0xFE, 0xFE, 0x02, 0xFF, 0xFE];
        header.extend_from_slice(
            &u64::try_from(compressed.len())
                .map_err(|_| StreamError::Write)?
                .to_le_bytes(),
        );
        header.extend_from_slice(
            &u64::try_from(raw.len())
                .map_err(|_| StreamError::Write)?
                .to_le_bytes(),
        );
        self.position = self.offset;
        self.write_raw(&header)?;
        self.write_raw(&compressed)
    }
}

impl TextWriteStream for FileTextWrite {
    fn write(&mut self, text: &TjsString) -> Result<(), StreamError> {
        if self.crypt_mode == 2 {
            self.units.extend_from_slice(text.as_utf16());
            return self.flush_zlib();
        }
        let mut bytes = Vec::with_capacity(text.len().saturating_mul(2));
        for &unit in text.as_utf16() {
            let unit = if self.crypt_mode == 1 {
                ((unit >> 1) & 0x5555) | ((unit << 1) & 0xAAAA)
            } else {
                unit
            };
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        self.write_raw(&bytes)
    }
}

/// A binary load over the entry's bytes.
struct FileBinaryRead {
    /// The whole entry.
    bytes: Vec<u8>,
    /// The position the next read takes its byte from.
    position: usize,
}

impl BinaryReadStream for FileBinaryRead {
    fn size(&self) -> Result<u64, StreamError> {
        u64::try_from(self.bytes.len()).map_err(|_| StreamError::Seek)
    }

    fn position(&self) -> Result<u64, StreamError> {
        u64::try_from(self.position).map_err(|_| StreamError::Seek)
    }

    fn read(&mut self, bytes: &mut [u8]) -> Result<usize, StreamError> {
        let remaining = self.bytes.len().saturating_sub(self.position);
        let count = remaining.min(bytes.len());
        let end = self.position + count;
        bytes[..count].copy_from_slice(&self.bytes[self.position..end]);
        self.position = end;
        Ok(count)
    }
}

/// A binary save writing the target the mode selects.
struct FileBinaryWrite {
    /// The opened file.
    file: Box<dyn StreamFile>,
    /// Where the next write lands.
    position: u64,
    /// Whether the stream was opened in append mode.
    append: bool,
}

impl BinaryWriteStream for FileBinaryWrite {
    fn write(&mut self, bytes: &[u8]) -> Result<(), StreamError> {
        if self.append {
            let written = self.file.append(bytes)?;
            if written != bytes.len() {
                return Err(StreamError::Write);
            }
            return Ok(());
        }
        let written = self.file.write_at(self.position, bytes)?;
        if written != bytes.len() {
            return Err(StreamError::Write);
        }
        self.position = self
            .position
            .checked_add(u64::try_from(bytes.len()).map_err(|_| StreamError::Write)?)
            .ok_or(StreamError::Write)?;
        Ok(())
    }
}

/// The file system a [`FileStreams::local`] host reads and writes.
struct LocalStore {
    /// The directory a relative name resolves under.
    data_dir: PathBuf,
}

impl LocalStore {
    /// Resolves a local name against the data directory.
    fn resolve(&self, clean: &str) -> PathBuf {
        let path = Path::new(clean);
        if is_drive_path(clean) || path.is_absolute() || self.data_dir.as_os_str().is_empty() {
            return path.to_path_buf();
        }
        self.data_dir.join(path)
    }

    /// The path a write names.
    fn write_path(&self, name: &TjsString) -> Result<PathBuf, StreamError> {
        let text = tjs_text(name).map_err(|_| StreamError::CannotOpen { name: name.clone() })?;
        if has_foreign_media_prefix(&text) {
            return Err(StreamError::CannotOpen { name: name.clone() });
        }
        if text.contains('>') {
            return Err(StreamError::CannotWriteToArchive);
        }
        let clean = strip_file_media(&text);
        if clean.is_empty() {
            return Err(StreamError::CannotOpen { name: name.clone() });
        }
        Ok(self.resolve(clean))
    }
}

impl StreamStore for LocalStore {
    fn read(&self, name: &TjsString) -> Result<Vec<u8>, StreamError> {
        let text = tjs_text(name).map_err(|_| StreamError::CannotOpen { name: name.clone() })?;
        let clean = strip_file_media(&text);
        if clean.contains('>') {
            return Err(StreamError::CannotOpen { name: name.clone() });
        }
        let path = self.resolve(clean);
        std::fs::read(path).map_err(|_| StreamError::CannotOpen { name: name.clone() })
    }

    fn write_path(&self, name: &TjsString) -> Result<PathBuf, StreamError> {
        LocalStore::write_path(self, name)
    }

    fn create_parents(&self, path: &Path, name: &TjsString) -> Result<(), StreamError> {
        let Some(parent) = path.parent() else {
            return Ok(());
        };
        if parent.as_os_str().is_empty() {
            return Ok(());
        }
        std::fs::create_dir_all(parent).map_err(|_| StreamError::CannotOpen { name: name.clone() })
    }

    fn open_write(
        &self,
        path: &Path,
        offset: u64,
        append: bool,
    ) -> Result<Box<dyn StreamFile>, StreamError> {
        let mut options = std::fs::OpenOptions::new();
        if append {
            options.append(true).create(true);
        } else if offset != 0 {
            options.read(true).write(true).create(true);
        } else {
            options.write(true).create(true).truncate(true);
        }
        let file = options.open(path).map_err(|_| StreamError::Write)?;
        Ok(Box::new(LocalFile { file }))
    }

    fn decode_text(&self, bytes: &[u8]) -> Result<TjsString, StreamError> {
        Ok(TjsString::from(local_text(bytes)?.as_slice()))
    }
}

/// A file opened by [`LocalStore`].
struct LocalFile {
    /// The process file handle.
    file: std::fs::File,
}

impl StreamFile for LocalFile {
    fn write_at(&mut self, position: u64, bytes: &[u8]) -> Result<usize, StreamError> {
        self.file
            .seek(SeekFrom::Start(position))
            .map_err(|_| StreamError::Write)?;
        self.file.write_all(bytes).map_err(|_| StreamError::Write)?;
        Ok(bytes.len())
    }

    fn append(&mut self, bytes: &[u8]) -> Result<usize, StreamError> {
        self.file.write_all(bytes).map_err(|_| StreamError::Write)?;
        Ok(bytes.len())
    }

    fn size(&self) -> Result<u64, StreamError> {
        self.file
            .metadata()
            .map(|metadata| metadata.len())
            .map_err(|_| StreamError::Seek)
    }
}

/// The text a local payload holds, container and byte-order mark included.
///
/// A BOM-less payload has no detector here: the composition root supplies the
/// charset decoder, so a host without one refuses instead of guessing.
fn local_text(raw: &[u8]) -> Result<Vec<u16>, StreamError> {
    if raw.len() >= 3 && raw[0] == 0xFE && raw[1] == 0xFE {
        let mode = raw[2];
        if mode != 0 && mode != 1 && mode != 2 {
            return Err(StreamError::Read);
        }
        if raw.len() < 5 || raw[3] != 0xFF || raw[4] != 0xFE {
            return Err(StreamError::Read);
        }
        if mode == 0 || mode == 1 {
            let mut units = Vec::with_capacity((raw.len() - 5) / 2);
            let mut index = 5;
            while index + 1 < raw.len() {
                let mut unit = u16::from_le_bytes([raw[index], raw[index + 1]]);
                if mode == 0 {
                    if unit >= 0x20 {
                        unit ^= ((unit & 0xFE) << 8) ^ 1;
                    }
                } else {
                    unit = ((unit >> 1) & 0x5555) | ((unit << 1) & 0xAAAA);
                }
                units.push(unit);
                index += 2;
            }
            return Ok(units);
        }
        if raw.len() < 21 {
            return Err(StreamError::Read);
        }
        let compressed = u64::from_le_bytes([
            raw[5], raw[6], raw[7], raw[8], raw[9], raw[10], raw[11], raw[12],
        ]);
        let uncompressed = u64::from_le_bytes([
            raw[13], raw[14], raw[15], raw[16], raw[17], raw[18], raw[19], raw[20],
        ]);
        let compressed = usize::try_from(compressed).map_err(|_| StreamError::Read)?;
        if compressed > raw.len() - 21 {
            return Err(StreamError::Read);
        }
        let expected = usize::try_from(uncompressed).map_err(|_| StreamError::Read)?;
        let mut payload = Vec::new();
        flate2::read::ZlibDecoder::new(&raw[21..21 + compressed])
            .read_to_end(&mut payload)
            .map_err(|_| StreamError::Read)?;
        if payload.len() != expected {
            return Err(StreamError::Read);
        }
        let count = expected / 2;
        let mut units = Vec::with_capacity(count);
        for chunk in payload[..count * 2].as_chunks::<2>().0 {
            units.push(u16::from_le_bytes(*chunk));
        }
        return Ok(units);
    }
    if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE, 0x00, 0x00]) {
        return Ok(utf32_units(rest, false));
    }
    if let Some(rest) = raw.strip_prefix(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Ok(utf32_units(rest, true));
    }
    if let Some(rest) = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return Ok(utf8_units(rest));
    }
    if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE]) {
        return Ok(rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect());
    }
    if let Some(rest) = raw.strip_prefix(&[0xFE, 0xFF]) {
        return Ok(rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_be_bytes(*chunk))
            .collect());
    }
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    Err(StreamError::NoTextDecoder)
}

/// The UTF-16 code units a UTF-8 payload holds, skipping a byte that starts
/// no complete sequence.
fn utf8_units(bytes: &[u8]) -> Vec<u16> {
    let mut units = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let first = bytes[index];
        if first < 0x80 {
            units.push(u16::from(first));
            index += 1;
        } else if (first & 0xE0) == 0xC0 && index + 1 < bytes.len() {
            units.push((u16::from(first & 0x1F) << 6) | u16::from(bytes[index + 1] & 0x3F));
            index += 2;
        } else if (first & 0xF0) == 0xE0 && index + 2 < bytes.len() {
            units.push(
                (u16::from(first & 0x0F) << 12)
                    | (u16::from(bytes[index + 1] & 0x3F) << 6)
                    | u16::from(bytes[index + 2] & 0x3F),
            );
            index += 3;
        } else if (first & 0xF8) == 0xF0 && index + 3 < bytes.len() {
            let scalar = (u32::from(first & 0x07) << 18)
                | (u32::from(bytes[index + 1] & 0x3F) << 12)
                | (u32::from(bytes[index + 2] & 0x3F) << 6)
                | u32::from(bytes[index + 3] & 0x3F);
            let scalar = scalar.wrapping_sub(0x1_0000);
            units.push((0xD800 + (scalar >> 10)) as u16);
            units.push((0xDC00 + (scalar & 0x3FF)) as u16);
            index += 4;
        } else {
            index += 1;
        }
    }
    units
}

/// The UTF-16 code units a UTF-32 payload holds.
fn utf32_units(bytes: &[u8], big_endian: bool) -> Vec<u16> {
    let mut units = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.as_chunks::<4>().0 {
        let value = if big_endian {
            u32::from_be_bytes(*chunk)
        } else {
            u32::from_le_bytes(*chunk)
        };
        let Some(character) = char::from_u32(value) else {
            continue;
        };
        let mut buffer = [0u16; 2];
        units.extend_from_slice(character.encode_utf16(&mut buffer));
    }
    units
}

/// The text a script string holds.
///
/// # Errors
///
/// The UTF-16 code units are not a valid text.
fn tjs_text(value: &TjsString) -> Result<String, std::string::FromUtf16Error> {
    String::from_utf16(value.as_utf16())
}

/// Whether `name` is a Windows drive-letter path.
fn is_drive_path(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic()
}

/// Whether `name` carries a storage-media name other than the local `file`
/// media.
fn has_foreign_media_prefix(name: &str) -> bool {
    let bytes = name.as_bytes();
    let len = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_alphabetic())
        .count();
    if len == 0 || bytes.get(len) != Some(&b':') || len == 1 {
        return false;
    }
    !(len == 4 && &bytes[..4] == b"file")
}

/// Drops a local `file` media prefix from `name`.
fn strip_file_media(name: &str) -> &str {
    for prefix in ["file://.", "file://", "file:"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return rest;
        }
    }
    name
}

/// The code units a text given as UTF-8 is stored as.
fn stored_units(text: &str) -> Vec<u16> {
    TjsString::from(text).as_utf16().to_vec()
}

/// The store [`MemoryStreams`] keeps.
///
/// A name and a text are code units, so a value with a lone surrogate survives
/// a write and a read unchanged.
#[derive(Debug, Default)]
struct MemoryStore {
    /// The text each name holds.
    text: BTreeMap<Vec<u16>, Vec<u16>>,
    /// The bytes each name holds.
    bytes: BTreeMap<Vec<u16>, Vec<u8>>,
}

/// An in-memory stream host.
///
/// A name holds a text or a block of bytes. Opening a stream for writing
/// starts the name's entry empty, as a write stream opened for a fresh file
/// does; opening one for reading answers what is stored. The store is shared
/// and cloned into the handle, so a caller reads back what a save wrote.
#[derive(Clone, Debug, Default)]
pub struct MemoryStreams {
    /// The entries, shared between the handle and every stream it opened.
    store: Arc<Mutex<MemoryStore>>,
}

impl MemoryStreams {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// The entries, through the one lock.
    fn store(&self) -> MutexGuard<'_, MemoryStore> {
        match self.store.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Stores `text` under `name`.
    pub fn set_text(&self, name: &str, text: &str) {
        self.store()
            .text
            .insert(stored_units(name), stored_units(text));
    }

    /// The text `name` holds.
    pub fn text(&self, name: &str) -> Option<TjsString> {
        let name = TjsString::from(name);
        self.store()
            .text
            .get(name.as_utf16())
            .map(|units| TjsString::from(units.as_slice()))
    }

    /// Stores `bytes` under `name`.
    pub fn set_bytes(&self, name: &str, bytes: &[u8]) {
        self.store()
            .bytes
            .insert(stored_units(name), bytes.to_vec());
    }

    /// The bytes `name` holds.
    pub fn bytes(&self, name: &str) -> Option<Vec<u8>> {
        let name = TjsString::from(name);
        self.store().bytes.get(name.as_utf16()).cloned()
    }
}

/// A text save writing into the store.
struct MemoryTextWrite {
    /// The store the text goes to.
    store: Arc<Mutex<MemoryStore>>,
    /// The name the text is stored under.
    name: TjsString,
}

impl TextWriteStream for MemoryTextWrite {
    fn write(&mut self, text: &TjsString) -> Result<(), StreamError> {
        let mut store = match self.store.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let entry = store.text.entry(self.name.as_utf16().to_vec()).or_default();
        entry.extend_from_slice(text.as_utf16());
        Ok(())
    }
}

/// A text load reading what the store holds.
struct MemoryTextRead {
    /// The code units the name held when the stream opened.
    units: Vec<u16>,
}

impl TextReadStream for MemoryTextRead {
    fn read_all(&mut self) -> Result<TjsString, StreamError> {
        Ok(TjsString::from(self.units.as_slice()))
    }
}

/// A binary save writing into the store.
struct MemoryBinaryWrite {
    /// The store the bytes go to.
    store: Arc<Mutex<MemoryStore>>,
    /// The name the bytes are stored under.
    name: TjsString,
}

impl BinaryWriteStream for MemoryBinaryWrite {
    fn write(&mut self, bytes: &[u8]) -> Result<(), StreamError> {
        let mut store = match self.store.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        store
            .bytes
            .entry(self.name.as_utf16().to_vec())
            .or_default()
            .extend_from_slice(bytes);
        Ok(())
    }
}

/// A binary load reading what the store held when the stream opened.
struct MemoryBinaryRead {
    /// The bytes the name held when the stream opened.
    bytes: Vec<u8>,
    /// The position the next read takes its byte from.
    position: usize,
}

impl BinaryReadStream for MemoryBinaryRead {
    fn size(&self) -> Result<u64, StreamError> {
        u64::try_from(self.bytes.len()).map_err(|_| StreamError::Seek)
    }

    fn position(&self) -> Result<u64, StreamError> {
        u64::try_from(self.position).map_err(|_| StreamError::Seek)
    }

    fn read(&mut self, bytes: &mut [u8]) -> Result<usize, StreamError> {
        let remaining = self.bytes.len().saturating_sub(self.position);
        let count = remaining.min(bytes.len());
        let end = self.position + count;
        bytes[..count].copy_from_slice(&self.bytes[self.position..end]);
        self.position = end;
        Ok(count)
    }
}

impl StreamHost for MemoryStreams {
    fn open_text_read(
        &self,
        name: &TjsString,
        _mode: &TjsString,
    ) -> Result<Box<dyn TextReadStream>, StreamError> {
        match self.store().text.get(name.as_utf16()).cloned() {
            Some(units) => Ok(Box::new(MemoryTextRead { units })),
            None => Err(StreamError::CannotOpen { name: name.clone() }),
        }
    }

    fn open_text_write(
        &self,
        name: &TjsString,
        _mode: &TjsString,
    ) -> Result<Box<dyn TextWriteStream>, StreamError> {
        self.store()
            .text
            .insert(name.as_utf16().to_vec(), Vec::new());
        Ok(Box::new(MemoryTextWrite {
            store: Arc::clone(&self.store),
            name: name.clone(),
        }))
    }

    fn open_binary_read(
        &self,
        name: &TjsString,
        _mode: &TjsString,
    ) -> Result<Box<dyn BinaryReadStream>, StreamError> {
        match self.store().bytes.get(name.as_utf16()).cloned() {
            Some(bytes) => Ok(Box::new(MemoryBinaryRead { bytes, position: 0 })),
            None => Err(StreamError::CannotOpen { name: name.clone() }),
        }
    }

    fn open_binary_write(
        &self,
        name: &TjsString,
        _mode: &TjsString,
    ) -> Result<Box<dyn BinaryWriteStream>, StreamError> {
        self.store()
            .bytes
            .insert(name.as_utf16().to_vec(), Vec::new());
        Ok(Box::new(MemoryBinaryWrite {
            store: Arc::clone(&self.store),
            name: name.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{MemoryStreams, StreamError, StreamHost, install, uninstall};
    use crate::vm::runtime::string::TjsString;

    /// A name.
    fn name(text: &str) -> TjsString {
        TjsString::from(text)
    }

    /// The mode a save writes with when the script gives none.
    fn mode() -> TjsString {
        TjsString::new()
    }

    /// A text written through the store and read back.
    ///
    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:394-434
    #[test]
    fn a_text_stream_round_trips_through_the_store() {
        let streams = MemoryStreams::new();
        let mut write = streams
            .open_text_write(&name("save.txt"), &mode())
            .expect("the store opens a text write");
        write
            .write(&TjsString::from("one\r\n"))
            .expect("the text is written");
        write
            .write(&TjsString::from("two"))
            .expect("the text is written");
        drop(write);
        assert_eq!(
            streams.text("save.txt"),
            Some(TjsString::from("one\r\ntwo"))
        );
        let mut read = streams
            .open_text_read(&name("save.txt"), &mode())
            .expect("the store opens a text read");
        assert_eq!(
            read.read_all().expect("the text is read"),
            TjsString::from("one\r\ntwo")
        );
    }

    /// A binary written through the store and read back byte by byte.
    ///
    // reference/krkr2/cpp/core/tjs2/tjsBinarySerializer.cpp:1-40
    #[test]
    fn a_binary_stream_round_trips_through_the_store() {
        let streams = MemoryStreams::new();
        let mut write = streams
            .open_binary_write(&name("save.bin"), &mode())
            .expect("the store opens a binary write");
        write.write(&[0x98]).expect("the byte is written");
        write.write(&[0x01, 0x02]).expect("the bytes are written");
        drop(write);
        assert_eq!(streams.bytes("save.bin"), Some(vec![0x98, 0x01, 0x02]));

        let mut read = streams
            .open_binary_read(&name("save.bin"), &mode())
            .expect("the store opens a binary read");
        assert_eq!(read.size(), Ok(3));
        assert_eq!(read.position(), Ok(0));
        let mut buffer = [0u8; 2];
        assert_eq!(read.read(&mut buffer), Ok(2));
        assert_eq!(buffer, [0x98, 0x01]);
        assert_eq!(read.position(), Ok(2));
        let mut rest = [0u8; 4];
        assert_eq!(read.read(&mut rest), Ok(1));
        assert_eq!(rest[0], 0x02);
    }

    /// A name the store does not hold is the host's open failure, and its
    /// message is the one a script reads.
    ///
    // reference/krkr2/cpp/core/base/StorageIntf.cpp:1140-1148
    #[test]
    fn a_missing_name_is_the_open_failure() {
        let streams = MemoryStreams::new();
        let error = match streams.open_text_read(&name("absent.txt"), &mode()) {
            Ok(_opened) => panic!("the store holds no such name"),
            Err(error) => error,
        };
        assert_eq!(
            error,
            StreamError::CannotOpen {
                name: name("absent.txt")
            }
        );
        assert_eq!(error.to_string(), "Cannot open storage absent.txt");
        let unopened = match streams.open_binary_read(&name("absent.bin"), &mode()) {
            Ok(_opened) => panic!("the store holds no such name"),
            Err(error) => error,
        };
        assert_eq!(unopened.to_string(), "Cannot open storage absent.bin");
    }

    /// An installed host is what a member reaches, and the one it replaced
    /// comes back so it can be put in place again.
    ///
    // reference/krkr2/cpp/core/tjs2/tjs.cpp:620-640
    #[test]
    fn an_installed_host_is_replaced_and_restored() {
        let first = MemoryStreams::new();
        let second = MemoryStreams::new();
        let previous = install(std::sync::Arc::new(first.clone()));
        let replaced = install(std::sync::Arc::new(second.clone()));
        assert!(replaced.is_some(), "the first host comes back");
        let taken = uninstall();
        assert!(taken.is_some(), "the second host comes back");
        if let Some(previous) = previous {
            install(previous);
        }
        uninstall();
    }
}
