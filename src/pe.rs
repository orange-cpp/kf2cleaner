use std::io;

use crate::{
    image::{Image, get32},
    signatures::{CATALOG_SKIPPED, patch_sites, runtime_sites},
};

pub const RUNTIME_DLL: &str = "KF2CleanerRuntime.dll";
const SYMBOL: &[u8] = b"KF2CleanerRuntimeMarker\0";
const IMPORT_DESCRIPTOR: usize = 20;

fn invalid() -> io::Error {
    io::Error::other("The executable does not support the KF2 cleaner patch layout.")
}

pub fn patch(original: &[u8]) -> io::Result<Vec<u8>> {
    let pe = Image::parse(original)?;
    let section_alignment = pe.section_alignment;
    let file_alignment = pe.file_alignment;
    if pe.timestamp != 0x65b9_4562
        || !section_alignment.is_power_of_two()
        || !file_alignment.is_power_of_two()
        || section_alignment > 0x10000
        || file_alignment > 0x10000
        || original.len() > u32::MAX as usize
        || get32(original, pe.optional + 112 + 4 * 8 + 4)? != 0
        || get32(original, pe.optional + 112 + 11 * 8 + 4)? != 0
    {
        return Err(invalid());
    }
    let text = pe.text()?;
    let code = original.get(text.raw_range()).ok_or_else(invalid)?;
    let sites = patch_sites(code)?;
    if code[sites.weapon] != 0x85 || code[sites.catalog] != 0xe8 {
        return Err(invalid());
    }

    let import_directory = pe.optional + 112 + 8;
    let import_rva = get32(original, import_directory)? as usize;
    let import_size = get32(original, import_directory + 4)? as usize;
    let import_section = pe
        .section_for(import_rva, import_size)
        .ok_or_else(invalid)?;
    let offset = import_rva - import_section.rva;
    if offset + import_size > import_section.raw_size
        || !import_size.is_multiple_of(IMPORT_DESCRIPTOR)
    {
        return Err(invalid());
    }
    let start = import_section.raw_offset + offset;
    let old_imports = original
        .get(start..start + import_size)
        .ok_or_else(invalid)?;
    let count = old_imports
        .as_chunks::<IMPORT_DESCRIPTOR>()
        .0
        .iter()
        .position(|record| record.iter().all(|byte| *byte == 0))
        .ok_or_else(invalid)?;
    if count == 0 {
        return Err(invalid());
    }
    let import_length = count * IMPORT_DESCRIPTOR;
    let section = pe.section_table + pe.sections.len() * 40;
    if section + 40 > pe.headers_size
        || original
            .get(section..section + 40)
            .ok_or_else(invalid)?
            .iter()
            .any(|byte| *byte != 0)
    {
        return Err(invalid());
    }

    let image_end = pe
        .sections
        .iter()
        .map(|s| s.rva + s.virtual_size.max(s.raw_size))
        .max()
        .ok_or_else(invalid)?
        .max(pe.image_size);
    let section_rva = image_end.next_multiple_of(section_alignment);
    let raw_offset = original.len().next_multiple_of(file_alignment);
    let mut image = original.to_vec();
    let mut imports = old_imports[..import_length].to_vec();
    imports.resize(import_length + 2 * IMPORT_DESCRIPTOR, 0);
    let rva = |relative: usize| (section_rva + relative) as u32;
    let lookup = imports.len();
    let address_table = lookup + 16;
    let dll_name = address_table + 16;
    let hint_name = (dll_name + RUNTIME_DLL.len() + 2) & !1;
    imports.resize(hint_name + 2, 0);
    imports.extend_from_slice(SYMBOL);
    imports[dll_name..dll_name + RUNTIME_DLL.len()].copy_from_slice(RUNTIME_DLL.as_bytes());
    put32(&mut imports, lookup, rva(hint_name));
    put32(&mut imports, address_table, rva(hint_name));
    put32(&mut imports, import_length, rva(lookup));
    put32(&mut imports, import_length + 12, rva(dll_name));
    put32(&mut imports, import_length + 16, rva(address_table));

    let virtual_size = imports.len();
    imports.resize(virtual_size.next_multiple_of(file_alignment), 0);
    image[section..section + 8].copy_from_slice(b".kfclean");
    put32(&mut image, section + 8, virtual_size as u32);
    put32(&mut image, section + 12, rva(0));
    put32(&mut image, section + 16, imports.len() as u32);
    put32(&mut image, section + 20, raw_offset as u32);
    put32(&mut image, section + 36, 0xc000_0040);
    image[pe.pe + 6..pe.pe + 8].copy_from_slice(&((pe.sections.len() + 1) as u16).to_le_bytes());
    put32(
        &mut image,
        pe.optional + 56,
        (section_rva + virtual_size).next_multiple_of(section_alignment) as u32,
    );
    put32(&mut image, pe.optional + 64, 0);
    let initialized = get32(original, pe.optional + 8)?;
    put32(
        &mut image,
        pe.optional + 8,
        initialized + imports.len() as u32,
    );
    put32(&mut image, import_directory, rva(0));
    put32(
        &mut image,
        import_directory + 4,
        (import_length + 2 * IMPORT_DESCRIPTOR) as u32,
    );
    image[text.raw_offset + sites.weapon] = 0x39;
    let call = text.raw_offset + sites.catalog;
    image[call..call + 5].copy_from_slice(&CATALOG_SKIPPED);
    let runtime = runtime_sites(&image[text.raw_range()], text.rva)?;
    if pe.section_for(runtime.names, 16).is_none()
        || pe.section_for(runtime.native, 8).is_none()
        || pe.section_for(runtime.array_handler, 1).is_none()
        || pe.section_for(runtime.member_handler, 1).is_none()
    {
        return Err(invalid());
    }
    image.resize(raw_offset, 0);
    image.extend_from_slice(&imports);
    Ok(image)
}

fn put32(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
