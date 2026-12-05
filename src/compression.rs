use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    ptr,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::{
    Foundation::{FILETIME, GetLastError, SetLastError},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        GetCompressedFileSizeW, GetFileInformationByHandle,
    },
    System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_SPARSE},
};

use crate::pack::{self, Packed};

const MIN_PACKAGE_SIZE: u64 = 256 * 1024;
const FAST_JOURNAL: &str = ".kf2cleaner-lz4.jsonl";
const HC9_JOURNAL: &str = ".kf2cleaner-hc9.jsonl";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Compress,
    Recompress,
    Decompress,
}

#[derive(Default, Debug)]
pub struct Stats {
    pub packed: usize,
    pub eligible: usize,
    pub saved: u64,
}

#[derive(Default, Debug)]
pub struct Converted {
    pub files: usize,
    pub skipped: usize,
    pub already_checked: usize,
    pub bytes: u64,
    pub errors: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum PackageResult {
    Converted(u64),
    Skipped,
    AlreadyChecked,
}

impl Converted {
    fn record(&mut self, path: &Path, outcome: io::Result<PackageResult>) {
        match outcome {
            Ok(PackageResult::Converted(bytes)) => {
                self.files += 1;
                self.bytes += bytes;
            }
            Ok(PackageResult::Skipped) => self.skipped += 1,
            Ok(PackageResult::AlreadyChecked) => self.already_checked += 1,
            Err(error) => self.errors.push(format!("{} — {error}", path.display())),
        }
    }

    fn completed(&self) -> usize {
        self.files + self.skipped + self.already_checked + self.errors.len()
    }
}

#[derive(Deserialize, Serialize, PartialEq, Eq, Hash)]
struct PackageVersion {
    volume: u32,
    file_id: u64,
    created: u64,
    modified: u64,
    length: u64,
}

impl PackageVersion {
    fn read(file: &File) -> io::Result<Self> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let combine = |high, low| (u64::from(high) << 32) | u64::from(low);
        let time = |value: FILETIME| combine(value.dwHighDateTime, value.dwLowDateTime);
        Ok(Self {
            volume: info.dwVolumeSerialNumber,
            file_id: combine(info.nFileIndexHigh, info.nFileIndexLow),
            created: time(info.ftCreationTime),
            modified: time(info.ftLastWriteTime),
            length: combine(info.nFileSizeHigh, info.nFileSizeLow),
        })
    }
}

struct CompressionJournal {
    completed: HashSet<PackageVersion>,
    file: Mutex<File>,
}

impl CompressionJournal {
    fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let completed = Self::read_completed(&file)?;
        Ok(Self {
            completed,
            file: Mutex::new(file),
        })
    }

    fn load(path: &Path) -> io::Result<HashSet<PackageVersion>> {
        match OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(file) => Self::read_completed(&file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(HashSet::new()),
            Err(error) => Err(error),
        }
    }

    fn read_completed(file: &File) -> io::Result<HashSet<PackageVersion>> {
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(error("The compression journal must be an ordinary file."));
        }
        let mut completed = HashSet::new();
        for line in BufReader::new(file).split(b'\n') {
            if let Ok(version) = serde_json::from_slice(&line?) {
                completed.insert(version);
            }
        }
        Ok(completed)
    }

    fn record(&self, version: &PackageVersion) -> io::Result<()> {
        // Start on a new line even if an interrupted write left a partial record.
        let mut line = vec![b'\n'];
        serde_json::to_writer(&mut line, version)?;
        line.push(b'\n');
        self.file.lock().unwrap().write_all(&line)
    }
}

fn error(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn packaged_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let cooked = root.join("KFGame").join("BrewedPC");
    let mut directories = vec![cooked.join("Packages"), cooked.join("Maps")];
    let mut files = Vec::new();
    while let Some(directory) = directories.pop() {
        let metadata = fs::symlink_metadata(&directory)?;
        if !metadata.is_dir()
            || metadata.file_attributes() & 0x400 != 0
            || directory.canonicalize()? != directory
        {
            return Err(error(format!(
                "Asset directory is redirected: {}",
                directory.display()
            )));
        }
        for item in fs::read_dir(directory)? {
            let item = item?;
            let metadata = item.metadata()?;
            if metadata.file_attributes() & 0x400 != 0 {
                continue;
            }
            if metadata.is_dir() {
                directories.push(item.path());
            } else if metadata.is_file() {
                let path = item.path();
                if path.extension().is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("upk") || ext.eq_ignore_ascii_case("kfm")
                }) {
                    files.push(path);
                }
            }
        }
    }
    files.sort();
    Ok(files)
}

fn optional_skin(root: &Path, path: &Path, ignored: &HashSet<String>) -> bool {
    path.strip_prefix(root).ok().is_some_and(|path| {
        ignored.contains(
            &path
                .to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase(),
        )
    })
}

pub fn scan(root: &Path, ignored: &HashSet<String>) -> io::Result<Stats> {
    let checked = CompressionJournal::load(&root.join(FAST_JOURNAL))?;
    let mut stats = Stats::default();
    for path in packaged_files(root)? {
        let mut file = File::open(&path)?;
        let length = file.metadata()?.len();
        if pack::has_header(&mut file)? {
            stats.packed += 1;
            stats.saved += length.saturating_sub(size_on_disk(&path)?);
        } else if length >= MIN_PACKAGE_SIZE
            && !optional_skin(root, &path, ignored)
            && (checked.is_empty() || !checked.contains(&PackageVersion::read(&file)?))
        {
            stats.eligible += 1;
        }
    }
    Ok(stats)
}

pub fn contains_packed(root: &Path) -> io::Result<bool> {
    for path in packaged_files(root)? {
        if is_packed(&path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

// Packed files are normally sparse. Still recognize one if a copy operation
// expanded it into a regular file, so recovery continues to work.
fn is_packed(path: &Path) -> io::Result<bool> {
    pack::has_header(&mut File::open(path)?)
}

fn size_on_disk(path: &Path) -> io::Result<u64> {
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut high = 0;
    let low = unsafe {
        SetLastError(0);
        GetCompressedFileSizeW(path.as_ptr(), &mut high)
    };
    if low == u32::MAX && unsafe { GetLastError() } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((u64::from(high) << 32) | u64::from(low))
}

fn sparse(file: &File) -> io::Result<()> {
    let mut transferred = 0;
    if unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            ptr::null(),
            0,
            ptr::null_mut(),
            0,
            &mut transferred,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn convert(
    root: &Path,
    operation: Operation,
    ignored: &HashSet<String>,
    progress: impl Fn(usize, usize) + Sync,
) -> io::Result<Converted> {
    let files = packaged_files(root)?;
    let fast_journal = match operation {
        Operation::Compress => Some(CompressionJournal::open(&root.join(FAST_JOURNAL))?),
        Operation::Recompress => {
            let journal = CompressionJournal::open(&root.join(HC9_JOURNAL))?;
            return Ok(recompress_packages(&files, &journal, progress));
        }
        Operation::Decompress => None,
    };

    let total = files.len();
    let mut result = Converted::default();
    for path in files {
        let outcome = match &fast_journal {
            Some(_) if optional_skin(root, &path, ignored) => Ok(PackageResult::Skipped),
            Some(journal) => pack_file(&path, journal, false),
            None => unpack_file(&path),
        };
        result.record(&path, outcome);
        progress(result.completed(), total);
    }
    Ok(result)
}

fn recompress_packages(
    files: &[PathBuf],
    journal: &CompressionJournal,
    progress: impl Fn(usize, usize) + Sync,
) -> Converted {
    // Use one worker per available logical processor when enough packages are queued.
    let workers = thread::available_parallelism()
        .map_or(1, usize::from)
        .min(files.len());
    let next = AtomicUsize::new(0);
    let result = Mutex::new(Converted::default());
    let work = || {
        while let Some(path) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            let outcome = pack_file(path, journal, true);
            let mut result = result.lock().unwrap();
            result.record(path, outcome);
            progress(result.completed(), files.len());
        }
    };

    thread::scope(|scope| {
        for _ in 1..workers {
            if thread::Builder::new().spawn_scoped(scope, work).is_err() {
                break;
            }
        }
        work();
    });
    result.into_inner().unwrap()
}

fn pack_file(
    path: &Path,
    journal: &CompressionJournal,
    recompress: bool,
) -> io::Result<PackageResult> {
    let mut original = File::open(path)?;
    let logical = original.metadata()?.len();
    if logical < MIN_PACKAGE_SIZE || pack::has_header(&mut original)? != recompress {
        return Ok(PackageResult::Skipped);
    }
    let version = PackageVersion::read(&original)?;
    if journal.completed.contains(&version) {
        return Ok(PackageResult::AlreadyChecked);
    }

    if !recompress {
        let mut tag = [0; 4];
        original.seek(SeekFrom::Start(0))?;
        original.read_exact(&mut tag)?;
        if tag != [0xc1, 0x83, 0x2a, 0x9e] {
            journal.record(&version)?;
            return Ok(PackageResult::Skipped);
        }
        original.seek(SeekFrom::Start(0))?;
    }

    let Some((temporary, saved)) = prepare_replacement(path, &mut original, logical, recompress)?
    else {
        journal.record(&version)?;
        return Ok(PackageResult::Skipped);
    };

    let temporary = temporary.into_temp_path();
    if recompress {
        // A same-volume rename preserves identity. Record the verified replacement before the swap.
        journal.record(&PackageVersion::read(&File::open(&temporary)?)?)?;
    }
    drop(original);
    temporary.persist(path).map_err(|e| e.error)?;
    Ok(PackageResult::Converted(saved))
}

fn prepare_replacement(
    path: &Path,
    original: &mut File,
    logical: u64,
    recompress: bool,
) -> io::Result<Option<(tempfile::NamedTempFile, u64)>> {
    let before = size_on_disk(path)?;
    let mut temporary = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    let encoded = if recompress {
        let mut decoded = Packed::open(original)?;
        pack::write(&mut decoded, &mut temporary, logical, |block| {
            lz4::block::compress(
                block,
                Some(lz4::block::CompressionMode::HIGHCOMPRESSION(9)),
                false,
            )
        })?
    } else {
        pack::write(original, &mut temporary, logical, |block| {
            Ok(lz4_flex::block::compress(block))
        })?
    };
    if encoded >= logical || encoded >= before || (!recompress && before - encoded <= 65_536) {
        return Ok(None);
    }
    sparse(temporary.as_file())?;
    temporary.as_file().set_len(logical)?;
    temporary.as_file().sync_all()?;
    let after = size_on_disk(temporary.path())?;
    if after >= before {
        return Ok(None);
    }

    // Decode and validate the entire replacement while the original is intact.
    let mut verify = Packed::open(temporary.as_file_mut())?;
    if io::copy(&mut verify, &mut io::sink())? != logical {
        return Err(error("Compressed output could not be verified."));
    }
    Ok(Some((temporary, before - after)))
}

fn unpack_file(path: &Path) -> io::Result<PackageResult> {
    let mut original = File::open(path)?;
    if !pack::has_header(&mut original)? {
        return Ok(PackageResult::Skipped);
    }
    let mut reader = Packed::open(original)?;
    let mut temporary = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    if io::copy(&mut reader, &mut temporary)? != reader.len() {
        return Err(error("Decoded output has the wrong length."));
    }
    temporary.as_file().sync_all()?;
    drop(reader);
    temporary.persist(path).map_err(|e| e.error)?;
    Ok(PackageResult::Converted(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNTIME_ASSETS: [&str; 5] = [
        "KFGame/BrewedPC/Maps/KFMainMenu.kfm",
        "KFGame/BrewedPC/Maps/Biolapse/KF-Biolapse.kfm",
        "KFGame/BrewedPC/Maps/Biolapse/LIGHTS_Biolapse.kfm",
        "KFGame/BrewedPC/Packages/Environment/ENV_Paris/ENV_Paris_MESH.upk",
        "KFGame/BrewedPC/Packages/Environment/ENV_BioticsLab/ENV_BioticsLab_TEX.upk",
    ];

    fn runtime_fixture() -> PathBuf {
        let root = PathBuf::from(std::env::var_os("KF2CLEANER_LZ4_TEST_ROOT").unwrap());
        assert_eq!(root.file_name().unwrap(), "game");
        assert!(
            root.parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("kf2-lz4-test-")
        );
        root
    }

    #[test]
    fn sparse_round_trip_restores_the_original_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let journal = CompressionJournal::open(&directory.path().join(FAST_JOURNAL)).unwrap();
        let fixture = directory.path().join("test.upk");
        let data = [vec![0xc1, 0x83, 0x2a, 0x9e], vec![7; 2 * 1024 * 1024]].concat();
        fs::write(&fixture, &data).unwrap();
        assert!(
            matches!(pack_file(&fixture, &journal, false).unwrap(), PackageResult::Converted(bytes) if bytes > 0)
        );
        assert_eq!(
            pack_file(&fixture, &journal, false).unwrap(),
            PackageResult::Skipped
        );
        assert_eq!(fs::metadata(&fixture).unwrap().len(), data.len() as u64);
        assert_eq!(unpack_file(&fixture).unwrap(), PackageResult::Converted(0));
        assert_eq!(fs::read(&fixture).unwrap(), data);
    }

    #[test]
    fn fast_pass_only_counts_unchecked_packages_as_eligible() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let cooked = root.join("KFGame").join("BrewedPC");
        let packages = cooked.join("Packages");
        fs::create_dir_all(&packages).unwrap();
        fs::create_dir_all(cooked.join("Maps")).unwrap();

        let random_package = packages.join("random.upk");
        let unsupported = packages.join("unsupported.upk");
        let mut data = vec![0; MIN_PACKAGE_SIZE as usize];
        let mut state = 0x1234_5678_u32;
        for byte in &mut data {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = state as u8;
        }
        data[..4].copy_from_slice(&[0xc1, 0x83, 0x2a, 0x9e]);
        fs::write(&random_package, &data).unwrap();
        fs::write(&unsupported, vec![7; data.len()]).unwrap();

        let ignored = HashSet::new();
        assert_eq!(scan(&root, &ignored).unwrap().eligible, 2);
        assert!(!root.join(FAST_JOURNAL).exists());
        let first = convert(&root, Operation::Compress, &ignored, |_, _| {}).unwrap();
        assert!(first.errors.is_empty(), "{:?}", first.errors);
        assert_eq!((first.files, first.skipped), (0, 2));
        assert_eq!(scan(&root, &ignored).unwrap().eligible, 0);

        let second = convert(&root, Operation::Compress, &ignored, |_, _| {}).unwrap();
        assert_eq!(second.already_checked, 2);
        assert!(second.errors.is_empty());
        assert_eq!(fs::read(&random_package).unwrap(), data);

        data[4..].fill(7);
        data.push(7);
        fs::write(&random_package, &data).unwrap();
        assert_eq!(scan(&root, &ignored).unwrap().eligible, 1);
        let updated = convert(&root, Operation::Compress, &ignored, |_, _| {}).unwrap();
        assert_eq!((updated.files, updated.already_checked), (1, 1));
        assert!(updated.errors.is_empty());
        let stats = scan(&root, &ignored).unwrap();
        assert_eq!((stats.eligible, stats.packed), (0, 1));
    }

    #[test]
    fn recompression_resumes_and_keeps_only_smaller_verified_packages() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = directory.path().join("test.upk");
        let data = [vec![0xc1, 0x83, 0x2a, 0x9e], vec![7; 2 * 1024 * 1024]].concat();
        let mut file = File::create(&fixture).unwrap();
        let mut first_block = true;
        pack::write(&mut &data[..], &mut file, data.len() as u64, |block| {
            Ok(if std::mem::take(&mut first_block) {
                lz4_flex::block::compress(block)
            } else {
                block.to_vec()
            })
        })
        .unwrap();
        sparse(&file).unwrap();
        file.set_len(data.len() as u64).unwrap();
        drop(file);

        let uncompressed = directory.path().join("plain.upk");
        fs::write(&uncompressed, &data).unwrap();
        let files = [fixture.clone(), uncompressed.clone()];
        let journal_path = directory.path().join("hc9.jsonl");
        let journal = CompressionJournal::open(&journal_path).unwrap();
        let progress = Mutex::new(Vec::new());
        let changed = recompress_packages(&files, &journal, |done, total| {
            progress.lock().unwrap().push((done, total));
        });
        assert_eq!((changed.files, changed.skipped), (1, 1));
        assert!(changed.bytes > 0);
        assert!(changed.errors.is_empty());
        assert_eq!(progress.into_inner().unwrap(), [(1, 2), (2, 2)]);
        drop(journal);
        let journal = CompressionJournal::open(&journal_path).unwrap();
        let resumed = recompress_packages(&files, &journal, |_, _| {});
        assert_eq!(
            (resumed.files, resumed.skipped, resumed.already_checked),
            (0, 1, 1)
        );
        assert!(resumed.errors.is_empty(), "{:?}", resumed.errors);

        let fresh_path = directory.path().join("fresh.jsonl");
        fs::write(&fresh_path, b"{\"volume\":").unwrap();
        let fresh = CompressionJournal::open(&fresh_path).unwrap();
        assert_eq!(
            pack_file(&fixture, &fresh, true).unwrap(),
            PackageResult::Skipped
        );
        drop(fresh);
        let fresh = CompressionJournal::open(&fresh_path).unwrap();
        assert_eq!(
            pack_file(&fixture, &fresh, true).unwrap(),
            PackageResult::AlreadyChecked
        );

        assert_eq!(fs::read(uncompressed).unwrap(), data);
        assert_eq!(unpack_file(&fixture).unwrap(), PackageResult::Converted(0));
        assert_eq!(fs::read(&fixture).unwrap(), data);
        let fast = CompressionJournal::open(&directory.path().join(FAST_JOURNAL)).unwrap();
        assert!(matches!(
            pack_file(&fixture, &fast, false).unwrap(),
            PackageResult::Converted(_)
        ));
        assert_ne!(
            pack_file(&fixture, &journal, true).unwrap(),
            PackageResult::AlreadyChecked
        );
    }

    #[test]
    #[ignore = "requires an isolated KF2 install for runtime verification"]
    fn prepare_runtime_test() {
        let root = runtime_fixture();
        crate::cleaner::patch(&root).unwrap();
        let journal = CompressionJournal::open(&root.join(FAST_JOURNAL)).unwrap();
        let mut saved = 0;
        for relative in RUNTIME_ASSETS {
            let path = root.join(relative);
            let PackageResult::Converted(bytes) = pack_file(&path, &journal, false).unwrap() else {
                panic!("Fixture package was not compressed");
            };
            saved += bytes;
            assert!(is_packed(&path).unwrap());
        }
        assert!(crate::cleaner::restore(&root).is_err());
        println!("Runtime fixture compression saved {saved} bytes across five packages.");
    }

    #[test]
    #[ignore = "requires a compressed KF2 audit copy"]
    fn restore_runtime_test() {
        let root = runtime_fixture();
        let restored =
            crate::cleaner::convert_assets(&root, Operation::Decompress, |_, _| {}).unwrap();
        assert!(restored.errors.is_empty(), "{:?}", restored.errors);
        assert_eq!(restored.files, RUNTIME_ASSETS.len());
        crate::cleaner::restore(&root).unwrap();
    }
}
