use super::utils;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use wincode::{SchemaRead, SchemaWrite};
use xxhash_rust::xxh3;

#[derive(Debug)]
pub struct IdxRecord {
    path: PathBuf,
    size: u64,
    mtime: i128,
    ctime: i128,
    inode: (u64, u64),
    nlink: u64,
    blake3: Option<[u8; 32]>,
    xxh3: Option<u128>,
}
pub type SubIndex = Vec<IdxRecord>;
pub type Index = HashMap<u64, SubIndex>;

#[derive(Serialize, Deserialize, SchemaRead, SchemaWrite, Debug)]
pub struct IdxFileRecord {
    size: u64,
    mtime: i128,
    ctime: i128,
    hash: Option<[u8; 32]>,
}
pub type IndexFile = HashMap<Vec<u8>, IdxFileRecord>;

const HEAD_SIZE: u64 = 65536;

// Nanoseconds since the epoch. ctime is included because, unlike mtime, it can't be set back by
// tools such as touch.
fn file_times(metadata: &fs::Metadata) -> (i128, i128) {
    let ns = |sec: i64, nsec: i64| sec as i128 * 1_000_000_000 + nsec as i128;
    (
        ns(metadata.mtime(), metadata.mtime_nsec()),
        ns(metadata.ctime(), metadata.ctime_nsec()),
    )
}

// Uses the same operation as the linking itself, because some filesystems (e.g. NFS) can clone but
// not dedupe.
fn probe_reflinks(file0: &fs::File, file1: &fs::File, args: &utils::Args) -> bool {
    if args.fast {
        return utils::reflink_file(file0, file1).is_ok();
    }
    // The kernel accepts an empty dedupe range without asking the filesystem, so the files need
    // some length. Holes provide it without using space on a full disk.
    file0
        .set_len(65536)
        .and_then(|_| file1.set_len(65536))
        .and_then(|_| utils::dedupe_file(file0, file1))
        .is_ok()
}

// NFS and CIFS can reflink but have no O_TMPFILE, so they get named temp files.
fn probe_directory_named(directory: &Path, args: &utils::Args) -> io::Result<bool> {
    // Named files would change the directory, so assume that linking works.
    if args.dry_run {
        return Ok(true);
    }

    let tmpfile0 = directory.join(utils::temp_filename(".reflicate0."));
    let file0 = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&tmpfile0)?;

    let mut reflinks = true;
    if !args.hardlinks {
        let tmpfile1 = directory.join(utils::temp_filename(".reflicate1."));
        reflinks =
            fs::File::create_new(&tmpfile1).is_ok_and(|file1| probe_reflinks(&file0, &file1, args));
        let _ = fs::remove_file(&tmpfile1);
    }

    let _ = fs::remove_file(&tmpfile0);
    Ok(reflinks)
}

// Err means files can't be created in the directory, Ok(false) that it doesn't support the link
// operation.
fn probe_directory(directory: &Path, args: &utils::Args) -> io::Result<bool> {
    let file0 = match utils::open_tmpfile(directory) {
        Ok(file) => file,
        // Kernels older than 3.11 report EISDIR.
        Err(err) if matches!(err.raw_os_error(), Some(libc::EOPNOTSUPP | libc::EISDIR)) => {
            return probe_directory_named(directory, args);
        }
        Err(err) => return Err(err),
    };

    if args.hardlinks {
        return Ok(true);
    }

    let Ok(file1) = utils::open_tmpfile(directory) else {
        return Ok(false);
    };
    Ok(probe_reflinks(&file0, &file1, args))
}

pub fn scandir_checks(directory: &Path, args: &utils::Args) -> bool {
    match directory.metadata() {
        Ok(metadata) => {
            if !metadata.is_dir() {
                eprintln!(
                    "File {} is not a directory.",
                    utils::bold(directory.to_string_lossy())
                );
                return false;
            }
        }
        Err(err) => {
            eprintln!(
                "Cannot access directory {}: {err}",
                utils::bold(directory.to_string_lossy())
            );
            return false;
        }
    }

    match probe_directory(directory, args) {
        Ok(true) => true,
        Ok(false) => {
            let missing = if args.fast {
                "reflinks."
            } else {
                "deduplication. If it supports reflinks, --fast may work."
            };
            eprintln!(
                "Underlying filesystem for {} does not support {missing}",
                utils::bold(directory.to_string_lossy())
            );
            false
        }
        // Reflinks only need write access to the files, so go on without knowing whether the
        // filesystem supports them. If it doesn't, the files are left unchanged.
        Err(err) if !args.hardlinks && err.kind() == ErrorKind::PermissionDenied => true,
        Err(err) => {
            eprintln!(
                "Cannot create files in directory {}: {err}",
                utils::bold(directory.to_string_lossy())
            );
            false
        }
    }
}

pub fn scandir(index: &mut Index, basedir: &Path, directory: &Path, args: &utils::Args) {
    let pb = ProgressBar::new_spinner();
    if args.quiet || !utils::is_tty() {
        pb.set_draw_target(ProgressDrawTarget::hidden());
    }
    pb.set_style(ProgressStyle::with_template("{spinner:.white} Scanning {pos} files").unwrap());
    scandir_inner(index, basedir, directory, &pb);
    pb.finish();
}

fn scandir_inner(index: &mut Index, basedir: &Path, directory: &Path, pb: &ProgressBar) {
    let listing = directory
        .metadata()
        .and_then(|metadata| Ok((metadata, directory.read_dir()?)));

    let (metadata, iter) = match listing {
        Ok(l) => l,
        Err(err) => {
            pb.suspend(|| eprintln!("Warning: skipping directory {}: {err}", directory.display()));
            return;
        }
    };

    for entry in iter {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                eprintln!("Warning: failed to read directory entry: {err}");
                continue;
            }
        };

        // The file type usually comes with the directory listing, so symlinks and special
        // files are skipped without a stat call. It doesn't follow symlinks, nor does
        // entry.metadata().
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if !file_type.is_dir() && !file_type.is_file() {
            continue;
        }
        let submetadata = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let path = entry.path();

        if file_type.is_dir() && metadata.dev() == submetadata.dev() {
            scandir_inner(index, basedir, &path, pb);
        } else if file_type.is_file() && submetadata.len() > 0 {
            let path = match path.strip_prefix(basedir) {
                Ok(p) => p.to_path_buf(),
                Err(_) => continue,
            };

            let (mtime, ctime) = file_times(&submetadata);

            let record = IdxRecord {
                path,
                size: submetadata.len(),
                mtime,
                ctime,
                inode: (submetadata.dev(), submetadata.ino()),
                nlink: submetadata.nlink(),
                blake3: None,
                xxh3: None,
            };

            index.entry(record.size).or_default().push(record);
            pb.inc(1);
        }
    }
}

fn open_file(path: &Path, failed: &AtomicBool, pb: &ProgressBar) -> Option<fs::File> {
    match fs::File::open(path) {
        Ok(f) => Some(f),
        Err(ref err) if err.kind() == ErrorKind::PermissionDenied => None,
        Err(err) => {
            failed.store(true, Ordering::Relaxed);
            pb.suspend(|| eprintln!("Warning: skipping {}: {err}", path.display()));
            None
        }
    }
}

fn hash_head(path: &Path, failed: &AtomicBool, pb: &ProgressBar) -> Option<u128> {
    let f = open_file(path, failed, pb)?;
    let mut buffer = Vec::with_capacity(HEAD_SIZE as usize);
    if let Err(err) = f.take(HEAD_SIZE).read_to_end(&mut buffer) {
        failed.store(true, Ordering::Relaxed);
        pb.suspend(|| eprintln!("Warning: failed to read {}: {err}", path.display()));
        return None;
    }
    Some(xxh3::xxh3_128(&buffer))
}

fn hash_file(
    record: &mut IdxRecord,
    path: &Path,
    args: &utils::Args,
    failed: &AtomicBool,
    pb: &ProgressBar,
) {
    let f = match open_file(path, failed, pb) {
        Some(f) => f,
        None => return,
    };

    let mut reader = BufReader::with_capacity(4 << 20, f);
    let mut hasher_b3 = blake3::Hasher::new();
    let mut hasher_xx = xxh3::Xxh3::new();

    loop {
        let buffer = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(err) => {
                failed.store(true, Ordering::Relaxed);
                pb.suspend(|| eprintln!("Warning: failed to read {}: {err}", path.display()));
                return;
            }
        };
        let length = buffer.len();
        if length == 0 {
            break;
        }
        hasher_b3.update_rayon(buffer);
        if args.paranoid {
            hasher_xx.update(buffer);
        }
        reader.consume(length);
    }

    record.blake3 = Some(hasher_b3.finalize().into());
    if args.paranoid {
        record.xxh3 = Some(hasher_xx.digest128());
    }
}

pub fn make_file_hashes(
    index: &mut Index,
    directory: &Path,
    indexfile: &IndexFile,
    args: &utils::Args,
) -> bool {
    let failed = AtomicBool::new(false);
    let total = index.values().map(|s| s.len()).sum::<usize>() as u64;

    let pb = ProgressBar::new(total);
    if args.quiet || !utils::is_tty() {
        pb.set_draw_target(ProgressDrawTarget::hidden());
    }
    pb.set_style(
        ProgressStyle::with_template("{pos} / {len} {wide_bar:.white/bright_black}").unwrap(),
    );

    index.par_iter_mut().for_each(|(&size, subindex)| {
        if !args.paranoid {
            for record in subindex.iter_mut() {
                let path = record.path.to_path_buf().into_os_string().into_vec();
                if let Some(filerecord) = indexfile.get(&path)
                    && record.size == filerecord.size
                    && record.mtime == filerecord.mtime
                    && record.ctime == filerecord.ctime
                {
                    record.blake3 = filerecord.hash;
                }
            }
        }

        // Hardlinked names share one inode, so only the first name of each inode is read and the
        // others get its hash. A name added since the last run has no cached hash of its own.
        let mut owners = HashMap::new();
        let first: Vec<usize> = subindex
            .iter()
            .enumerate()
            .map(|(i, r)| *owners.entry(r.inode).or_insert(i))
            .collect();
        for (i, &f) in first.iter().enumerate() {
            if subindex[f].blake3.is_none() {
                subindex[f].blake3 = subindex[i].blake3;
            }
        }

        // Files whose starts differ can't be identical, so only files whose start matches
        // another one are fully hashed. Files with cached hashes are read too, otherwise a new
        // file could not be matched with them.
        let mut needs_hash: Vec<bool> = subindex
            .iter()
            .enumerate()
            .map(|(i, r)| first[i] == i && r.blake3.is_none())
            .collect();
        if size > HEAD_SIZE && needs_hash.contains(&true) {
            let heads: Vec<Option<u128>> = subindex
                .par_iter()
                .enumerate()
                .map(|(i, r)| {
                    (first[i] == i)
                        .then(|| hash_head(&directory.join(&r.path), &failed, &pb))
                        .flatten()
                })
                .collect();
            for (i, needed) in needs_hash.iter_mut().enumerate() {
                *needed &=
                    heads[i].is_some() && heads.iter().filter(|&&h| h == heads[i]).count() > 1;
            }
        }

        subindex
            .par_iter_mut()
            .zip(needs_hash)
            .for_each(|(record, needed)| {
                if needed {
                    hash_file(record, &directory.join(&record.path), args, &failed, &pb);
                }
                pb.inc(1);
            });

        for (i, &f) in first.iter().enumerate() {
            (subindex[i].blake3, subindex[i].xxh3) = (subindex[f].blake3, subindex[f].xxh3);
        }
    });

    pb.finish();
    failed.into_inner()
}

// Use the file that already shares data with the most others as the source. Otherwise those
// others get relinked for nothing and counted as saved. On a tie pick the least fragmented
// one, as every copy inherits the source's layout.
fn choose_source(layouts: &[Option<(u64, u64, usize)>]) -> Option<usize> {
    let sharing = |i: usize| {
        layouts[i].map_or(0, |(d, p, _)| {
            layouts
                .iter()
                .filter(|o| matches!(o, Some((od, op, _)) if (*od, *op) == (d, p)))
                .count()
        })
    };
    let fragments = |i: usize| layouts[i].map_or(usize::MAX, |l| l.2);
    (0..layouts.len())
        .rev()
        .max_by_key(|&i| (sharing(i), Reverse(fragments(i))))
}

fn make_links(linkindex: &mut [IdxRecord], directory: &Path, args: &utils::Args) -> (u64, bool) {
    let mut saved_bytes = 0;
    let mut failed = false;
    let mut linked_names: HashMap<(u64, u64), u64> = HashMap::new();

    let mut extents: Vec<_> = linkindex
        .iter()
        .map(|r| {
            (!args.hardlinks)
                .then(|| utils::extents(&directory.join(&r.path)).ok())
                .flatten()
        })
        .collect();
    let layouts: Vec<_> = linkindex
        .iter()
        .zip(&extents)
        .map(|(r, e)| {
            if args.hardlinks {
                // Names of one inode share its data, so the inode with the most names is kept.
                return Some((r.inode.0, r.inode.1, 1));
            }
            utils::layout(r.inode.0, e.as_ref()?)
        })
        .collect();
    if let Some(best) = choose_source(&layouts) {
        linkindex.swap(0, best);
        extents.swap(0, best);
    }

    let mut src = PathBuf::from(directory);
    src.push(&linkindex[0].path);

    for i in 1..linkindex.len() {
        let mut dest = PathBuf::from(directory);
        dest.push(&linkindex[i].path);

        let record = &linkindex[i];
        let names = linked_names.get(&record.inode).copied().unwrap_or(0);
        // A reflink changes the inode, so all its names are already done. already_linked can't tell
        // in a dry run, because nothing has changed.
        if names > 0 && !args.hardlinks {
            continue;
        }

        if !utils::already_linked(&src, &dest, extents[0].as_ref(), extents[i].as_ref(), args) {
            // An inode replaced by a hardlink is freed only when its last name is gone.
            let freed = if args.hardlinks && names + 1 < record.nlink {
                0
            } else {
                utils::unshared_bytes(&dest, record.size)
            };
            match utils::make_link(&src, &dest, args) {
                Ok(()) => {
                    saved_bytes += freed;
                    linked_names.insert(record.inode, names + 1);

                    if !args.quiet {
                        println!(
                            "{}{} => {} [{}]",
                            directory.to_string_lossy(),
                            utils::bold(linkindex[0].path.to_string_lossy()),
                            utils::bold(record.path.to_string_lossy()),
                            utils::size_to_string(freed)
                        );
                    }
                }
                Err(err) => {
                    failed = true;
                    eprintln!(
                        "Warning: failed to link {} => {}: {err}",
                        src.display(),
                        dest.display()
                    );
                }
            }
        }
    }

    // Linking changes ctime (and mtime for hardlinks), also of files sharing an inode with the
    // linked ones, so refresh the whole group to keep the index from forcing a rehash.
    if !linked_names.is_empty() && !args.dry_run {
        for record in linkindex.iter_mut() {
            if let Ok(metadata) = directory.join(&record.path).metadata() {
                (record.mtime, record.ctime) = file_times(&metadata);
            }
        }
    }

    (saved_bytes, failed)
}

pub fn mainloop(index: &mut Index, directory: &Path, args: &utils::Args) -> (u64, bool) {
    let mut saved_bytes: u64 = 0;
    let mut failed = false;

    for subindex in index.values_mut() {
        subindex.sort_unstable_by_key(|r| (r.blake3, r.xxh3));

        for group in subindex
            .chunk_by_mut(|a, b| a.blake3.is_some() && a.blake3 == b.blake3 && a.xxh3 == b.xxh3)
        {
            if group.len() > 1 {
                let (group_saved, group_failed) = make_links(group, directory, args);
                saved_bytes += group_saved;
                failed |= group_failed;
            }
        }
    }

    (saved_bytes, failed)
}

fn cdb_validate(indexfile: &Path, cdb: &cdb2::CDB) -> bool {
    let mut buf = [0u8; 4];
    let header_ok = fs::File::open(indexfile)
        .and_then(|mut f| f.read_exact(&mut buf))
        .map(|_| u32::from_le_bytes(buf) >= 2048)
        .unwrap_or(false);
    header_ok && cdb.iter().all(|r| r.is_ok())
}

pub fn indexfile_open(
    indexfile: &Path,
    args: &utils::Args,
) -> (Option<cdb2::CDB>, Option<cdb2::CDBWriter>) {
    let cdb_r = match cdb2::CDB::open(indexfile) {
        Ok(cdb) if cdb_validate(indexfile, &cdb) => Some(cdb),
        Ok(_) => {
            eprintln!(
                "Index file {} is corrupted, ignoring cached hashes.",
                utils::bold(indexfile.to_string_lossy())
            );
            None
        }
        Err(e) if e.kind() != ErrorKind::NotFound => {
            eprintln!(
                "Index file {} is corrupted, ignoring cached hashes.",
                utils::bold(indexfile.to_string_lossy())
            );
            None
        }
        Err(_) => None,
    };
    let mut cdb_w = None;

    if !args.dry_run {
        cdb_w = cdb2::CDBWriter::create(indexfile).ok();
        if cdb_w.is_none() {
            eprintln!(
                "Index file {} is not writable.",
                utils::bold(indexfile.to_string_lossy())
            );
        }
    }

    (cdb_r, cdb_w)
}

// The default limit of 4 MiB is too small for a directory with more than 37449 files. 2 GiB is
// enough for about 19 million. Without a limit a corrupted length could crash the program by
// asking for too much memory.
fn indexfile_config() -> impl wincode::config::Config {
    wincode::config::Configuration::default()
        .with_varint_encoding()
        .with_preallocation_size_limit::<{ 2 << 30 }>()
}

pub fn indexfile_get(cdb_r: &cdb2::CDB, directory: &Path) -> IndexFile {
    let directory = match directory.canonicalize() {
        Ok(p) => p.into_os_string().into_vec(),
        Err(err) => {
            eprintln!("Warning: cannot resolve {}: {err}", directory.display());
            return HashMap::new();
        }
    };
    if let Some(data) = cdb_r.get(&directory) {
        match data {
            Ok(bincode_data) => {
                match wincode::config::deserialize::<IndexFile, _>(
                    &bincode_data,
                    indexfile_config(),
                ) {
                    Ok(decoded) => return decoded,
                    Err(_) => {
                        eprintln!("Warning: index file is corrupted, ignoring cached hashes.")
                    }
                }
            }
            Err(err) => eprintln!("Warning: failed to read from index file: {err}"),
        }
    }
    HashMap::new()
}

pub fn indexfile_set(cdb_w: &mut cdb2::CDBWriter, directory: &Path, index: &Index) {
    let mut indexfile: IndexFile = HashMap::new();

    for subindex in index.values() {
        for record in subindex {
            let path = record.path.to_path_buf().into_os_string().into_vec();
            let filerecord = IdxFileRecord {
                size: record.size,
                mtime: record.mtime,
                ctime: record.ctime,
                hash: record.blake3,
            };
            indexfile.insert(path, filerecord);
        }
    }

    let directory = match directory.canonicalize() {
        Ok(p) => p.into_os_string().into_vec(),
        Err(err) => {
            eprintln!(
                "Warning: cannot resolve {}: {err}, index not saved.",
                directory.display()
            );
            return;
        }
    };

    let bincode_data = match wincode::config::serialize(&indexfile, indexfile_config()) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("Warning: failed to serialize index: {err}");
            return;
        }
    };

    if let Err(err) = cdb_w.add(&directory, &bincode_data) {
        eprintln!("Warning: failed to update index: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use argp::FromArgs;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    fn args(flags: &[&str]) -> utils::Args {
        utils::Args::from_args(&["reflicate"], flags).unwrap()
    }

    fn with_tmpdir(test: impl FnOnce(&Path)) {
        let directory = std::env::temp_dir().join(utils::temp_filename("reflicate-test."));
        fs::create_dir(&directory).unwrap();
        test(&directory);
        fs::remove_dir_all(&directory).unwrap();
    }

    fn hashed(directory: &Path, indexfile: &IndexFile, args: &utils::Args) -> Index {
        let mut index = Index::new();
        scandir(&mut index, directory, directory, args);
        make_file_hashes(&mut index, directory, indexfile, args);
        index
    }

    fn record<'a>(index: &'a Index, name: &str) -> &'a IdxRecord {
        let mut records = index.values().flatten();
        records.find(|r| r.path == Path::new(name)).unwrap()
    }

    fn cached(record: &IdxRecord, hash: [u8; 32]) -> IndexFile {
        let filerecord = IdxFileRecord {
            size: record.size,
            mtime: record.mtime,
            ctime: record.ctime,
            hash: Some(hash),
        };
        let path = record.path.clone().into_os_string().into_vec();
        IndexFile::from([(path, filerecord)])
    }

    #[test]
    fn read_only_directory_is_refused_only_for_hardlinks() {
        with_tmpdir(|dir| {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
            assert!(scandir_checks(dir, &args(&[])));
            assert!(scandir_checks(dir, &args(&["--fast"])));
            assert!(!scandir_checks(dir, &args(&["--hardlinks"])));
        });
    }

    #[test]
    fn dry_run_creates_no_named_temp_files() {
        with_tmpdir(|dir| {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
            assert!(probe_directory_named(dir, &args(&["--hardlinks"])).is_err());
            assert!(probe_directory_named(dir, &args(&["--hardlinks", "--dry-run"])).unwrap());
        });
    }

    #[test]
    fn hardlinks_save_space_only_when_the_last_name_is_replaced() {
        with_tmpdir(|dir| {
            let scanned = dir.join("scanned");
            fs::create_dir(&scanned).unwrap();
            // Either file of a pair may become the source, so both have the same kind of links.
            for (name, data, link) in [
                ("a", "same", "a2"),
                ("b", "same", "b2"),
                ("c", "diff", "../c2"),
                ("d", "diff", "../d2"),
            ] {
                fs::write(scanned.join(name), data).unwrap();
                fs::hard_link(scanned.join(name), scanned.join(link)).unwrap();
            }

            for flags in [&["-q", "--hardlinks", "-n"][..], &["-q", "--hardlinks"]] {
                let args = args(flags);
                let mut index = hashed(&scanned, &IndexFile::new(), &args);
                assert_eq!(mainloop(&mut index, &scanned, &args), (4, false));
            }
        });
    }

    #[test]
    fn hardlinks_keep_the_inode_with_the_most_names() {
        with_tmpdir(|dir| {
            fs::write(dir.join("a"), "same").unwrap();
            fs::write(dir.join("b"), "same").unwrap();
            fs::hard_link(dir.join("b"), dir.join("b2")).unwrap();
            let args = args(&["-q", "--hardlinks"]);
            let mut index = hashed(dir, &IndexFile::new(), &args);
            let group = index.get_mut(&4).unwrap();
            group.sort_by(|x, y| x.path.cmp(&y.path));
            let inode = |name: &str| dir.join(name).metadata().unwrap().ino();
            let kept = inode("b");

            assert_eq!(make_links(group, dir, &args), (4, false));

            assert_eq!(["a", "b", "b2"].map(inode), [kept; 3]);
        });
    }

    #[test]
    fn small_files_are_grouped_by_size_and_hashed() {
        with_tmpdir(|dir| {
            fs::create_dir(dir.join("sub")).unwrap();
            fs::write(dir.join("a"), "same").unwrap();
            fs::write(dir.join("sub/b"), "same").unwrap();
            fs::write(dir.join("c"), "diff").unwrap();
            fs::write(dir.join("d"), "longer").unwrap();
            fs::write(dir.join("empty"), "").unwrap();

            let index = hashed(dir, &IndexFile::new(), &args(&["-q"]));

            assert_eq!(index.len(), 2);
            assert_eq!(index[&4].len(), 3);
            assert_eq!(index[&6].len(), 1);
            let same = Some(blake3::hash(b"same").into());
            assert_eq!(record(&index, "a").blake3, same);
            assert_eq!(record(&index, "sub/b").blake3, same);
            assert_eq!(
                record(&index, "c").blake3,
                Some(blake3::hash(b"diff").into())
            );
            assert_eq!(record(&index, "a").xxh3, None);
        });
    }

    #[test]
    fn large_files_are_hashed_only_when_their_starts_match() {
        with_tmpdir(|dir| {
            let data = vec![1; HEAD_SIZE as usize + 1];
            let mut other_end = data.clone();
            *other_end.last_mut().unwrap() = 2;
            let mut other_start = data.clone();
            other_start[0] = 2;
            fs::write(dir.join("data"), &data).unwrap();
            fs::write(dir.join("other_end"), &other_end).unwrap();
            fs::write(dir.join("other_start"), &other_start).unwrap();

            let index = hashed(dir, &IndexFile::new(), &args(&["-q"]));

            let hash = |data: &[u8]| Some(blake3::hash(data).into());
            assert_eq!(record(&index, "data").blake3, hash(&data));
            assert_eq!(record(&index, "other_end").blake3, hash(&other_end));
            assert_eq!(record(&index, "other_start").blake3, None);
        });
    }

    #[test]
    fn read_errors_while_hashing_are_reported() {
        with_tmpdir(|dir| {
            let args = args(&["-q"]);
            let hashing_failed = |size: usize, change: fn(&Path)| {
                for name in ["a", "b"] {
                    fs::write(dir.join(name), vec![1; size]).unwrap();
                }
                let mut index = Index::new();
                scandir(&mut index, dir, dir, &args);
                change(&dir.join("a"));
                make_file_hashes(&mut index, dir, &IndexFile::new(), &args)
            };

            // Larger files go through hash_head first.
            for size in [1, HEAD_SIZE as usize + 1] {
                assert!(!hashing_failed(size, |_| ()));
                assert!(hashing_failed(size, |path| fs::remove_file(path).unwrap()));
                // A directory can be opened like a file, but not read.
                assert!(hashing_failed(size, |path| {
                    fs::remove_file(path).unwrap();
                    fs::create_dir(path).unwrap();
                }));
                fs::remove_dir(dir.join("a")).unwrap();
            }

            // Files without read permission are skipped on purpose.
            assert!(!hashing_failed(1, |path| {
                fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
            }));
        });
    }

    #[test]
    fn hardlinked_names_share_a_cached_hash() {
        with_tmpdir(|dir| {
            fs::write(dir.join("a"), "data").unwrap();
            fs::hard_link(dir.join("a"), dir.join("b")).unwrap();
            let args = args(&["-q"]);
            let index = hashed(dir, &IndexFile::new(), &args);

            // Not the real hash, so it shows up only if neither name was read again.
            for name in ["a", "b"] {
                let index = hashed(dir, &cached(record(&index, name), [7; 32]), &args);
                assert_eq!(record(&index, "a").blake3, Some([7; 32]));
                assert_eq!(record(&index, "b").blake3, Some([7; 32]));
            }
        });
    }

    #[test]
    fn cached_hash_is_ignored_when_stale_or_paranoid() {
        with_tmpdir(|dir| {
            fs::write(dir.join("a"), "data").unwrap();
            let real = Some(blake3::hash(b"data").into());
            let quiet = args(&["-q"]);
            let index = hashed(dir, &IndexFile::new(), &quiet);
            let cache = || cached(record(&index, "a"), [7; 32]);

            let changes: [fn(&mut IdxFileRecord); 3] =
                [|r| r.size += 1, |r| r.mtime += 1, |r| r.ctime += 1];
            for change in changes {
                let mut stale = cache();
                stale.values_mut().for_each(change);
                assert_eq!(record(&hashed(dir, &stale, &quiet), "a").blake3, real);
            }

            let index = hashed(dir, &cache(), &args(&["-q", "-p"]));
            assert_eq!(record(&index, "a").blake3, real);
            assert_eq!(record(&index, "a").xxh3, Some(xxh3::xxh3_128(b"data")));
        });
    }

    #[test]
    fn index_file_round_trip() {
        with_tmpdir(|dir| {
            let data = dir.join("data");
            let unhashed = OsStr::from_bytes(b"not-utf8-\xff");
            fs::create_dir(&data).unwrap();
            fs::write(data.join("a"), "data").unwrap();
            fs::write(data.join(unhashed), "longer data").unwrap();
            let args = args(&["-q"]);
            let mut index = hashed(&data, &IndexFile::new(), &args);
            index.get_mut(&11).unwrap()[0].blake3 = None;

            let path = dir.join("index.cdb");
            let (cdb_r, cdb_w) = indexfile_open(&path, &args);
            assert!(cdb_r.is_none());
            let mut cdb_w = cdb_w.unwrap();
            indexfile_set(&mut cdb_w, &data, &index);
            cdb_w.finish().unwrap();

            let cdb_r = indexfile_open(&path, &args).0.unwrap();
            let indexfile = indexfile_get(&cdb_r, &data);
            assert_eq!(indexfile.len(), 2);
            for r in index.values().flatten() {
                let read = &indexfile[r.path.as_os_str().as_bytes()];
                assert_eq!(
                    (read.size, read.mtime, read.ctime, read.hash),
                    (r.size, r.mtime, r.ctime, r.blake3)
                );
            }
            assert!(indexfile_get(&cdb_r, dir).is_empty());
        });
    }

    #[test]
    fn index_file_holds_many_files() {
        with_tmpdir(|dir| {
            let args = args(&["-q"]);
            let records = (0..100_000).map(|i| IdxRecord {
                path: PathBuf::from(i.to_string()),
                size: 1,
                mtime: 0,
                ctime: 0,
                inode: (0, i),
                nlink: 1,
                blake3: Some([0; 32]),
                xxh3: None,
            });
            let index = Index::from([(1, records.collect())]);

            let path = dir.join("index.cdb");
            let mut cdb_w = indexfile_open(&path, &args).1.unwrap();
            indexfile_set(&mut cdb_w, dir, &index);
            cdb_w.finish().unwrap();

            let cdb_r = indexfile_open(&path, &args).0.unwrap();
            assert_eq!(indexfile_get(&cdb_r, dir).len(), 100_000);
        });
    }

    #[test]
    fn source_shares_data_with_the_most_files() {
        let layouts = [Some((1, 10, 1)), Some((1, 20, 5)), Some((1, 20, 5))];
        assert_eq!(choose_source(&layouts), Some(1));
        // The same address on another device is different data.
        let layouts = [Some((1, 10, 5)), Some((2, 10, 5)), Some((1, 20, 1))];
        assert_eq!(choose_source(&layouts), Some(2));
    }

    #[test]
    fn source_is_the_least_fragmented_on_ties() {
        let layouts = [None, Some((1, 10, 3)), Some((1, 20, 2)), Some((1, 30, 2))];
        assert_eq!(choose_source(&layouts), Some(2));
        assert_eq!(choose_source(&[None, None]), Some(0));
    }
}
