use std::{
    collections::HashMap,
    ffi::{OsString, c_void},
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    mem::{ManuallyDrop, transmute},
    os::windows::{ffi::OsStringExt, io::FromRawHandle},
    path::PathBuf,
    ptr,
    sync::{Arc, Mutex, OnceLock},
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_CORRUPT, ERROR_HANDLE_EOF, ERROR_INVALID_HANDLE,
        ERROR_INVALID_PARAMETER, ERROR_NEGATIVE_SEEK, HANDLE, INVALID_HANDLE_VALUE, SetLastError,
    },
    Security::SECURITY_ATTRIBUTES,
    System::{
        IO::OVERLAPPED,
        Memory::{PAGE_READWRITE, VirtualProtect},
        Threading::SetEvent,
    },
};

use crate::{
    image::{Image, get32},
    pack::{Packed, has_header},
};

type Create = unsafe extern "system" fn(
    *const u16,
    u32,
    u32,
    *const SECURITY_ATTRIBUTES,
    u32,
    u32,
    HANDLE,
) -> HANDLE;
type ReadNative = unsafe extern "system" fn(HANDLE, *mut u8, u32, *mut u32, *mut OVERLAPPED) -> i32;
type Close = unsafe extern "system" fn(HANDLE) -> i32;
type SeekNative = unsafe extern "system" fn(HANDLE, i32, *mut i32, u32) -> u32;

struct Native {
    create: Create,
    read: ReadNative,
    close: Close,
    seek: SeekNative,
}

struct BorrowedFile(ManuallyDrop<File>);

impl Read for BorrowedFile {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        self.0.read(data)
    }
}
impl Seek for BorrowedFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}

struct Stream {
    reader: Packed<BorrowedFile>,
    overlapped: bool,
    closed: bool,
}

type Streams = HashMap<usize, Arc<Mutex<Stream>>>;
static NATIVE: OnceLock<Native> = OnceLock::new();
static STREAMS: OnceLock<Mutex<Streams>> = OnceLock::new();

fn streams() -> &'static Mutex<Streams> {
    STREAMS.get_or_init(|| Mutex::new(HashMap::new()))
}

unsafe fn asset_path(name: *const u16) -> Option<PathBuf> {
    if name.is_null() {
        return None;
    }
    let count = (0..32_768).find(|&index| unsafe { *name.add(index) } == 0)?;
    let path = PathBuf::from(OsString::from_wide(unsafe {
        std::slice::from_raw_parts(name, count)
    }));
    let extension = path.extension()?;
    (extension.eq_ignore_ascii_case("upk") || extension.eq_ignore_ascii_case("kfm")).then_some(path)
}

unsafe extern "system" fn create(
    name: *const u16,
    access: u32,
    share: u32,
    attrs: *const SECURITY_ATTRIBUTES,
    disposition: u32,
    flags: u32,
    template: HANDLE,
) -> HANDLE {
    const OPEN_EXISTING: u32 = 3;
    const OVERLAPPED: u32 = 0x4000_0000;
    const NO_BUFFERING: u32 = 0x2000_0000;
    const WRITE_ACCESS: u32 = 0x5001_0116;
    let native = NATIVE.get().unwrap();
    let packed = unsafe { asset_path(name) }
        .and_then(|path| File::open(path).ok())
        .and_then(|mut file| has_header(&mut file).ok())
        .unwrap_or(false);
    if !packed {
        return unsafe {
            (native.create)(name, access, share, attrs, disposition, flags, template)
        };
    }
    if disposition != OPEN_EXISTING || access & WRITE_ACCESS != 0 {
        unsafe { SetLastError(ERROR_ACCESS_DENIED) };
        return INVALID_HANDLE_VALUE;
    }
    // Complete UE3's reads inline. The physical seek position stays private
    // to the block reader, while the application's position is logical.
    let handle = unsafe {
        (native.create)(
            name,
            access,
            share,
            attrs,
            disposition,
            flags & !(OVERLAPPED | NO_BUFFERING),
            template,
        )
    };
    if handle == INVALID_HANDLE_VALUE || access == 0 {
        return handle;
    }
    let file = BorrowedFile(ManuallyDrop::new(unsafe { File::from_raw_handle(handle) }));
    let stream = Packed::open(file).and_then(|reader| {
        streams()
            .lock()
            .map_err(|_| io::Error::other("Asset handle table unavailable."))?
            .insert(
                handle as usize,
                Arc::new(Mutex::new(Stream {
                    reader,
                    overlapped: flags & OVERLAPPED != 0,
                    closed: false,
                })),
            );
        Ok(())
    });
    if stream.is_err() {
        unsafe {
            (native.close)(handle);
            SetLastError(ERROR_FILE_CORRUPT);
        }
        return INVALID_HANDLE_VALUE;
    }
    handle
}

fn find_stream(handle: HANDLE) -> Option<Arc<Mutex<Stream>>> {
    streams().lock().ok()?.get(&(handle as usize)).cloned()
}

unsafe extern "system" fn read(
    handle: HANDLE,
    buffer: *mut u8,
    requested: u32,
    transferred: *mut u32,
    overlapped: *mut OVERLAPPED,
) -> i32 {
    let Some(stream) = find_stream(handle) else {
        return unsafe {
            (NATIVE.get().unwrap().read)(handle, buffer, requested, transferred, overlapped)
        };
    };
    if !transferred.is_null() {
        unsafe { *transferred = 0 };
    }
    let Ok(mut stream) = stream.lock() else {
        unsafe { SetLastError(ERROR_INVALID_HANDLE) };
        return 0;
    };
    if stream.closed {
        unsafe { SetLastError(ERROR_INVALID_HANDLE) };
        return 0;
    }
    if (requested != 0 && buffer.is_null())
        || (stream.overlapped && overlapped.is_null())
        || (overlapped.is_null() && transferred.is_null())
    {
        unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
        return 0;
    }
    let output: &mut [u8] = if requested == 0 {
        &mut []
    } else {
        unsafe { std::slice::from_raw_parts_mut(buffer, requested as usize) }
    };
    let result = if overlapped.is_null() {
        stream.reader.read(output)
    } else {
        let offset = unsafe { (*overlapped).Anonymous.Anonymous };
        let position = (u64::from(offset.OffsetHigh) << 32) | u64::from(offset.Offset);
        if stream.overlapped && requested != 0 && position >= stream.reader.len() {
            unsafe { SetLastError(ERROR_HANDLE_EOF) };
            return 0;
        }
        let result = stream.reader.read_at(position, output);
        if !stream.overlapped
            && let Ok(count) = result.as_ref()
        {
            let _ = stream
                .reader
                .seek(SeekFrom::Start(position + *count as u64));
        }
        result
    };
    let Ok(count) = result else {
        unsafe { SetLastError(ERROR_FILE_CORRUPT) };
        return 0;
    };
    if !transferred.is_null() {
        unsafe { *transferred = count as u32 };
    }
    if !overlapped.is_null() {
        unsafe {
            (*overlapped).InternalHigh = count;
            (*overlapped).Internal = 0;
            let event = ((*overlapped).hEvent as usize & !1) as HANDLE;
            if !event.is_null() {
                SetEvent(event);
            }
        }
    }
    1
}

unsafe extern "system" fn seek(handle: HANDLE, low: i32, high: *mut i32, method: u32) -> u32 {
    let Some(stream) = find_stream(handle) else {
        return unsafe { (NATIVE.get().unwrap().seek)(handle, low, high, method) };
    };
    let Ok(mut stream) = stream.lock() else {
        unsafe { SetLastError(ERROR_INVALID_HANDLE) };
        return u32::MAX;
    };
    if stream.closed {
        unsafe { SetLastError(ERROR_INVALID_HANDLE) };
        return u32::MAX;
    }
    let delta = if high.is_null() {
        i64::from(low)
    } else {
        (i64::from(unsafe { *high }) << 32) | i64::from(low as u32)
    };
    let request = match method {
        0 if delta >= 0 => SeekFrom::Start(delta as u64),
        0 => {
            unsafe { SetLastError(ERROR_NEGATIVE_SEEK) };
            return u32::MAX;
        }
        1 => SeekFrom::Current(delta),
        2 => SeekFrom::End(delta),
        _ => {
            unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
            return u32::MAX;
        }
    };
    let previous = stream.reader.stream_position().ok();
    let Ok(position) = stream.reader.seek(request) else {
        unsafe { SetLastError(ERROR_NEGATIVE_SEEK) };
        return u32::MAX;
    };
    if !high.is_null() {
        unsafe { *high = (position >> 32) as i32 };
    } else if position > u32::MAX as u64 {
        if let Some(previous) = previous {
            let _ = stream.reader.seek(SeekFrom::Start(previous));
        }
        unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
        return u32::MAX;
    }
    unsafe { SetLastError(0) };
    position as u32
}

unsafe extern "system" fn close(handle: HANDLE) -> i32 {
    let stream = streams()
        .lock()
        .ok()
        .and_then(|mut streams| streams.remove(&(handle as usize)));
    if let Some(stream) = stream.as_ref()
        && let Ok(mut stream) = stream.lock()
    {
        stream.closed = true;
        return unsafe { (NATIVE.get().unwrap().close)(handle) };
    }
    unsafe { (NATIVE.get().unwrap().close)(handle) }
}

fn invalid() -> io::Error {
    io::Error::other("The KF2 file imports could not be hooked.")
}

unsafe fn mapped(image: *mut u8, pe: &Image, at: usize, len: usize) -> io::Result<*mut u8> {
    if at.checked_add(len).is_none_or(|end| end > pe.image_size)
        || pe
            .section_for(at, len)
            .is_none_or(|section| section.flags & 0x4000_0000 == 0)
    {
        return Err(invalid());
    }
    Ok(unsafe { image.add(at) })
}

unsafe fn import_slots(image: *mut u8, pe: &Image, header: &[u8]) -> io::Result<[*mut usize; 4]> {
    let directory = pe.optional + 120;
    let start = get32(header, directory)? as usize;
    let size = get32(header, directory + 4)? as usize;
    let data = unsafe { std::slice::from_raw_parts(mapped(image, pe, start, size)?, size) };
    let mut slots: [*mut usize; 4] = [ptr::null_mut(); 4];
    let requested = [
        b"CreateFileW\0".as_slice(),
        b"ReadFile\0",
        b"SetFilePointer\0",
        b"CloseHandle\0",
    ];
    for descriptor in data.as_chunks::<20>().0 {
        let name = get32(descriptor, 12)? as usize;
        if name == 0 {
            break;
        }
        let name = unsafe { std::slice::from_raw_parts(mapped(image, pe, name, 13)?, 13) };
        if !name.eq_ignore_ascii_case(b"kernel32.dll\0") {
            continue;
        }
        let lookup = get32(descriptor, 0)? as usize;
        let table = get32(descriptor, 16)? as usize;
        if lookup == 0 || !table.is_multiple_of(8) {
            return Err(invalid());
        }
        for index in 0..2048 {
            let offset = index * 8;
            let symbol = unsafe {
                mapped(image, pe, lookup + offset, 8)?
                    .cast::<u64>()
                    .read_unaligned()
            };
            if symbol == 0 {
                break;
            }
            if symbol & (1 << 63) != 0 {
                continue;
            }
            for (slot, expected) in slots.iter_mut().zip(requested) {
                let at = symbol as usize + 2;
                let Ok(p) = (unsafe { mapped(image, pe, at, expected.len()) }) else {
                    continue;
                };
                if unsafe { std::slice::from_raw_parts(p, expected.len()) } == expected {
                    if !slot.is_null() {
                        return Err(invalid());
                    }
                    *slot = unsafe { mapped(image, pe, table + offset, 8)?.cast() };
                }
            }
        }
    }
    if slots.iter().any(|slot| slot.is_null()) {
        return Err(invalid());
    }
    Ok(slots)
}

// Called from loader initialization, before the game starts opening packages.
pub unsafe fn install(image: *mut u8) -> io::Result<()> {
    if image.is_null() {
        return Err(invalid());
    }
    let header = unsafe { std::slice::from_raw_parts(image, 4096) };
    let pe = Image::parse(header)?;
    if pe.timestamp != 0x65b9_4562 || !pe.sections.iter().any(|s| &s.name == b".kfclean") {
        return Err(invalid());
    }
    let slots = unsafe { import_slots(image, &pe, header)? };
    let previous = slots.map(|slot| unsafe { slot.read() });
    if previous.contains(&0) {
        return Err(invalid());
    }
    NATIVE
        .set(unsafe {
            Native {
                create: transmute::<usize, Create>(previous[0]),
                read: transmute::<usize, ReadNative>(previous[1]),
                seek: transmute::<usize, SeekNative>(previous[2]),
                close: transmute::<usize, Close>(previous[3]),
            }
        })
        .map_err(|_| invalid())?;
    let first = slots.iter().map(|slot| slot.addr()).min().unwrap();
    let last = slots.iter().map(|slot| slot.addr()).max().unwrap();
    let length = last - first + 8;
    let mut protection = 0;
    if unsafe {
        VirtualProtect(
            first as *const c_void,
            length,
            PAGE_READWRITE,
            &mut protection,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let hooks = [
        create as *const () as usize,
        read as *const () as usize,
        seek as *const () as usize,
        close as *const () as usize,
    ];
    for (slot, hook) in slots.into_iter().zip(hooks) {
        unsafe { slot.write(hook) };
    }
    let mut ignored = 0;
    if unsafe { VirtualProtect(first as *const c_void, length, protection, &mut ignored) } == 0 {
        for (slot, target) in slots.into_iter().zip(previous) {
            unsafe { slot.write(target) };
        }
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
