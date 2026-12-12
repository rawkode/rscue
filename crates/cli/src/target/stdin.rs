//! Route a dash input to stdin while preserving module discovery, relative imports
//! and embeds on disk. Buffered sources can be re-read by the loader. A JSONL
//! reader consumes the pipe directly without building a copy of the stream.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use rscue_core::vfs::FileMetadata;
use rscue_core::{DirEntry, FileSystem, OsFileSystem, VfsError, VfsErrorKind};
use rscue_loader::clean_path;

pub(super) struct WithStdin {
    path: PathBuf,
    bytes: OnceLock<Result<Vec<u8>, VfsError>>,
}

impl WithStdin {
    pub fn new(dir: &Path) -> Self {
        Self {
            path: clean_path(&dir.join("-")),
            bytes: OnceLock::new(),
        }
    }
}

impl FileSystem for WithStdin {
    fn read_to_string(&self, path: &Path) -> Result<String, VfsError> {
        if path != self.path {
            return OsFileSystem.read_to_string(path);
        }
        String::from_utf8(self.read_bytes(path)?)
            .map_err(|e| VfsError::new(VfsErrorKind::InvalidUtf8, path, e.to_string()))
    }

    fn read_bytes(&self, path: &Path) -> Result<Vec<u8>, VfsError> {
        if path != self.path {
            return OsFileSystem.read_bytes(path);
        }
        self.bytes
            .get_or_init(|| {
                let mut buf = Vec::new();
                std::io::stdin()
                    .read_to_end(&mut buf)
                    .map_err(|e| VfsError::new(VfsErrorKind::Io, path, e.to_string()))?;
                Ok(buf)
            })
            .clone()
    }

    fn open_reader(&self, path: &Path) -> Result<Box<dyn BufRead + Send>, VfsError> {
        if path == self.path {
            return Ok(Box::new(BufReader::new(std::io::stdin())));
        }
        OsFileSystem.open_reader(path)
    }

    fn exists(&self, path: &Path) -> bool {
        path == self.path || OsFileSystem.exists(path)
    }
    fn try_exists(&self, path: &Path) -> Result<bool, VfsError> {
        if path == self.path {
            Ok(true)
        } else {
            OsFileSystem.try_exists(path)
        }
    }
    fn is_dir(&self, path: &Path) -> bool {
        path != self.path && OsFileSystem.is_dir(path)
    }
    fn read_dir(&self, path: &Path) -> Result<Vec<DirEntry>, VfsError> {
        OsFileSystem.read_dir(path)
    }
    fn canonicalize(&self, path: &Path) -> Result<PathBuf, VfsError> {
        if path == self.path {
            Ok(self.path.clone())
        } else {
            OsFileSystem.canonicalize(path)
        }
    }
    fn symlink_metadata(&self, path: &Path) -> Result<FileMetadata, VfsError> {
        if path == self.path {
            Ok(FileMetadata::File {
                len: self
                    .bytes
                    .get()
                    .and_then(|b| b.as_ref().ok())
                    .map_or(0, |b| b.len() as u64),
            })
        } else {
            OsFileSystem.symlink_metadata(path)
        }
    }
}
