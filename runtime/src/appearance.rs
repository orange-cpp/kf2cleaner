use std::{
    ffi::{CStr, c_char, c_void},
    mem::size_of,
    ptr::{self, NonNull},
    sync::atomic::{AtomicI32, AtomicPtr, Ordering},
};

const FUNCTION_OWNER: usize = 0x40;
const OBJECT_NAME: usize = 0x48;
const NAME_ENTRY_TEXT: usize = 0x14;
const FUNCTION_SCRIPT: usize = 0x8c;
const FUNCTION_SCRIPT_LENGTH: usize = 0x94;
const FRAME_FUNCTION: usize = 0x14;
const FRAME_CODE: usize = 0x24;
const CHARACTER_MESH_SCRIPT_LENGTH: i32 = 940;
const FIRST_PERSON_ARMS_SCRIPT_LENGTH: i32 = 459;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Opcode {
    ArrayElement = 0x1a,
    StructMember = 0x35,
}

pub(crate) type NativeOpcode = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void);

#[repr(C)]
pub(crate) struct NameTable {
    entries: AtomicPtr<*const u8>,
    count: AtomicI32,
    _capacity: i32,
}

impl NameTable {
    // The game owns these reflected objects and keeps their name entries alive.
    pub(crate) unsafe fn matches(&self, object: *const u8, expected: &CStr) -> bool {
        if object.is_null() {
            return false;
        }
        let index = unsafe { read_field::<i32>(object, OBJECT_NAME) };
        unsafe { self.matches_index(index, expected) }
    }

    pub(crate) unsafe fn matches_index(&self, index: i32, expected: &CStr) -> bool {
        let count = self.count.load(Ordering::Relaxed);
        let entries = self.entries.load(Ordering::Relaxed);
        if entries.is_null() || !(0..count).contains(&index) {
            return false;
        }
        let entry = unsafe { entries.add(index as usize).read() };
        !entry.is_null()
            && unsafe { CStr::from_ptr(entry.add(NAME_ENTRY_TEXT).cast::<c_char>()) }
                .to_bytes()
                .eq_ignore_ascii_case(expected.to_bytes())
    }
}

#[derive(Clone, Copy)]
enum CosmeticRead {
    Outfit(&'static CStr),
    Accessory,
}

impl CosmeticRead {
    fn at(script_length: i32, opcode: Opcode, offset: usize) -> Option<(&'static CStr, Self)> {
        let read = match (script_length, opcode, offset) {
            (CHARACTER_MESH_SCRIPT_LENGTH, Opcode::StructMember, 0x57 | 0x15b)
            | (FIRST_PERSON_ARMS_SCRIPT_LENGTH, Opcode::StructMember, 0x3b) => {
                Self::Outfit(c"BodyMeshIndex")
            }
            (CHARACTER_MESH_SCRIPT_LENGTH, Opcode::StructMember, 0x8a | 0x18e)
            | (FIRST_PERSON_ARMS_SCRIPT_LENGTH, Opcode::StructMember, 0x6e) => {
                Self::Outfit(c"BodySkinIndex")
            }
            (CHARACTER_MESH_SCRIPT_LENGTH, Opcode::StructMember, 0xd9) => {
                Self::Outfit(c"HeadMeshIndex")
            }
            (CHARACTER_MESH_SCRIPT_LENGTH, Opcode::StructMember, 0x10c) => {
                Self::Outfit(c"HeadSkinIndex")
            }
            (CHARACTER_MESH_SCRIPT_LENGTH, Opcode::ArrayElement, 0x27a)
            | (FIRST_PERSON_ARMS_SCRIPT_LENGTH, Opcode::ArrayElement, 0xd7) => Self::Accessory,
            _ => return None,
        };
        let function = if script_length == CHARACTER_MESH_SCRIPT_LENGTH {
            c"SetCharacterMeshFromArch"
        } else {
            c"SetFirstPersonArmsFromArch"
        };
        Some((function, read))
    }

    fn property(self) -> &'static CStr {
        match self {
            Self::Outfit(property) => property,
            Self::Accessory => c"AttachmentMeshIndices",
        }
    }

    fn value(self) -> i32 {
        match self {
            Self::Outfit(_) => 0,
            Self::Accessory => -1,
        }
    }

    fn property_operand_offset(self) -> usize {
        match self {
            Self::Outfit(_) => 0,
            // EX_ArrayElement begins with the index expression. The struct-member
            // opcode and its field operand follow that expression at these sites.
            Self::Accessory => 10,
        }
    }
}

/// Read a field from a verified v1150 game object. UE3 packs some pointer fields
/// at four-byte boundaries, so creating Rust references to them would be invalid.
unsafe fn read_field<T: Copy>(object: *const u8, offset: usize) -> T {
    unsafe { object.add(offset).cast::<T>().read_unaligned() }
}

/// The VM increments its code pointer before invoking each native opcode.
unsafe fn cosmetic_override(names: &NameTable, frame: NonNull<u8>, opcode: Opcode) -> Option<i32> {
    let frame = frame.as_ptr();
    let function = NonNull::new(unsafe { read_field::<*mut u8>(frame, FRAME_FUNCTION) })?;
    let function = function.as_ptr();
    let script_length = unsafe { read_field::<i32>(function, FUNCTION_SCRIPT_LENGTH) };
    if !matches!(
        script_length,
        CHARACTER_MESH_SCRIPT_LENGTH | FIRST_PERSON_ARMS_SCRIPT_LENGTH
    ) {
        return None;
    }
    let script = unsafe { read_field::<*const u8>(function, FUNCTION_SCRIPT) };
    let next = unsafe { read_field::<*const u8>(frame, FRAME_CODE) };
    if script.is_null() {
        return None;
    }
    let next_offset = next.addr().checked_sub(script.addr())?;
    let (function_name, read) =
        CosmeticRead::at(script_length, opcode, next_offset.checked_sub(1)?)?;

    if next_offset + read.property_operand_offset() + size_of::<*const u8>()
        > script_length as usize
    {
        return None;
    }
    let owner = unsafe { read_field::<*const u8>(function, FUNCTION_OWNER) };
    if !unsafe {
        names.matches(function, function_name) && names.matches(owner, c"KFCharacterInfo_Human")
    } {
        return None;
    }
    let property = unsafe { read_field::<*const u8>(next, read.property_operand_offset()) };
    unsafe { names.matches(property, read.property()) }.then_some(read.value())
}

/// Invoke the original VM opcode to consume the expression and preserve VM
/// bookkeeping, then substitute its integer result at a verified cosmetic read.
pub(crate) unsafe fn evaluate(
    names: &NameTable,
    opcode: Opcode,
    original: NativeOpcode,
    object: *mut c_void,
    frame: *mut c_void,
    result: *mut c_void,
) {
    let replacement = NonNull::new(frame.cast::<u8>())
        .filter(|_| !result.is_null())
        .and_then(|frame| unsafe { cosmetic_override(names, frame, opcode) });
    unsafe { original(object, frame, result) };
    if let Some(value) = replacement {
        // All matched fields are IntProperty, including the static array elements.
        unsafe { ptr::write_unaligned(result.cast::<i32>(), value) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    unsafe extern "system" fn original(
        calls: *mut c_void,
        _frame: *mut c_void,
        result: *mut c_void,
    ) {
        let calls = unsafe { &*calls.cast::<Cell<u32>>() };
        calls.set(calls.get() + 1);
        if !result.is_null() {
            unsafe { result.cast::<i32>().write_unaligned(321) };
        }
    }

    fn put<T>(bytes: &mut [u8], offset: usize, value: T) {
        assert!(offset + size_of::<T>() <= bytes.len());
        unsafe {
            bytes
                .as_mut_ptr()
                .add(offset)
                .cast::<T>()
                .write_unaligned(value)
        };
    }

    #[test]
    fn only_verified_cosmetic_reads_replace_the_original_result() {
        use Opcode::{ArrayElement, StructMember};
        let labels = [
            c"SetCharacterMeshFromArch",
            c"SetFirstPersonArmsFromArch",
            c"KFCharacterInfo_Human",
            c"BodyMeshIndex",
            c"BodySkinIndex",
            c"HeadMeshIndex",
            c"HeadSkinIndex",
            c"AttachmentMeshIndices",
            c"Other",
        ];
        let name_data: Vec<_> = labels
            .iter()
            .map(|name| {
                let mut entry = vec![0; NAME_ENTRY_TEXT];
                entry.extend_from_slice(name.to_bytes_with_nul());
                entry
            })
            .collect();
        let mut name_ptrs: Vec<_> = name_data.iter().map(|name| name.as_ptr()).collect();
        let names = NameTable {
            entries: AtomicPtr::new(name_ptrs.as_mut_ptr()),
            count: AtomicI32::new(labels.len() as i32),
            _capacity: labels.len() as i32,
        };
        let mut frame = [0; 0x38];
        let mut function = [0; 0xf8];
        let mut owner = [0; 0x60];
        let mut property = [0; 0x60];
        let mut script = [0; 940];
        put(&mut frame, FRAME_FUNCTION, function.as_mut_ptr());
        put(&mut function, FUNCTION_OWNER, owner.as_ptr());
        put(&mut function, FUNCTION_SCRIPT, script.as_ptr());

        let cases = [
            (940, StructMember, 0x57, 3, 2, 0),
            (940, StructMember, 0x8a, 4, 2, 0),
            (940, StructMember, 0xd9, 5, 2, 0),
            (940, StructMember, 0x10c, 6, 2, 0),
            (940, StructMember, 0x15b, 3, 2, 0),
            (940, StructMember, 0x18e, 4, 2, 0),
            (459, StructMember, 0x3b, 3, 2, 0),
            (459, StructMember, 0x6e, 4, 2, 0),
            (940, ArrayElement, 0x27a, 7, 2, -1),
            (459, ArrayElement, 0xd7, 7, 2, -1),
            (940, StructMember, 0x58, 3, 2, 321),
            (940, StructMember, 0x57, 8, 2, 321),
            (940, ArrayElement, 0x27a, 8, 2, 321),
            (940, StructMember, 0x57, 3, 8, 321),
            (939, StructMember, 0x57, 3, 2, 321),
        ];
        let calls = Cell::new(0);
        let calls_ptr = ptr::from_ref(&calls).cast_mut().cast();
        let frame_ptr = frame.as_mut_ptr().cast();
        for (length, opcode, offset, property_name, owner_name, expected) in cases {
            put(&mut function, OBJECT_NAME, i32::from(length == 459));
            put(&mut function, FUNCTION_SCRIPT_LENGTH, length);
            put(&mut owner, OBJECT_NAME, owner_name);
            put(&mut property, OBJECT_NAME, property_name);
            let next = offset + 1;
            put(&mut frame, FRAME_CODE, script.as_ptr().wrapping_add(next));
            let operand = next + if opcode == ArrayElement { 10 } else { 0 };
            put(&mut script, operand, property.as_ptr());

            let mut result = 0;
            unsafe {
                evaluate(
                    &names,
                    opcode,
                    original,
                    calls_ptr,
                    frame_ptr,
                    ptr::from_mut(&mut result).cast(),
                );
            }
            assert_eq!(
                result, expected,
                "script {length}, {opcode:?} at {offset:#x}"
            );
        }
        unsafe {
            evaluate(
                &names,
                StructMember,
                original,
                calls_ptr,
                frame_ptr,
                ptr::null_mut(),
            )
        };
        assert_eq!(calls.get(), cases.len() as u32 + 1);
    }
}
