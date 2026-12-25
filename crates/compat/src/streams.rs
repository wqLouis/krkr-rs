//! The storage-backed store the save and load members read and write through.
//!
//! The runtime's stream seam ([`tjs::vm::runtime::stream`]) owns the member
//! protocol and the save formats. This module supplies the placement and
//! charset decisions the composition root owns: it resolves a name through the
//! attached L2 storage (disk files and mounted archive members), writes local
//! files through the same file system the storage reads, and decodes a text
//! payload with the same detector the script loader uses.
//!
//! The store is installed with the compatibility binding and removed with it.
//! Its only state is the address of the boxed [`CompatServices`] the binding
//! already keeps alive; storage is looked up when a stream opens, so a store
//! installed before the storage is attached sees it once it is.
#![allow(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use api::error::FsError;
use api::fs::{FsPath, OpenMode};
use fs::{FileState, FileSystem};
use tjs::vm::runtime::stream::{FileStreams, StreamError, StreamFile, StreamStore};
use tjs::vm::runtime::string::TjsString;

use crate::engine_api::{Storage, StorageReadError};
use crate::storage::strip_file_media;
use crate::text::{TextEncoding, decode_units};
use crate::{CompatError, CompatServices};

/// The store over the attached storage and the local file system.
struct EngineStreams {
    /// The address of the boxed [`CompatServices`] the binding owns.
    ///
    /// The binding outlives this store: it installs the host after recording
    /// the address and removes the host before the services are dropped.
    services: usize,
}

impl EngineStreams {
    /// The services the store was installed against.
    fn services(&self) -> &CompatServices {
        // SAFETY: the binding stores the address of the boxed services it
        // keeps alive for the whole binding, and removes this host before that
        // value is dropped.
        unsafe { &*(self.services as *const CompatServices) }
    }

    /// The attached storage, when the composition root attached one.
    fn storage(&self) -> Option<&Storage> {
        self.services()
            .storage()
            // SAFETY: `attach_storage` requires the storage owner to outlive
            // the binding, and this host is removed with the binding.
            .map(|storage| unsafe { &*storage })
    }

    /// The file system the attached storage reads through, or the process
    /// file system when no storage is attached.
    fn file_system(&self) -> FileSystem {
        match self.storage() {
            Some(storage) => storage.file_system().clone(),
            None => FileSystem::host(""),
        }
    }

    /// Resolves the local path a write names.
    ///
    /// A name below the project directory is resolved by the storage's own
    /// case-correcting resolver, so a write updates the existing mixed-case
    /// file. An absolute path outside the project directory is used as named.
    fn local_path(&self, name: &str) -> Result<PathBuf, StreamError> {
        let clean = strip_file_media(name);
        if clean.is_empty() || clean.contains('>') {
            return Err(StreamError::CannotOpen {
                name: TjsString::from(name),
            });
        }
        let path = Path::new(clean);
        // A drive-letter path is absolute even on hosts where
        // `Path::is_absolute` does not treat it as one.
        if is_drive_path(clean) {
            return Ok(path.to_path_buf());
        }
        if let Some(storage) = self.storage() {
            match storage.local_name(clean) {
                Ok(Some(path)) => return Ok(path),
                Ok(None) => {}
                Err(_) => {
                    return Err(StreamError::CannotOpen {
                        name: TjsString::from(name),
                    });
                }
            }
            if path.is_absolute() {
                return Ok(path.to_path_buf());
            }
            return Ok(storage.app_dir().join(path));
        }
        Ok(path.to_path_buf())
    }

    /// Resolves the local path a write names, refusing a write into an archive
    /// or another storage media.
    fn write_path(&self, name: &TjsString) -> Result<PathBuf, StreamError> {
        let text = tjs_text(name).map_err(|_| StreamError::CannotOpen { name: name.clone() })?;
        if has_foreign_media_prefix(&text) {
            return Err(StreamError::CannotOpen { name: name.clone() });
        }
        if text.contains('>') {
            return Err(StreamError::CannotWriteToArchive);
        }
        self.local_path(&text)
    }

    /// Reads the whole entry a name resolves to.
    ///
    /// The storage is tried first, so an archive member and a disk file below
    /// the project directory resolve exactly as they do for every other
    /// storage read. A name the storage does not place falls back to the local
    /// file system; a name that still carries the archive delimiter never
    /// falls back to a literal file.
    fn read_entry(&self, name: &TjsString) -> Result<Vec<u8>, StreamError> {
        let text = tjs_text(name).map_err(|_| StreamError::CannotOpen { name: name.clone() })?;
        let lookup = strip_file_media(&text);
        if let Some(storage) = self.storage() {
            match storage.read(lookup) {
                Ok(bytes) => return Ok(bytes),
                Err(StorageReadError::NotFound(_)) => {}
                Err(error) => return Err(StreamError::Storage(error.to_string())),
            }
        }
        if lookup.contains('>') {
            return Err(StreamError::CannotOpen { name: name.clone() });
        }
        let path = self.local_path(&text)?;
        let file_system = self.file_system();
        fs::read(&file_system, &FsPath::host(path))
            .map_err(|_| StreamError::CannotOpen { name: name.clone() })
    }
}

impl StreamStore for EngineStreams {
    fn read(&self, name: &TjsString) -> Result<Vec<u8>, StreamError> {
        self.read_entry(name)
    }

    fn write_path(&self, name: &TjsString) -> Result<PathBuf, StreamError> {
        EngineStreams::write_path(self, name)
    }

    fn create_parents(&self, path: &Path, name: &TjsString) -> Result<(), StreamError> {
        let Some(parent) = path.parent() else {
            return Ok(());
        };
        if parent.as_os_str().is_empty() {
            return Ok(());
        }
        let file_system = self.file_system();
        fs::create_dir_all(&file_system, &FsPath::host(parent))
            .map_err(|_| StreamError::CannotOpen { name: name.clone() })
    }

    fn open_write(
        &self,
        path: &Path,
        offset: u64,
        append: bool,
    ) -> Result<Box<dyn StreamFile>, StreamError> {
        let access = if append {
            OpenMode::Append
        } else if offset != 0 {
            OpenMode::ReadWrite
        } else {
            OpenMode::Write
        };
        let file_system = self.file_system();
        let file = open_for_write(&file_system, path, access).map_err(|_| StreamError::Write)?;
        Ok(Box::new(EngineFile { file_system, file }))
    }

    fn decode_text(&self, bytes: &[u8]) -> Result<TjsString, StreamError> {
        let decoded = decode_units(bytes, TextEncoding::Detect).map_err(|_| StreamError::Read)?;
        Ok(TjsString::from(decoded.units.as_slice()))
    }
}

/// A file opened through the storage's file system.
struct EngineFile {
    /// The file system the file belongs to.
    file_system: FileSystem,
    /// The opened file.
    file: FileState,
}

impl StreamFile for EngineFile {
    fn write_at(&mut self, position: u64, bytes: &[u8]) -> Result<usize, StreamError> {
        let written = fs::write_at(&self.file_system, &self.file, position, bytes)
            .map_err(|_| StreamError::Write)?;
        if written != bytes.len() {
            return Err(StreamError::Write);
        }
        Ok(written)
    }

    fn append(&mut self, bytes: &[u8]) -> Result<usize, StreamError> {
        let written =
            fs::append(&self.file_system, &self.file, bytes).map_err(|_| StreamError::Write)?;
        if written != bytes.len() {
            return Err(StreamError::Write);
        }
        Ok(written)
    }

    fn size(&self) -> Result<u64, StreamError> {
        fs::file_size(&self.file_system, &self.file).map_err(|_| StreamError::Seek)
    }
}

/// Installs the host for a binding.
///
/// # Errors
///
/// [`CompatError::Register`] when a host is already installed: the stream seam
/// is process-wide and there is exactly one VM.
pub(crate) fn install(services: *mut CompatServices) -> Result<(), CompatError> {
    if tjs::vm::runtime::stream::host().is_some() {
        return Err(CompatError::Register(
            "the stream host is already installed".into(),
        ));
    }
    tjs::vm::runtime::stream::install(Arc::new(FileStreams::with_store(Arc::new(EngineStreams {
        services: services as usize,
    }))));
    Ok(())
}

/// Removes the host the binding installed.
pub(crate) fn uninstall() {
    tjs::vm::runtime::stream::uninstall();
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

/// Opens a write target, creating it when a read/write mode names a file that
/// does not exist yet.
fn open_for_write(
    file_system: &FileSystem,
    path: &Path,
    access: OpenMode,
) -> Result<FileState, FsError> {
    if access == OpenMode::ReadWrite {
        let exists = match fs::stat(file_system, &FsPath::host(path)) {
            Ok(meta) => !meta.is_dir,
            Err(FsError::NotFound { .. }) => false,
            Err(error) => return Err(error),
        };
        if !exists {
            return fs::open(file_system, &FsPath::host(path), OpenMode::Write);
        }
    }
    fs::open(file_system, &FsPath::host(path), access)
}
