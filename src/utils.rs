use argp::FromArgs;
use fiemap::{FiemapExtentFlags, FiemapFlags};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

#[derive(FromArgs)]
/// Deduplicate data by creating reflinks between identical files.
pub struct Args {
    /// do not make any filesystem changes
    #[argp(switch, short = 'n')]
    pub dry_run: bool,

    /// clone files without letting the kernel verify their contents (faster, but a file
    /// changed after hashing is overwritten)
    #[argp(switch, short = 'f')]
    pub fast: bool,

    /// make hardlinks instead of reflinks
    #[argp(switch, short = 'H')]
    pub hardlinks: bool,

    /// store computed hashes in indexfile and use them in subsequent runs
    #[argp(option, short = 'i')]
    pub indexfile: Option<PathBuf>,

    /// compute xxhash hashes in addition to blake3 hashes
    /// and do not trust precomputed hashes from indexfile
    #[argp(switch, short = 'p')]
    pub paranoid: bool,

    /// be quiet
    #[argp(switch, short = 'q')]
    pub quiet: bool,

    /// print version and exit
    #[argp(switch, short = 'V')]
    pub version: bool,

    /// directories to deduplicate
    #[argp(positional)]
    pub directories: Vec<PathBuf>,
}

// Logical offset, physical address and length of each extent.
pub type Extents = Vec<(u64, u64, u64)>;

#[repr(C)]
struct FileDedupeRangeInfo {
    dest_fd: i64,
    dest_offset: u64,
    bytes_deduped: u64,
    status: i32,
    reserved: u32,
}

#[repr(C)]
struct FileDedupeRange {
    src_offset: u64,
    src_length: u64,
    dest_count: u16,
    reserved1: u16,
    reserved2: u32,
    info: [FileDedupeRangeInfo; 1],
}

pub fn is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal() && std::io::stderr().is_terminal()
}

pub fn bold(text: impl std::fmt::Display) -> String {
    if is_tty() {
        format!("\x1b[0;1m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

pub fn temp_filename(prefix: &str) -> OsString {
    let chars = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut rand = [0u8; 8];
    let mut suffix = Vec::new();

    getrandom::fill(&mut rand).unwrap();

    for char in rand {
        let nth = (char & 0x3f) as usize;
        suffix.push(chars[nth]);
    }

    let mut filename = OsString::with_capacity(prefix.len() + rand.len());
    filename.push(prefix);
    filename.push(OsString::from_vec(suffix));
    filename
}

pub fn size_to_string(size: u64) -> String {
    let sfx = ["bytes", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB", "ZiB"];
    let mut s = size;
    let mut f = 0;
    let mut i = 0;

    while s >= 1024 && i < sfx.len() - 1 {
        f = s % 1024;
        s /= 1024;
        i += 1;
    }

    if i == 0 {
        format!("{} {}", s, sfx[0])
    } else {
        format!("{:.1} {}", s as f64 + f as f64 / 1024.0, sfx[i])
    }
}

// Data not yet written to disk has no physical address (fiemap reports 0), so ask the kernel
// to write it first. Inline data lives in filesystem metadata and can't be shared, so it is
// reported as an error and the caller skips the file.
pub fn extents(path: &Path) -> io::Result<Extents> {
    let file = fs::File::open(path)?;
    let mut list = Vec::new();
    for extent in fiemap::Fiemap::with_flags(&file, FiemapFlags::SYNC) {
        let extent = extent?;
        let unusable = FiemapExtentFlags::UNKNOWN | FiemapExtentFlags::DATA_INLINE;
        if extent.fe_flags.intersects(unusable) {
            return Err(io::Error::other("extent has no usable physical address"));
        }
        list.push((extent.fe_logical, extent.fe_physical, extent.fe_length));
    }
    Ok(list)
}

// Fragments count physical breaks, not extents: btrfs splits compressed data into 128 KiB
// extents that usually lie back to back, so counting extents would penalize compression.
pub fn layout(dev: u64, extents: &Extents) -> Option<(u64, u64, usize)> {
    let first = extents.first()?.1;
    let breaks = extents
        .windows(2)
        .filter(|w| w[0].1 + w[0].2 != w[1].1)
        .count();
    Some((dev, first, breaks + 1))
}

// Space shared with other files stays in use when this file is relinked. Files whose extents can't
// be read are assumed to share nothing.
pub fn unshared_bytes(path: &Path, size: u64) -> u64 {
    let unshared = || -> io::Result<u64> {
        let mut bytes = 0;
        for extent in fiemap::Fiemap::new(fs::File::open(path)?) {
            let extent = extent?;
            if !extent.fe_flags.contains(FiemapExtentFlags::SHARED) {
                // The last extent is rounded up to a whole block, and XFS preallocates space past
                // the end of growing files.
                let end = size.min(extent.fe_logical + extent.fe_length);
                bytes += end.saturating_sub(extent.fe_logical);
            }
        }
        Ok(bytes)
    };
    unshared().unwrap_or(size)
}

pub fn already_linked(
    src: &Path,
    dest: &Path,
    src_extents: Option<&Extents>,
    dest_extents: Option<&Extents>,
    args: &Args,
) -> bool {
    let src_metadata = match src.metadata() {
        Ok(m) => m,
        Err(err) => {
            eprintln!("Warning: cannot stat {}: {err}", src.display());
            return true;
        }
    };
    let dest_metadata = match dest.metadata() {
        Ok(m) => m,
        Err(err) => {
            eprintln!("Warning: cannot stat {}: {err}", dest.display());
            return true;
        }
    };

    if src_metadata.dev() != dest_metadata.dev() {
        return false;
    }

    if src_metadata.ino() == dest_metadata.ino() {
        return true;
    }
    if args.hardlinks {
        return false;
    }

    match (src_extents, dest_extents) {
        (Some(src_extents), Some(dest_extents)) => src_extents == dest_extents,
        _ => true,
    }
}

// Unlike FICLONE, the kernel compares the bytes itself and shares extents atomically, so dest is
// never truncated and a file changed since hashing is left alone.
pub fn dedupe_file(src: &fs::File, dest: &fs::File) -> io::Result<()> {
    let length = src.metadata()?.len();
    let mut offset = 0;

    // Filesystems may dedupe less than requested per call (btrfs caps it at 16 MiB).
    while offset < length {
        let mut range = FileDedupeRange {
            src_offset: offset,
            src_length: length - offset,
            dest_count: 1,
            reserved1: 0,
            reserved2: 0,
            info: [FileDedupeRangeInfo {
                dest_fd: dest.as_raw_fd() as i64,
                dest_offset: offset,
                bytes_deduped: 0,
                status: 0,
                reserved: 0,
            }],
        };
        // FIDEDUPERANGE = _IOWR(0x94, 54, struct file_dedupe_range), not exported by libc.
        let rc = unsafe { libc::ioctl(src.as_raw_fd(), 0xc0189436, &mut range) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }

        let info = &range.info[0];
        // FILE_DEDUPE_RANGE_DIFFERS
        if info.status == 1 {
            return Err(io::Error::other("file contents differ"));
        }
        if info.status < 0 {
            return Err(io::Error::from_raw_os_error(-info.status));
        }
        if info.bytes_deduped == 0 {
            return Err(io::Error::other("no bytes deduplicated"));
        }
        offset += info.bytes_deduped;
    }
    Ok(())
}

fn make_dedupe(src: &Path, dest: &Path) -> io::Result<()> {
    let srcfile = fs::File::open(src)?;
    // Since Linux 4.19 the owner may dedupe into a file opened read-only, which makes files without
    // write permission work. Older kernels need write access, so try that first.
    let destfile = fs::OpenOptions::new()
        .write(true)
        .open(dest)
        .or_else(|_| fs::File::open(dest))?;
    dedupe_file(&srcfile, &destfile)
}

// An O_TMPFILE file has no name, so the kernel frees it even if the program crashes.
pub fn open_tmpfile(directory: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_TMPFILE)
        .open(directory)
}

pub fn reflink_file(src: &fs::File, dest: &fs::File) -> io::Result<()> {
    let rc = unsafe { libc::ioctl(dest.as_raw_fd(), libc::FICLONE, src.as_raw_fd()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn make_reflink(src: &Path, dest: &Path) -> io::Result<()> {
    // FICLONE updates dest's mtime. Restore it so backup tools, make and the index file don't see
    // the file as changed.
    let mtime = dest.metadata()?.modified()?;
    let srcfile = fs::File::open(src)?;
    // Truncating dest would leave it empty if FICLONE fails or the program is killed before it.
    let destfile = fs::OpenOptions::new().write(true).open(dest)?;
    // FICLONE keeps whatever dest has past the end of src.
    if srcfile.metadata()?.len() != destfile.metadata()?.len() {
        return Err(io::Error::other("file sizes differ"));
    }
    reflink_file(&srcfile, &destfile)?;
    // Only the owner may set the mtime, but dest is already linked, so this is not a failure.
    if let Err(err) = destfile.set_times(fs::FileTimes::new().set_modified(mtime)) {
        eprintln!("Warning: cannot restore mtime of {}: {err}", dest.display());
    }
    Ok(())
}

fn make_hardlink(src: &Path, dest: &Path) -> io::Result<()> {
    let tmpfile = dest.with_file_name(temp_filename(".reflicate."));
    fs::hard_link(src, &tmpfile)?;
    if let Err(err) = fs::rename(&tmpfile, dest) {
        let _ = fs::remove_file(&tmpfile);
        return Err(err);
    }
    Ok(())
}

pub fn make_link(src: &Path, dest: &Path, args: &Args) -> io::Result<()> {
    if args.hardlinks {
        let (s, d) = (src.metadata()?, dest.metadata()?);
        if (s.mode(), s.uid(), s.gid()) != (d.mode(), d.uid(), d.gid()) {
            return Err(io::Error::other("owner or permissions differ"));
        }
    }
    if !args.dry_run {
        if args.hardlinks {
            make_hardlink(src, dest)?;
        } else if args.fast {
            make_reflink(src, dest)?;
        } else {
            make_dedupe(src, dest)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    // /tmp is usually tmpfs or ext4, where FICLONE fails. Where it works, dest must still end up
    // with the same contents.
    fn reflink_in_tmp(src_data: &str, dest_data: &str) -> (io::Result<()>, String) {
        let src = std::env::temp_dir().join(temp_filename("reflicate-src."));
        let dest = std::env::temp_dir().join(temp_filename("reflicate-dest."));
        fs::write(&src, src_data).unwrap();
        fs::write(&dest, dest_data).unwrap();

        let result = make_reflink(&src, &dest);
        let dest_after = fs::read_to_string(&dest).unwrap();

        fs::remove_file(&src).unwrap();
        fs::remove_file(&dest).unwrap();
        (result, dest_after)
    }

    #[test]
    fn paths_may_be_non_utf8() {
        let path = OsStr::from_bytes(b"\xff");
        let args = Args::from_args(&["reflicate"], &[OsStr::new("-i"), path, path]).unwrap();
        assert_eq!(args.indexfile.unwrap(), path);
        assert_eq!(args.directories, [path]);
    }

    #[test]
    fn sizes_use_the_largest_fitting_unit() {
        for (size, expected) in [
            (0, "0 bytes"),
            (1023, "1023 bytes"),
            (1024, "1.0 KiB"),
            (1536, "1.5 KiB"),
            (10 << 20, "10.0 MiB"),
            (5 << 40, "5.0 TiB"),
            (u64::MAX, "16.0 EiB"),
        ] {
            assert_eq!(size_to_string(size), expected);
        }
    }

    #[test]
    fn temp_filenames_are_random_and_portable() {
        let name = temp_filename(".prefix.").into_string().unwrap();
        let suffix = name.strip_prefix(".prefix.").unwrap();
        assert_eq!(suffix.len(), 8);
        assert!(
            suffix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        assert_ne!(name, temp_filename(".prefix.").into_string().unwrap());
    }

    #[test]
    fn failed_reflink_keeps_dest() {
        let (_, dest) = reflink_in_tmp("same data", "same data");
        assert_eq!(dest, "same data");
    }

    #[test]
    fn reflink_refuses_different_sizes() {
        let (result, dest) = reflink_in_tmp("short", "longer data");
        assert!(result.is_err());
        assert_eq!(dest, "longer data");
    }
}
