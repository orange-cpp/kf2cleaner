use std::{
    ffi::c_void,
    io,
    path::Path,
    ptr,
    sync::{
        OnceLock,
        atomic::{AtomicPtr, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, HMODULE},
    System::{
        LibraryLoader::{DisableThreadLibraryCalls, GetModuleHandleW},
        ProcessStatus::{K32GetModuleInformation, MODULEINFO},
        Threading::{CreateThread, GetCurrentProcess},
    },
};

mod appearance;
mod file_io;
#[allow(dead_code)]
#[path = "../../src/pack.rs"]
mod pack;
mod ui;
use appearance::{NameTable, NativeOpcode, Opcode};

#[allow(dead_code)]
#[path = "../../src/image.rs"]
mod image;
#[path = "../../src/signatures.rs"]
mod signatures;
struct Bindings {
    names: AtomicPtr<NameTable>,
    array: NativeOpcode,
    member: NativeOpcode,
}

static BINDINGS: OnceLock<Bindings> = OnceLock::new();

unsafe extern "system" fn array_element(
    object: *mut c_void,
    frame: *mut c_void,
    result: *mut c_void,
) {
    if let Some(bindings) = BINDINGS.get() {
        let names = unsafe { &*bindings.names.load(Ordering::Relaxed) };
        unsafe {
            appearance::evaluate(
                names,
                Opcode::ArrayElement,
                bindings.array,
                object,
                frame,
                result,
            )
        };
    }
}

unsafe extern "system" fn struct_member(
    object: *mut c_void,
    frame: *mut c_void,
    result: *mut c_void,
) {
    if let Some(bindings) = BINDINGS.get() {
        let names = unsafe { &*bindings.names.load(Ordering::Relaxed) };
        unsafe {
            appearance::evaluate(
                names,
                Opcode::StructMember,
                bindings.member,
                object,
                frame,
                result,
            )
        };
    }
}

unsafe fn install() -> io::Result<()> {
    let executable = std::env::current_exe()?;
    if !Path::new(&executable)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("KFGame.exe"))
    {
        return Err(io::Error::other("unexpected executable"));
    }
    let image = unsafe { GetModuleHandleW(ptr::null()) }.cast::<u8>();
    let mut module = MODULEINFO::default();
    if image.is_null()
        || unsafe {
            K32GetModuleInformation(
                GetCurrentProcess(),
                image.cast(),
                &mut module,
                std::mem::size_of::<MODULEINFO>() as u32,
            )
        } == 0
        || module.SizeOfImage < 4096
    {
        return Err(io::Error::other("Cannot inspect the mapped game image."));
    }
    let pe = image::Image::parse(unsafe { std::slice::from_raw_parts(image, 4096) })?;
    if pe.timestamp != 0x65b9_4562
        || pe.image_size != module.SizeOfImage as usize
        || !pe
            .sections
            .iter()
            .any(|section| &section.name == b".kfclean")
    {
        return Err(io::Error::other("The KF2 cleaner patch is missing."));
    }
    let code = pe.text()?;
    if code.rva + code.virtual_size > pe.image_size || code.flags & 0x4000_0000 == 0 {
        return Err(io::Error::other("Invalid executable code range."));
    }
    let text = unsafe { std::slice::from_raw_parts(image.add(code.rva), code.virtual_size) };
    let sites = signatures::runtime_sites(text, code.rva)?;
    let table_size = (Opcode::StructMember as usize + 1) * std::mem::size_of::<*mut c_void>();
    for (rva, size) in [(sites.names, 16), (sites.native, table_size)] {
        if !rva.is_multiple_of(8)
            || pe
                .section_for(rva, size)
                .is_none_or(|section| section.flags & 0x8000_0000 == 0)
        {
            return Err(io::Error::other("Unexpected UE3 table address."));
        }
    }
    let native = unsafe { image.add(sites.native).cast::<*mut c_void>() };
    let array_slot = unsafe { AtomicPtr::from_ptr(native.add(Opcode::ArrayElement as usize)) };
    let member_slot = unsafe { AtomicPtr::from_ptr(native.add(Opcode::StructMember as usize)) };
    let array = unsafe { image.add(sites.array_handler).cast::<c_void>() };
    let member = unsafe { image.add(sites.member_handler).cast::<c_void>() };
    let deadline = Instant::now() + Duration::from_secs(30);
    while (array_slot.load(Ordering::Acquire).is_null()
        || member_slot.load(Ordering::Acquire).is_null())
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(20));
    }
    if array_slot.load(Ordering::Acquire) != array || member_slot.load(Ordering::Acquire) != member
    {
        return Err(io::Error::other(
            "UE3 cosmetic hooks do not match KF2 v1150",
        ));
    }
    BINDINGS
        .set(Bindings {
            names: AtomicPtr::new(unsafe { image.add(sites.names).cast() }),
            array: unsafe { std::mem::transmute::<*mut c_void, NativeOpcode>(array) },
            member: unsafe { std::mem::transmute::<*mut c_void, NativeOpcode>(member) },
        })
        .map_err(|_| io::Error::other("runtime already initialized"))?;
    let array_hook = array_element as *const () as *mut c_void;
    let member_hook = struct_member as *const () as *mut c_void;
    array_slot
        .compare_exchange(array, array_hook, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| io::Error::other("array opcode changed"))?;
    if member_slot
        .compare_exchange(member, member_hook, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        let _ = array_slot.compare_exchange(array_hook, array, Ordering::AcqRel, Ordering::Acquire);
        return Err(io::Error::other("struct opcode changed"));
    }
    // A UI binding failure must not disable the existing cosmetic and file hooks.
    unsafe { ui::install(image, &pe, text, code.rva, sites.names, native) }?;
    Ok(())
}

unsafe extern "system" fn worker(_: *mut c_void) -> u32 {
    u32::from(unsafe { install() }.is_err())
}

#[unsafe(no_mangle)]
pub extern "system" fn KF2CleanerRuntimeMarker() {}

/// Called by Windows when the patched executable imports this library.
///
/// # Safety
/// The Windows loader must supply a valid module handle and call reason.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllMain(module: HMODULE, reason: u32, _: *mut c_void) -> i32 {
    if reason == 1 {
        if unsafe { file_io::install(GetModuleHandleW(ptr::null()).cast()) }.is_err() {
            return 0;
        }
        unsafe { DisableThreadLibraryCalls(module) };
        let worker = unsafe {
            CreateThread(
                ptr::null(),
                0,
                Some(worker),
                ptr::null(),
                0,
                ptr::null_mut(),
            )
        };
        if worker.is_null() {
            return 0;
        }
        unsafe { CloseHandle(worker) };
    }
    1
}
