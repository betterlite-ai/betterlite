use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt as _;

#[cfg(unix)]
use nix::libc::O_NOFOLLOW;
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

use super::{FileAccess, LocalFiles, StagedTemp};
#[cfg(unix)]
use super::{PRIVATE_DIR_MODE, PRIVATE_FILE_MODE};

impl FileAccess for LocalFiles {
    fn create_parents(&self, directory: &Path) -> io::Result<()> {
        fs::create_dir_all(directory)
    }

    // Path.mkdir(mode=0o700, parents=True, exist_ok=True): missing parents take the umask's mode, the leaf takes 0700
    fn ensure_private_directory(&self, directory: &Path) -> io::Result<()> {
        if let Some(parent) = directory
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        #[cfg(unix)]
        let mut builder = fs::DirBuilder::new();
        #[cfg(windows)]
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(PRIVATE_DIR_MODE);
        match builder.create(directory) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && directory.is_dir() => {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn directory_mode(&self, directory: &Path) -> io::Result<u32> {
        let permissions = fs::metadata(directory)?.permissions();
        #[cfg(unix)]
        let mode = permissions.mode() & 0o777;
        // os.stat on Windows has no permission bits, so Python reports a directory as read-only or fully open
        #[cfg(windows)]
        let mode = if permissions.readonly() { 0o555 } else { 0o777 };
        Ok(mode)
    }

    fn set_mode(&self, path: &Path, mode: u32) -> io::Result<()> {
        #[cfg(unix)]
        let permissions = Permissions::from_mode(mode);
        #[cfg(windows)]
        let permissions = windows_permissions(path, mode)?;
        fs::set_permissions(path, permissions)
    }

    fn create_staged(&self, directory: &Path, suffix: Option<&str>) -> io::Result<StagedTemp> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(".tmp-");
        #[cfg(unix)]
        builder.permissions(Permissions::from_mode(PRIVATE_FILE_MODE));
        if let Some(name_suffix) = suffix {
            builder.suffix(name_suffix);
        }
        let staged = builder.tempfile_in(directory)?;
        let (file, path) = staged.keep().map_err(|error| error.error)?;
        Ok(StagedTemp { file, path })
    }

    fn write_staged(&self, staged: &mut StagedTemp, bytes: &[u8]) -> io::Result<()> {
        staged.file.write_all(bytes)?;
        staged.file.flush()?;
        staged.file.sync_all()
    }

    fn replace(&self, staged: &Path, target: &Path) -> io::Result<()> {
        fs::rename(staged, target)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    // private_json.overwrite_private_json opens O_WRONLY | O_TRUNC; O_NOFOLLOW refuses to write through a symlink
    fn rewrite_existing(&self, target: &Path, bytes: &[u8]) -> io::Result<()> {
        #[cfg(unix)]
        let mut file = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .custom_flags(O_NOFOLLOW)
            .open(target)?;
        #[cfg(windows)]
        let mut file = fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(target)?;
        #[cfg(windows)]
        truncate_refusing_links(&file, target)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()
    }
}

// truncating only after the handle names the link itself keeps a refused link's target whole
#[cfg(windows)]
#[cfg_attr(test, mutants::skip)]
fn truncate_refusing_links(file: &fs::File, target: &Path) -> io::Result<()> {
    if file.metadata()?.file_type().is_symlink() {
        return Err(io::Error::other(format!(
            "refusing to rewrite the link {}",
            target.display()
        )));
    }
    file.set_len(0)
}

// os.chmod on Windows sets or clears the read-only attribute, which a mode without the owner-write bit sets
#[cfg(windows)]
#[cfg_attr(test, mutants::skip)]
fn windows_permissions(path: &Path, mode: u32) -> io::Result<fs::Permissions> {
    let mut current = fs::metadata(path)?.permissions();
    current.set_readonly(mode & 0o200 == 0);
    Ok(current)
}
