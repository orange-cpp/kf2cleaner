use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    mem::size_of,
    os::windows::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use windows_sys::Win32::{
    Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
    System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    },
};

use crate::{compression, pe};

const STOCK_SHA: &str = "77ab9c2cf43aeaa3038274fff3822064815a3ea02a1b3c81870cdc12a885c994";
const PREVIOUS_RUNTIME_HASHES: [&str; 10] = [
    "d3abf526dbf98f4f66b396a3d2176ea5fad5ca112ddc6d2f7e382ee99a8f7215",
    "8d0b42982c2283bc229f98b581e4178b3c11099e96c822b1e108a65c4cfdca29",
    "fc623f98552d9eda9b9a38b7f8a1c76edb29caa7671f3a2abf761e373fd88414",
    "84dee875f8736c381b0d1fee84ccf859d58465a9dad0ef2d94286a4df7b5c89b",
    "1227a78beb12dcc319cdc246a8ba3fc725cef996b4d17949bd50ca69220eb996",
    "dc5ef75a7093cb493b40e6c9781e53774e223f34446ba9f2878d8631cf476a45",
    "7ddcf417ca6dc9dcf7b91d1372d47ff7052cdf144a4cb875112dce06b48aea77",
    "505d57c5c534781e7c1a19c2af7909b2778dff76693998a417eb386457477ad6",
    "d19791469a08c03d01d2157d8581d7d683780827d56068248fd7d27666ec93fa",
    "a2fa57e1cabe4a001927c7cd1b1f7e013ffb0573a0b9b6ac217980b978664a26",
];
const BACKUP: &str = "KFGame.exe.kf2cleaner-original";
const RUNTIME: &[u8] = include_bytes!("../runtime/target/release/kf2_cleaner_runtime.dll");
const ASSETS: &str = include_str!("../data/tested-assets.json");
const TESTED_ASSET_COUNT: usize = 456;
const TESTED_ASSET_BYTES: u64 = 27_554_841_733;
// Some multiplayer maps require this stock package during the connection.
const DOSH_VAULT_MATERIAL: &str =
    "KFGame/BrewedPC/Packages/Characters/Cosmetics/CHR_DoshVault03_MAT.upk";

#[derive(Deserialize)]
struct Asset {
    path: String,
    bytes: u64,
    sha256: String,
}

#[derive(Default, Debug)]
pub struct Scan {
    pub patched: bool,
    pub upgrade_available: bool,
    pub backup: bool,
    pub supported: bool,
    pub files: usize,
    pub bytes: u64,
    pub missing: usize,
    pub changed: usize,
    pub compression: compression::Stats,
}

#[derive(Default, Debug)]
pub struct Removed {
    pub files: usize,
    pub bytes: u64,
    pub skipped: usize,
    pub failures: Vec<String>,
}

fn error(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn assets() -> io::Result<Vec<Asset>> {
    let list: Vec<Asset> = serde_json::from_str(ASSETS).map_err(io::Error::other)?;
    if list.len() != TESTED_ASSET_COUNT
        || list.iter().map(|asset| asset.bytes).sum::<u64>() != TESTED_ASSET_BYTES
        || list
            .iter()
            .any(|asset| asset.path.eq_ignore_ascii_case(DOSH_VAULT_MATERIAL))
    {
        return Err(error("The embedded asset manifest failed validation."));
    }
    Ok(list)
}

fn sha_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn sha_file(path: &Path) -> io::Result<String> {
    let mut sha = Sha256::new();
    io::copy(&mut File::open(path)?, &mut sha)?;
    Ok(format!("{:x}", sha.finalize()))
}

struct Install {
    root: PathBuf,
    exe: PathBuf,
    backup: PathBuf,
    runtime: PathBuf,
}

impl Install {
    fn open(root: &Path) -> io::Result<Self> {
        let root = root.canonicalize()?;
        let directory = root.join("Binaries").join("Win64");
        if !directory.canonicalize()?.starts_with(&root) {
            return Err(error(
                "The binaries directory points outside the selected installation.",
            ));
        }
        let exe = directory.join("KFGame.exe");
        let metadata = fs::symlink_metadata(&exe)?;
        if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0 {
            return Err(error("KFGame.exe must be an ordinary file."));
        }
        Ok(Self {
            root,
            exe,
            backup: directory.join(BACKUP),
            runtime: directory.join(pe::RUNTIME_DLL),
        })
    }

    fn lock(&self) -> io::Result<File> {
        ensure_game_closed()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.exe.with_file_name(".kf2cleaner.lock"))?;
        lock.try_lock()
            .map_err(|e| error(format!("Another cleaner operation is running ({e}).")))?;
        Ok(lock)
    }

    fn asset_path(&self, asset: &Asset) -> io::Result<Option<PathBuf>> {
        let relative = Path::new(&asset.path);
        let allowed = asset
            .path
            .starts_with("KFGame/BrewedPC/Packages/Weapons/Skins/")
            || asset
                .path
                .starts_with("KFGame/BrewedPC/Packages/Characters/Cosmetics/");
        if !allowed
            || relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            || relative
                .extension()
                .is_none_or(|ext| !ext.eq_ignore_ascii_case("upk"))
        {
            return Err(error("The manifest includes an unexpected asset path."));
        }
        let path = self.root.join(relative);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if !metadata.is_file()
            || metadata.file_attributes() & 0x400 != 0
            || path.canonicalize()? != path
        {
            return Err(error(format!("Asset path is redirected: {}", asset.path)));
        }
        Ok(Some(path))
    }

    fn original(&self) -> io::Result<Vec<u8>> {
        let backup = read_regular(&self.backup)?;
        if sha_bytes(&backup) != STOCK_SHA {
            return Err(error(
                "The backup does not match the original Steam v1150 executable.",
            ));
        }
        Ok(backup)
    }

    fn patched(&self, current: &[u8]) -> io::Result<bool> {
        if !self.matches_patch(current)? {
            return Ok(false);
        }
        let runtime = read_regular(&self.runtime)?;
        Ok(runtime == RUNTIME)
    }

    fn matches_patch(&self, current: &[u8]) -> io::Result<bool> {
        Ok(self.backup.exists()
            && self.runtime.exists()
            && pe::patch(&self.original()?)? == current)
    }

    fn upgrade_available(&self, current: &[u8]) -> io::Result<bool> {
        Ok(self.matches_patch(current)?
            && PREVIOUS_RUNTIME_HASHES.contains(&sha_file(&self.runtime)?.as_str()))
    }
}

fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0 {
        return Err(error(format!(
            "Expected an ordinary file at {}",
            path.display()
        )));
    }
    fs::read(path)
}

fn write_atomic(path: &Path, contents: &[u8], replace: bool) -> io::Result<()> {
    let folder = path
        .parent()
        .ok_or_else(|| error("Missing output folder."))?;
    let mut temporary = tempfile::NamedTempFile::new_in(folder)?;
    temporary.write_all(contents)?;
    temporary.as_file().sync_all()?;
    if replace {
        temporary.persist(path).map_err(|e| e.error)?;
    } else {
        temporary.persist_noclobber(path).map_err(|e| e.error)?;
    }
    Ok(())
}

pub fn scan(root: &Path) -> io::Result<Scan> {
    let install = Install::open(root)?;
    let executable = read_regular(&install.exe)?;
    let patched = install.patched(&executable)?;
    let upgrade_available = !patched && install.upgrade_available(&executable)?;
    let mut report = Scan {
        supported: patched || upgrade_available || sha_bytes(&executable) == STOCK_SHA,
        patched,
        upgrade_available,
        backup: install.backup.exists() && install.original().is_ok(),
        ..Scan::default()
    };
    let list = assets()?;
    for asset in &list {
        match install.asset_path(asset) {
            Ok(Some(path)) if fs::metadata(&path)?.len() == asset.bytes => {
                report.files += 1;
                report.bytes += asset.bytes;
            }
            Ok(None) => report.missing += 1,
            _ => report.changed += 1,
        }
    }
    report.compression = compression::scan(&install.root, &ignored_assets(&list))?;
    Ok(report)
}

fn ignored_assets(list: &[Asset]) -> HashSet<String> {
    list.iter()
        .map(|asset| asset.path.to_ascii_lowercase())
        .chain(std::iter::once(DOSH_VAULT_MATERIAL.to_ascii_lowercase()))
        .collect()
}

pub fn convert_assets(
    root: &Path,
    operation: compression::Operation,
    progress: impl Fn(usize, usize) + Sync,
) -> io::Result<compression::Converted> {
    let install = Install::open(root)?;
    let _lock = install.lock()?;
    if operation != compression::Operation::Decompress
        && !install.patched(&read_regular(&install.exe)?)?
    {
        return Err(error(
            "Apply the current KF2 Cleaner patch before compressing assets.",
        ));
    }
    compression::convert(
        &install.root,
        operation,
        &ignored_assets(&assets()?),
        progress,
    )
}

pub fn patch(root: &Path) -> io::Result<()> {
    let install = Install::open(root)?;
    let _lock = install.lock()?;
    let current = read_regular(&install.exe)?;
    if install.patched(&current)? {
        return Ok(());
    }
    if install.upgrade_available(&current)? {
        write_atomic(&install.runtime, RUNTIME, true)?;
        return Ok(());
    }
    if sha_bytes(&current) != STOCK_SHA {
        return Err(error(
            "Expected the original Steam KF2 v1150 executable. Use Steam Verify to restore it.",
        ));
    }
    let patched = pe::patch(&current)?;
    if install.backup.exists() {
        install.original()?;
    } else {
        write_atomic(&install.backup, &current, false)?;
        install.original()?;
    }
    if install.runtime.exists() {
        let runtime = read_regular(&install.runtime)?;
        if PREVIOUS_RUNTIME_HASHES.contains(&sha_bytes(&runtime).as_str()) {
            write_atomic(&install.runtime, RUNTIME, true)?;
        } else if runtime != RUNTIME {
            return Err(error(
                "Another file already occupies the cleaner runtime path.",
            ));
        }
    } else {
        write_atomic(&install.runtime, RUNTIME, false)?;
    }
    write_atomic(&install.exe, &patched, true)?;
    if !install.patched(&read_regular(&install.exe)?)? {
        return Err(error("The installed patch did not verify."));
    }
    Ok(())
}

pub fn restore(root: &Path) -> io::Result<()> {
    let install = Install::open(root)?;
    let _lock = install.lock()?;
    if compression::contains_packed(&install.root)? {
        return Err(error(
            "Decompress the LZ4 assets before restoring KFGame.exe.",
        ));
    }
    let original = install.original()?;
    let current = read_regular(&install.exe)?;
    if current == original {
        return Ok(());
    }
    if current != pe::patch(&original)? {
        return Err(error(
            "The current executable differs from both known versions.",
        ));
    }
    write_atomic(&install.exe, &original, true)
}

pub fn clean(root: &Path, progress: impl Fn(usize, usize)) -> io::Result<Removed> {
    let install = Install::open(root)?;
    let _lock = install.lock()?;
    if !install.patched(&read_regular(&install.exe)?)? {
        return Err(error("Apply the verified KF2 executable patch first."));
    }
    let list = assets()?;
    let total = list.len();
    let mut removed = Removed::default();
    for (index, asset) in list.into_iter().enumerate() {
        let outcome = install.asset_path(&asset).and_then(|path| {
            let Some(path) = path else { return Ok(false) };
            if fs::metadata(&path)?.len() != asset.bytes || sha_file(&path)? != asset.sha256 {
                return Err(error("File content differs from the tested package."));
            }
            fs::remove_file(path)?;
            Ok(true)
        });
        match outcome {
            Ok(true) => {
                removed.files += 1;
                removed.bytes += asset.bytes;
            }
            Ok(false) => removed.skipped += 1,
            Err(e) => removed.failures.push(format!("{} — {e}", asset.path)),
        }
        progress(index + 1, total);
    }
    Ok(removed)
}

fn ensure_game_closed() -> io::Result<()> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut present = unsafe { Process32FirstW(snapshot, &mut entry) };
    if present == 0 {
        let error = io::Error::last_os_error();
        unsafe { CloseHandle(snapshot) };
        return Err(error);
    }
    let mut found = false;
    while present != 0 {
        let end = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        if String::from_utf16_lossy(&entry.szExeFile[..end]).eq_ignore_ascii_case("KFGame.exe") {
            found = true;
            break;
        }
        present = unsafe { Process32NextW(snapshot, &mut entry) };
    }
    unsafe { CloseHandle(snapshot) };
    if found {
        Err(error("Close Killing Floor 2 before changing its files."))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_dosh_vault_material_for_multiplayer() {
        let list = assets().unwrap();
        assert!(
            !list
                .iter()
                .any(|asset| asset.path.eq_ignore_ascii_case(DOSH_VAULT_MATERIAL))
        );
        assert!(ignored_assets(&list).contains(&DOSH_VAULT_MATERIAL.to_ascii_lowercase()));
    }

    #[test]
    #[ignore = "requires the disposable KF2 audit copy with the previous patch"]
    fn verify_disposable_upgrade() {
        let root = PathBuf::from(std::env::var_os("KF2CLEANER_TEST_COPY").unwrap());
        assert_eq!(root.file_name().unwrap(), "game");
        assert_eq!(
            root.parent().unwrap().file_name().unwrap(),
            "kf2-removal-audit"
        );
        let install = Install::open(&root).unwrap();
        let before = read_regular(&install.exe).unwrap();
        assert_eq!(pe::patch(&install.original().unwrap()).unwrap(), before);
        assert!(scan(&root).unwrap().upgrade_available);
        patch(&root).unwrap();
        assert_eq!(read_regular(&install.exe).unwrap(), before);
        assert!(scan(&root).unwrap().patched);
        assert_eq!(sha_file(&install.backup).unwrap(), STOCK_SHA);
    }

    #[test]
    #[ignore = "requires the disposable KF2 audit copy"]
    fn verify_disposable_install() {
        let root = PathBuf::from(std::env::var_os("KF2CLEANER_TEST_COPY").unwrap());
        assert_eq!(root.file_name().unwrap(), "game");
        assert_eq!(
            root.parent().unwrap().file_name().unwrap(),
            "kf2-removal-audit"
        );
        let before = scan(&root).unwrap();
        assert_eq!(before.files, TESTED_ASSET_COUNT);
        patch(&root).unwrap();
        patch(&root).unwrap();
        assert!(scan(&root).unwrap().backup);
        let removed = clean(&root, |_, _| {}).unwrap();
        assert_eq!(removed.files, TESTED_ASSET_COUNT, "{:?}", removed.failures);
        assert_eq!(removed.bytes, TESTED_ASSET_BYTES);
        assert_eq!(clean(&root, |_, _| {}).unwrap().skipped, TESTED_ASSET_COUNT);
        let install = Install::open(&root).unwrap();
        restore(&root).unwrap();
        assert_eq!(sha_file(&install.exe).unwrap(), STOCK_SHA);
        patch(&root).unwrap();
    }
}
