//! Windows (change windows-client W2–W5): every open is relative to its directory's handle and
//! follows no reparse point; listings give file ids, times, sizes and attributes in bulk; renames
//! and removals have POSIX semantics where the volume has them. The rules are in `winfs.rs`.

use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString, c_void};
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::{FileExt as _, OpenOptionsExt, symlink_dir, symlink_file};
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle};
pub use std::os::windows::io::{BorrowedHandle as BorrowedFd, OwnedHandle as OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Mutex;

use acola_proto::Kind;
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
    FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT, FILE_RENAME_IGNORE_READONLY_ATTRIBUTE,
    FILE_RENAME_INFORMATION, FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS,
    FILE_SYNCHRONOUS_IO_NONALERT, FileLinkInformation, FileRenameInformation,
    FileRenameInformationEx, NtCreateFile, NtSetInformationFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_LEVEL, ERROR_NO_MORE_FILES, ERROR_PRIVILEGE_NOT_HELD, HANDLE, NTSTATUS,
    OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, RtlNtStatusToDosError, STATUS_DELETE_PENDING,
    STATUS_FILE_IS_A_DIRECTORY, UNICODE_STRING,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_TAG_INFO,
    FILE_BASIC_INFO, FILE_CASE_SENSITIVE_INFO, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_ID_INFO, FILE_INFO_BY_HANDLE_CLASS, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO,
    FILE_TRAVERSE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FileAttributeTagInfo, FileBasicInfo,
    FileCaseSensitiveInfo, FileDispositionInfo, FileDispositionInfoEx, FileIdBothDirectoryInfo,
    FileIdExtdDirectoryInfo, FileIdInfo, FileStandardInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetFinalPathNameByHandleW, MAXIMUM_REPARSE_DATA_BUFFER_SIZE,
    SYNCHRONIZE, SetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, IO_STATUS_BLOCK};
use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;

pub use super::winfs::errno;
use super::winfs::{self, Info, Listing};
use super::{RawEntry, Stat, err, rename_flags};

/// A handle as the shared code borrows it.
pub trait AsFd {
    fn as_fd(&self) -> BorrowedFd<'_>;
}

impl<T: AsHandle> AsFd for T {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.as_handle()
    }
}

/// Reads and writes at an offset; they move the file's position, which the callers set before
/// they use it.
pub trait FileExt {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;
}

impl FileExt for File {
    fn read_exact_at(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            match super::retry(|| self.seek_read(buf, offset))? {
                0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                n => {
                    buf = &mut buf[n..];
                    offset += n as u64;
                }
            }
        }
        Ok(())
    }

    fn write_all_at(&self, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            match super::retry(|| self.seek_write(buf, offset))? {
                0 => return Err(io::ErrorKind::WriteZero.into()),
                n => {
                    buf = &buf[n..];
                    offset += n as u64;
                }
            }
        }
        Ok(())
    }
}

/// A file name as the wire has it. One that is not UTF-16 gets replacement characters: listings
/// leave such names out, so it finds nothing.
pub fn name_bytes(name: &OsStr) -> Cow<'_, [u8]> {
    match name.to_string_lossy() {
        Cow::Borrowed(s) => s.as_bytes().into(),
        Cow::Owned(s) => s.into_bytes().into(),
    }
}

/// A file name from the wire, or a `/`-separated path.
pub fn name_os(name: &[u8]) -> Cow<'_, OsStr> {
    match String::from_utf8_lossy(name) {
        Cow::Borrowed(s) => OsStr::new(s).into(),
        Cow::Owned(s) => OsString::from(s).into(),
    }
}

/// A relative path as the wire has it, `/`-separated.
pub fn path_bytes(path: &Path) -> Cow<'_, [u8]> {
    let names: Vec<_> = path
        .components()
        .filter(|c| *c != Component::CurDir)
        .map(|c| name_bytes(c.as_os_str()).into_owned())
        .collect();
    names.join(&b'/').into()
}

/// Files in the user's profile are the user's alone already: they inherit its access list.
pub fn private_file(o: &mut OpenOptions) -> &mut OpenOptions {
    o
}

/// Creates `dir` and its parents; see [`private_file`].
pub fn private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// The file whose lock guards the file open at `path`: another one, as a lock here also keeps
/// every handle from writing what it covers.
pub fn lock_of(path: &Path, _file: &File) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_added_extension("lock"))
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|d| d.is_absolute())
}

/// The user's home directory.
pub fn home_dir() -> io::Result<PathBuf> {
    std::env::home_dir()
        .filter(|d| d.is_absolute())
        .ok_or_else(|| io::Error::other("no user profile directory"))
}

/// The client's data directory: `%LOCALAPPDATA%\acola`.
pub fn data_dir(home: PathBuf) -> PathBuf {
    env_dir("LOCALAPPDATA")
        .unwrap_or_else(|| home.join(r"AppData\Local"))
        .join("acola")
}

/// Makes an exclusive lock on `f` a shared one. Held twice by one handle, it would block every
/// other.
pub fn downgrade(f: &File) -> io::Result<()> {
    f.unlock()?;
    f.lock_shared()
}

/// Files have no executable bit here.
pub const EXEC_BIT: bool = false;

/// An open file keeps the directories above it from being renamed.
pub const HOLDS_DIRS: bool = true;

/// The Linux errno for an error of this platform, for the wire.
pub fn linux_errno(e: &io::Error) -> u32 {
    use io::ErrorKind::{InvalidInput, PermissionDenied};
    const EPERM: u32 = 1;
    match (e.raw_os_error(), e.kind()) {
        (Some(code), _) => acola_proto::errno::to_wire(code),
        (None, InvalidInput) => acola_proto::errno::to_wire(errno::EINVAL),
        (None, PermissionDenied) => EPERM,
        (None, _) => acola_proto::errno::to_wire(errno::EIO),
    }
}

/// `e`, from the system, with the code the crate knows it by.
fn normalized(e: io::Error) -> io::Error {
    e.raw_os_error()
        .map_or(e, |code| err(winfs::normal(code as u32)))
}

fn last() -> io::Error {
    normalized(io::Error::last_os_error())
}

/// A Win32 call's result: 0 is the error in `GetLastError`.
fn cvt(ok: i32) -> io::Result<()> {
    if ok == 0 { Err(last()) } else { Ok(()) }
}

/// A native call's result.
fn nt(status: NTSTATUS) -> io::Result<()> {
    if status >= 0 {
        return Ok(());
    }
    Err(err(match status {
        // Both would read as an access denied.
        STATUS_DELETE_PENDING => errno::ENOENT,
        STATUS_FILE_IS_A_DIRECTORY => errno::EISDIR,
        // SAFETY: no preconditions.
        s => winfs::normal(unsafe { RtlNtStatusToDosError(s) }),
    }))
}

fn raw(h: BorrowedFd) -> HANDLE {
    h.as_raw_handle()
}

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const DIR_ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES;

const INVALID_LEVEL: i32 = ERROR_INVALID_LEVEL as i32;
const NO_MORE_FILES: i32 = ERROR_NO_MORE_FILES as i32;
const PRIVILEGE_NOT_HELD: i32 = ERROR_PRIVILEGE_NOT_HELD as i32;

/// How an open treats reparse points: none is ever followed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reparse {
    /// The last name may be one: it is opened itself.
    Itself,
    /// Any on the way fails the open.
    Refused,
}

/// Opens or creates `path`, names joined with `\`, below `dir`; an empty one is `dir` itself.
fn open(
    dir: BorrowedFd,
    path: &[u16],
    access: u32,
    disposition: u32,
    options: u32,
    reparse: Reparse,
) -> io::Result<OwnedFd> {
    let len = u16::try_from(path.len() * 2).map_err(|_| err(errno::EINVAL))?;
    let name = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: path.as_ptr().cast_mut(),
    };
    let (flag, option) = match reparse {
        Reparse::Itself => (0, FILE_OPEN_REPARSE_POINT),
        Reparse::Refused => (OBJ_DONT_REPARSE, 0),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: raw(dir),
        ObjectName: &name,
        // A case-sensitive directory stays so.
        Attributes: OBJ_CASE_INSENSITIVE | flag,
        SecurityDescriptor: null(),
        SecurityQualityOfService: null(),
    };
    let mut h: HANDLE = null_mut();
    // SAFETY: plain data; zero is valid.
    let mut io: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: `attributes`, its name and `dir` live through the call; the rest is optional.
    nt(unsafe {
        NtCreateFile(
            &mut h,
            access | SYNCHRONIZE,
            &attributes,
            &mut io,
            null(),
            FILE_ATTRIBUTE_NORMAL,
            SHARE_ALL,
            disposition,
            options | option | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_BACKUP_INTENT,
            null(),
            0,
        )
    })?;
    // SAFETY: a new handle from NtCreateFile.
    Ok(unsafe { OwnedFd::from_raw_handle(h) })
}

/// A name to look up; one no file here can have is not there.
fn find(name: &[u8]) -> io::Result<Vec<u16>> {
    if !super::valid_name(name) {
        return Err(err(errno::EINVAL));
    }
    winfs::name_to_find(name).ok_or_else(|| err(errno::ENOENT))
}

/// A name to create, refused when Windows cannot hold it.
fn create(name: &[u8]) -> io::Result<Vec<u16>> {
    if let Some(why) = winfs::refusal(name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
    }
    find(name)
}

/// Opens the object `name` in `dir`, a reparse point itself.
fn open_at(dir: BorrowedFd, name: &[u8], access: u32) -> io::Result<OwnedFd> {
    open(dir, &find(name)?, access, FILE_OPEN, 0, Reparse::Itself)
}

/// The object `h` opened again.
fn reopen(h: BorrowedFd, access: u32, options: u32) -> io::Result<OwnedFd> {
    open(h, &[], access, FILE_OPEN, options, Reparse::Itself)
}

/// Opens a directory by path, following links: only for the tree root.
pub fn open_root(path: &Path) -> io::Result<OwnedFd> {
    let f = OpenOptions::new()
        .access_mode(DIR_ACCESS | SYNCHRONIZE)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    if !f.metadata()?.is_dir() {
        return Err(err(errno::ENOTDIR));
    }
    Ok(f.into())
}

/// Opens the directory at `path` below `root`, one valid name per component, following no
/// reparse point, so the result is on the root's volume, `mount`. Returns its attributes.
pub fn open_beneath(root: BorrowedFd, mount: u64, path: &[&[u8]]) -> io::Result<(OwnedFd, Stat)> {
    let names = path
        .iter()
        .map(|n| find(n))
        .collect::<io::Result<Vec<_>>>()?;
    let path = names.join(&u16::from(b'\\'));
    let fd = open(
        root,
        &path,
        DIR_ACCESS,
        FILE_OPEN,
        FILE_DIRECTORY_FILE,
        Reparse::Refused,
    )?;
    let stat = fstat(fd.as_fd())?;
    if stat.mount != mount {
        return Err(err(errno::EXDEV));
    }
    Ok((fd, stat))
}

fn open_file(dir: BorrowedFd, name: &[u16], access: u32, disposition: u32) -> io::Result<File> {
    let options = FILE_NON_DIRECTORY_FILE;
    open(dir, name, access, disposition, options, Reparse::Refused).map(File::from)
}

/// Opens `name` in `dir` for reading, refusing a reparse point.
pub fn open_read_at(dir: BorrowedFd, name: &[u8]) -> io::Result<File> {
    open_file(dir, &find(name)?, FILE_GENERIC_READ, FILE_OPEN)
}

/// Opens `name` in `dir` for writing, refusing a reparse point.
pub fn open_write_at(dir: BorrowedFd, name: &[u8]) -> io::Result<File> {
    let access = FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES;
    open_file(dir, &find(name)?, access, FILE_OPEN)
}

/// Creates `name` in `dir`, failing if it exists.
pub fn create_excl_at(dir: BorrowedFd, name: &[u8], _mode: u32) -> io::Result<File> {
    let access = FILE_GENERIC_READ | FILE_GENERIC_WRITE;
    open_file(dir, &create(name)?, access, FILE_CREATE)
}

pub fn mkdir_at(dir: BorrowedFd, name: &[u8], _mode: u32) -> io::Result<()> {
    let options = FILE_DIRECTORY_FILE;
    let name = create(name)?;
    open(
        dir,
        &name,
        DIR_ACCESS,
        FILE_CREATE,
        options,
        Reparse::Refused,
    )
    .map(drop)
}

/// One kind of information about an open file.
fn query<T: Copy>(h: BorrowedFd, class: FILE_INFO_BY_HANDLE_CLASS) -> io::Result<T> {
    // SAFETY: T is one of the plain structures below; zero is valid for each.
    let mut v: T = unsafe { std::mem::zeroed() };
    // SAFETY: valid handle and a buffer of the size passed.
    cvt(unsafe {
        GetFileInformationByHandleEx(raw(h), class, (&raw mut v).cast(), size_of::<T>() as u32)
    })?;
    Ok(v)
}

fn set<T>(h: BorrowedFd, class: FILE_INFO_BY_HANDLE_CLASS, v: &T) -> io::Result<()> {
    // SAFETY: valid handle and a structure of the size passed.
    cvt(unsafe {
        SetFileInformationByHandle(raw(h), class, (&raw const *v).cast(), size_of::<T>() as u32)
    })
}

/// The volume's number and the file's id; 64 bits of each where that is all there is.
fn ids(h: BorrowedFd) -> io::Result<(u64, u128)> {
    if let Ok(i) = query::<FILE_ID_INFO>(h, FileIdInfo) {
        return Ok((
            i.VolumeSerialNumber,
            u128::from_le_bytes(i.FileId.Identifier),
        ));
    }
    // SAFETY: plain data; zero is valid.
    let mut i: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: valid handle and buffer.
    cvt(unsafe { GetFileInformationByHandle(raw(h), &mut i) })?;
    let id = (u128::from(i.nFileIndexHigh) << 32) | u128::from(i.nFileIndexLow);
    Ok((u64::from(i.dwVolumeSerialNumber), id))
}

/// An open file's times and attributes, and its tag if it is a reparse point.
fn basic(h: BorrowedFd) -> io::Result<(FILE_BASIC_INFO, u32)> {
    let basic: FILE_BASIC_INFO = query(h, FileBasicInfo)?;
    let tag = match basic.FileAttributes & winfs::REPARSE_POINT {
        0 => 0,
        _ => query::<FILE_ATTRIBUTE_TAG_INFO>(h, FileAttributeTagInfo)?.ReparseTag,
    };
    Ok((basic, tag))
}

/// An open file's kind, and whether it is a mount point.
fn kind(h: BorrowedFd) -> io::Result<(Kind, bool)> {
    let (basic, tag) = basic(h)?;
    Ok(winfs::kind(basic.FileAttributes, tag))
}

/// What a listing shows of an open file, and whether it is a mount point.
fn shown(h: BorrowedFd) -> io::Result<(Stat, bool)> {
    let (basic, tag) = basic(h)?;
    let standard: FILE_STANDARD_INFO = query(h, FileStandardInfo)?;
    let (mount, id) = ids(h)?;
    let info = Info {
        attributes: basic.FileAttributes,
        tag,
        id,
        size: standard.EndOfFile,
        links: standard.NumberOfLinks,
        created: basic.CreationTime,
        written: basic.LastWriteTime,
        changed: basic.ChangeTime,
    };
    Ok(info.stat(mount))
}

pub fn fstat(h: BorrowedFd) -> io::Result<Stat> {
    Ok(shown(h)?.0)
}

/// Attributes of `name` in `dir`, without following a symlink.
pub fn stat_at(dir: BorrowedFd, name: &[u8]) -> io::Result<Stat> {
    fstat(open_at(dir, name, FILE_READ_ATTRIBUTES)?.as_fd())
}

/// `name` in `dir` as a listing shows it, or None if it is gone. `mount` is the directory's.
pub fn entry_at(dir: BorrowedFd, name: &[u8], _mount: u64) -> io::Result<Option<RawEntry>> {
    let found = open_at(dir, name, FILE_READ_ATTRIBUTES).and_then(|h| shown(h.as_fd()));
    match found {
        Ok((stat, mount_point)) => Ok(Some(RawEntry {
            name: name.to_vec(),
            stat,
            mount_point,
        })),
        Err(e) if e.raw_os_error() == Some(errno::ENOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The target of the symlink `name` in `dir`.
pub fn read_link_at(dir: BorrowedFd, name: &[u8]) -> io::Result<Vec<u8>> {
    let h = open_at(dir, name, FILE_READ_ATTRIBUTES)?;
    let mut buf = vec![0u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE as usize];
    let mut n = 0;
    // SAFETY: valid handle and an output buffer of the size passed.
    cvt(unsafe {
        DeviceIoControl(
            raw(h.as_fd()),
            FSCTL_GET_REPARSE_POINT,
            null(),
            0,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut n,
            null_mut(),
        )
    })?;
    winfs::symlink_target(&buf[..n as usize])
        .and_then(|t| winfs::target_to_wire(&t))
        .ok_or_else(|| err(errno::EINVAL))
}

/// An open directory's path, `\\?\C:\...`.
fn path_of(dir: BorrowedFd) -> io::Result<PathBuf> {
    let mut buf = vec![0u16; 1024];
    loop {
        // SAFETY: valid handle and a buffer of the length passed.
        let n =
            unsafe { GetFinalPathNameByHandleW(raw(dir), buf.as_mut_ptr(), buf.len() as u32, 0) }
                as usize;
        match n {
            0 => return Err(last()),
            n if n < buf.len() => return Ok(OsString::from_wide(&buf[..n]).into()),
            n => buf.resize(n + 1, 0),
        }
    }
}

/// Makes a symlink. Windows has one kind for files and one for directories: it is a directory's
/// if the target is one now. The call takes paths only, so this one is not relative to `dir`.
pub fn symlink_at(target: &[u8], dir: BorrowedFd, name: &[u8]) -> io::Result<()> {
    let name = create(name)?;
    let target = winfs::target_to_windows(target).ok_or_else(|| {
        let why = "Windows cannot hold this symlink: its target is not UTF-8";
        io::Error::new(io::ErrorKind::InvalidInput, why)
    })?;
    let parent = path_of(dir)?;
    // `..` means nothing after `\\?\`.
    let plain = super::plain_path(&parent);
    let is_dir = std::fs::metadata(plain.join(&target)).is_ok_and(|m| m.is_dir());
    let link = parent.join(OsString::from_wide(&name));
    let made = if is_dir {
        symlink_dir(target, link)
    } else {
        symlink_file(target, link)
    };
    made.map_err(|e| match e.raw_os_error() {
        Some(PRIVILEGE_NOT_HELD) => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "this user may not create symlinks: turn on Windows' Developer Mode",
        ),
        _ => normalized(e),
    })
}

/// Gives the open file `h` the name `name` in `dir`, by a rename or a link:
/// `FILE_LINK_INFORMATION` has the same layout.
fn set_name(
    h: BorrowedFd,
    class: i32,
    flags: u32,
    dir: BorrowedFd,
    name: &[u16],
) -> io::Result<()> {
    let at = offset_of!(FILE_RENAME_INFORMATION, FileName);
    let len = (at + 2 * name.len()).max(size_of::<FILE_RENAME_INFORMATION>());
    let mut buf = vec![0u64; len.div_ceil(8)];
    let p = buf.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    // SAFETY: the buffer is aligned for the structure and holds it and the whole name.
    unsafe {
        (*p).Anonymous.Flags = flags;
        (*p).RootDirectory = raw(dir);
        (*p).FileNameLength = 2 * name.len() as u32;
        let to = p.cast::<u8>().add(at).cast::<u16>();
        std::ptr::copy_nonoverlapping(name.as_ptr(), to, name.len());
    }
    // SAFETY: plain data; zero is valid.
    let mut io: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: valid handles and a buffer of `len` bytes.
    nt(unsafe { NtSetInformationFile(raw(h), &mut io, p.cast::<c_void>(), len as u32, class) })
}

/// A hard link `new` to `old`; a symlink is linked itself, not followed.
pub fn link_at(old_dir: BorrowedFd, old: &[u8], new_dir: BorrowedFd, new: &[u8]) -> io::Result<()> {
    let new = create(new)?;
    let h = open_at(old_dir, old, FILE_WRITE_ATTRIBUTES)?;
    set_name(h.as_fd(), FileLinkInformation, 0, new_dir, &new)
}

/// Whether the volume lacks a call or its POSIX flags.
fn unsupported(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(errno::EINVAL | errno::EOPNOTSUPP | INVALID_LEVEL)
    )
}

/// Runs `f` until no other process is in its way, for a while.
fn patiently<T>(denied: bool, f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    winfs::patiently(std::thread::sleep, denied, f)
}

/// Removes `name` from `dir`: a directory with `dir_flag`, else any other object. A file another
/// process has open goes at once where the volume has POSIX semantics.
pub fn unlink_at(dir: BorrowedFd, name: &[u8], dir_flag: bool) -> io::Result<()> {
    let access = DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES;
    patiently(false, || {
        let h = open_at(dir, name, access)?;
        let h = h.as_fd();
        let (kind, mount_point) = kind(h)?;
        match (dir_flag, kind) {
            _ if mount_point => return Err(err(errno::EXDEV)),
            (true, Kind::Dir) => {}
            (true, _) => return Err(err(errno::ENOTDIR)),
            (false, Kind::Dir) => return Err(err(errno::EISDIR)),
            (false, _) => {}
        }
        let posix = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE
                | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
                | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        };
        match set(h, FileDispositionInfoEx, &posix) {
            Err(e) if unsupported(&e) => {
                if kind == Kind::File {
                    set_mode(h, 0o644)?;
                }
                set(
                    h,
                    FileDispositionInfo,
                    &FILE_DISPOSITION_INFO { DeleteFile: true },
                )
            }
            r => r,
        }
    })
}

pub fn rename_at(
    old_dir: BorrowedFd,
    old: &[u8],
    new_dir: BorrowedFd,
    new: &[u8],
    flags: u32,
) -> io::Result<()> {
    if rename_flags::unknown(flags) != 0 {
        return Err(err(errno::EINVAL));
    }
    if flags & rename_flags::EXCHANGE != 0 {
        return exchange(old_dir, old, new_dir, new);
    }
    let to = create(new)?;
    let replace = flags & rename_flags::NOREPLACE == 0;
    let h = open_at(old_dir, old, DELETE | FILE_READ_ATTRIBUTES)?;
    let h = h.as_fd();
    let is_dir = kind(h)?.0 == Kind::Dir;
    // Replacing an empty directory is a removal and a rename here.
    if is_dir && replace && !same_object(h, new_dir, new) {
        match stat_at(new_dir, new) {
            Ok(st) if st.kind == Kind::Dir => unlink_at(new_dir, new, true)?,
            Ok(_) => return Err(err(errno::ENOTDIR)),
            Err(e) if e.raw_os_error() == Some(errno::ENOENT) => {}
            Err(e) => return Err(e),
        }
    }
    let posix = FILE_RENAME_POSIX_SEMANTICS
        | FILE_RENAME_IGNORE_READONLY_ATTRIBUTE
        | if replace {
            FILE_RENAME_REPLACE_IF_EXISTS
        } else {
            0
        };
    let rename = || {
        let done = patiently(is_dir, || {
            set_name(h, FileRenameInformationEx, posix, new_dir, &to)
        });
        match done {
            Err(e) if unsupported(&e) => patiently(true, || {
                set_name(h, FileRenameInformation, replace.into(), new_dir, &to)
            }),
            r => r,
        }
    };
    match rename() {
        // A symlink to a directory counts as a directory, which no rename replaces.
        Err(e)
            if replace
                && !is_dir
                && e.raw_os_error() == Some(errno::EACCES)
                && stat_at(new_dir, new).is_ok_and(|st| st.kind == Kind::Symlink)
                && !same_object(h, new_dir, new) =>
        {
            unlink_at(new_dir, new, false)?;
            rename()
        }
        r => r,
    }
}

/// Whether `name` in `dir` finds the open file `h`: a rename that changes only the case.
fn same_object(h: BorrowedFd, dir: BorrowedFd, name: &[u8]) -> bool {
    let theirs = open_at(dir, name, FILE_READ_ATTRIBUTES).and_then(|o| ids(o.as_fd()));
    matches!((ids(h), theirs), (Ok(a), Ok(b)) if a == b)
}

/// Swaps two names through a third, as Windows has no call for it; a step that fails is undone.
fn exchange(a_dir: BorrowedFd, a: &[u8], b_dir: BorrowedFd, b: &[u8]) -> io::Result<()> {
    let tmp = crate::apply::temp_name(0)?;
    let keep = rename_flags::NOREPLACE;
    stat_at(b_dir, b)?;
    rename_at(a_dir, a, a_dir, &tmp, keep)?;
    rename_at(b_dir, b, a_dir, a, keep)
        .inspect_err(|_| drop(rename_at(a_dir, &tmp, a_dir, a, keep)))?;
    rename_at(a_dir, &tmp, b_dir, b, keep).inspect_err(|_| {
        if rename_at(a_dir, a, b_dir, b, keep).is_ok() {
            drop(rename_at(a_dir, &tmp, a_dir, a, keep));
        }
    })
}

/// Times and attributes that stay as they are.
const UNCHANGED: FILE_BASIC_INFO = FILE_BASIC_INFO {
    CreationTime: 0,
    LastAccessTime: 0,
    LastWriteTime: 0,
    ChangeTime: 0,
    FileAttributes: 0,
};

/// Sets access and modification times without following a symlink; None leaves a time as it is.
pub fn set_times_at(
    dir: BorrowedFd,
    name: &[u8],
    atime: Option<i64>,
    mtime: Option<i64>,
) -> io::Result<()> {
    let f = File::from(open_at(dir, name, FILE_WRITE_ATTRIBUTES)?);
    f.set_times(super::file_times(atime, mtime))
}

/// Sets the read-only attribute of `h` as `mode` says.
fn set_mode(h: BorrowedFd, mode: u32) -> io::Result<()> {
    let had = query::<FILE_BASIC_INFO>(h, FileBasicInfo)?.FileAttributes;
    let new = winfs::attributes_for(had, mode);
    if new == had || had & (winfs::DIRECTORY | winfs::REPARSE_POINT) != 0 {
        return Ok(());
    }
    let attributes = FILE_BASIC_INFO {
        FileAttributes: new,
        ..UNCHANGED
    };
    set(h, FileBasicInfo, &attributes)
}

const MODE_ACCESS: u32 = FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES;

/// Sets what Windows keeps of the permission bits of `name` in `dir`: a file without a write bit
/// is read-only.
pub fn set_mode_at(dir: BorrowedFd, name: &[u8], mode: u32) -> io::Result<()> {
    set_mode(open_at(dir, name, MODE_ACCESS)?.as_fd(), mode)
}

/// [`set_mode_at`] for an open file, whatever it is open for.
pub fn set_file_mode(f: &File, mode: u32) -> io::Result<()> {
    match set_mode(f.as_fd(), mode) {
        // Open for reading only.
        Err(e) if e.raw_os_error() == Some(errno::EACCES) => {
            set_mode(reopen(f.as_fd(), MODE_ACCESS, 0)?.as_fd(), mode)
        }
        r => r,
    }
}

/// Lists `dir`, on volume `mount`, sorted by name. Names a Linux build cannot be shown are left
/// out, with a warning.
pub fn list(dir: BorrowedFd, mount: u64) -> io::Result<Vec<RawEntry>> {
    let records = match records(dir, Listing::Extended) {
        Err(e) if unsupported(&e) => records(dir, Listing::Both)?,
        r => r?,
    };
    let mut out = Vec::with_capacity(records.len());
    let mut left_out = 0;
    for r in &records {
        match winfs::entry(r, mount) {
            None => left_out += 1,
            // The volume gives no ids in listings.
            Some(e) if r.1.id == 0 => out.extend(entry_at(dir, &e.name, mount)?),
            Some(e) => out.push(e),
        }
    }
    if left_out > 0 {
        warn_left_out(dir, left_out);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn records(dir: BorrowedFd, layout: Listing) -> io::Result<Vec<winfs::Record>> {
    let class = match layout {
        Listing::Extended => FileIdExtdDirectoryInfo,
        Listing::Both => FileIdBothDirectoryInfo,
    };
    let h = reopen(dir, DIR_ACCESS, FILE_DIRECTORY_FILE)?;
    let mut buf = vec![0u64; 8 * 1024];
    let len = size_of_val(&buf[..]);
    let mut out = Vec::new();
    loop {
        // SAFETY: valid handle and a buffer of `len` bytes.
        let more = cvt(unsafe {
            GetFileInformationByHandleEx(raw(h.as_fd()), class, buf.as_mut_ptr().cast(), len as u32)
        });
        match more {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(NO_MORE_FILES) => return Ok(out),
            // An empty root directory has not even `.`.
            Err(e) if e.raw_os_error() == Some(errno::ENOENT) && out.is_empty() => {
                return Ok(out);
            }
            Err(e) => return Err(e),
        }
        // SAFETY: the buffer is `len` initialised bytes.
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), len) };
        out.extend(winfs::records(bytes, layout).ok_or_else(|| err(errno::EIO))?);
    }
}

/// Says once per directory that `n` names in it are not shown to the build.
fn warn_left_out(dir: BorrowedFd, n: usize) {
    static WARNED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);
    let path = path_of(dir).unwrap_or_default();
    let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
    if warned.get_or_insert_default().insert(path.clone()) {
        eprintln!(
            "acola: {}: {n} names left out: not valid UTF-16, or longer than 255 bytes",
            path.display()
        );
    }
}

/// The serial number of the volume holding `h`.
pub fn volume_id(h: BorrowedFd) -> io::Result<[u8; 16]> {
    let mut id = [0; 16];
    id[..8].copy_from_slice(&ids(h)?.0.to_le_bytes());
    Ok(id)
}

/// Whether names in `dir` differ by case: only where its case-sensitive flag is set.
pub fn case_sensitive(dir: BorrowedFd) -> bool {
    const CASE_SENSITIVE_DIR: u32 = 1;
    query::<FILE_CASE_SENSITIVE_INFO>(dir, FileCaseSensitiveInfo)
        .is_ok_and(|i| i.Flags & CASE_SENSITIVE_DIR != 0)
}

/// Writes a file's content to the disk (overlay-mode V5).
pub fn sync_file(h: BorrowedFd) -> io::Result<()> {
    File::from(h.try_clone_to_owned()?).sync_data()
}

/// Writes the names of results to the disk before they are confirmed: flushing a volume needs an
/// administrator, and flushing a directory writes the log that holds every rename before it.
pub fn sync_volume(h: BorrowedFd) -> io::Result<()> {
    let dir = reopen(h, FILE_WRITE_DATA, FILE_DIRECTORY_FILE)?;
    match File::from(dir).sync_all().map_err(normalized) {
        // FAT has no log.
        Err(e) if unsupported(&e) => Ok(()),
        r => r,
    }
}

/// Reads random bytes from the system.
pub fn random_bytes(buf: &mut [u8]) -> io::Result<()> {
    let len = u32::try_from(buf.len()).map_err(|_| err(errno::EINVAL))?;
    // SAFETY: a buffer of the length passed; no algorithm handle with this flag.
    nt(unsafe {
        BCryptGenRandom(
            null_mut(),
            buf.as_mut_ptr(),
            len,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    })
}
