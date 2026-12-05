use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    os::windows::{ffi::OsStrExt, fs::MetadataExt, io::AsRawHandle},
    path::{Path, PathBuf},
    ptr,
};

use windows_sys::Win32::{
    Foundation::{GetLastError, SetLastError},
    Storage::FileSystem::GetCompressedFileSizeW,
    System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_SPARSE},
};

use crate::pack::{self, Packed};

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
    pub bytes: u64,
    pub errors: Vec<String>,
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
    let mut stats = Stats::default();
    for path in packaged_files(root)? {
        let metadata = fs::metadata(&path)?;
        if is_packed(&path)? {
            stats.packed += 1;
            stats.saved += metadata.len().saturating_sub(size_on_disk(&path)?);
        } else if metadata.len() >= 256 * 1024 && !optional_skin(root, &path, ignored) {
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
    progress: impl Fn(usize, usize),
) -> io::Result<Converted> {
    let files = packaged_files(root)?;
    let total = files.len();
    let mut result = Converted::default();
    for (index, path) in files.into_iter().enumerate() {
        let outcome = match operation {
            Operation::Compress if optional_skin(root, &path, ignored) => Ok(None),
            Operation::Compress => pack_file(&path, false),
            Operation::Recompress => pack_file(&path, true),
            Operation::Decompress => unpack_file(&path),
        };
        match outcome {
            Ok(Some(bytes)) => {
                result.files += 1;
                result.bytes += bytes;
            }
            Ok(None) => result.skipped += 1,
            Err(e) => result.errors.push(format!("{} — {e}", path.display())),
        }
        progress(index + 1, total);
    }
    Ok(result)
}

fn pack_file(path: &Path, recompress: bool) -> io::Result<Option<u64>> {
    let mut original = File::open(path)?;
    let logical = original.metadata()?.len();
    if logical < 256 * 1024 || pack::has_header(&mut original)? != recompress {
        return Ok(None);
    }
    if !recompress {
        let mut tag = [0; 4];
        original.seek(SeekFrom::Start(0))?;
        original.read_exact(&mut tag)?;
        if tag != [0xc1, 0x83, 0x2a, 0x9e] {
            return Ok(None);
        }
        original.seek(SeekFrom::Start(0))?;
    }
    let before = size_on_disk(path)?;
    let mut temporary = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    let encoded = if recompress {
        let mut decoded = Packed::open(&mut original)?;
        pack::write(&mut decoded, &mut temporary, logical, |block| {
            lz4::block::compress(
                block,
                Some(lz4::block::CompressionMode::HIGHCOMPRESSION(9)),
                false,
            )
        })?
    } else {
        pack::write(&mut original, &mut temporary, logical, |block| {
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
    drop(original);
    temporary.persist(path).map_err(|e| e.error)?;
    Ok(Some(before - after))
}

fn unpack_file(path: &Path) -> io::Result<Option<u64>> {
    let mut original = File::open(path)?;
    if !pack::has_header(&mut original)? {
        return Ok(None);
    }
    let mut reader = Packed::open(original)?;
    let mut temporary = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    if io::copy(&mut reader, &mut temporary)? != reader.len() {
        return Err(error("Decoded output has the wrong length."));
    }
    temporary.as_file().sync_all()?;
    drop(reader);
    temporary.persist(path).map_err(|e| e.error)?;
    Ok(Some(0))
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
        let fixture = directory.path().join("test.upk");
        let data = [vec![0xc1, 0x83, 0x2a, 0x9e], vec![7; 2 * 1024 * 1024]].concat();
        fs::write(&fixture, &data).unwrap();
        assert!(pack_file(&fixture, false).unwrap().unwrap() > 0);
        assert!(pack_file(&fixture, false).unwrap().is_none());
        assert_eq!(fs::metadata(&fixture).unwrap().len(), data.len() as u64);
        assert!(unpack_file(&fixture).unwrap().is_some());
        assert_eq!(fs::read(&fixture).unwrap(), data);
    }

    #[test]
    fn recompression_keeps_only_smaller_verified_packages() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = directory.path().join("test.upk");
        let data = [vec![0xc1, 0x83, 0x2a, 0x9e], vec![7; 2 * 1024 * 1024]].concat();
        fs::write(&fixture, &data).unwrap();
        assert!(pack_file(&fixture, true).unwrap().is_none());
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

        assert!(pack_file(&fixture, true).unwrap().unwrap() > 0);
        assert!(pack_file(&fixture, true).unwrap().is_none());
        assert!(unpack_file(&fixture).unwrap().is_some());
        assert_eq!(fs::read(&fixture).unwrap(), data);
    }

    #[test]
    #[ignore = "requires an isolated KF2 install for runtime verification"]
    fn prepare_runtime_test() {
        let root = runtime_fixture();
        crate::cleaner::patch(&root).unwrap();
        let mut saved = 0;
        for relative in RUNTIME_ASSETS {
            let path = root.join(relative);
            saved += pack_file(&path, false).unwrap().unwrap();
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
