use std::io;

// Scans only .text. The wildcard bytes are relative branches, RIP-relative
// displacements, or the bytes changed by the cleaner.
const WEAPON: &str = "45 33 ED 44 89 6D B0 4C 89 6D D0 4C 89 6D D8 45 ?? C0 0F 8E ?? ?? ?? ?? 41 8B FD 41 8B DD 39 59 68";
const CATALOG: &str = "33 D2 48 8D 0D ?? ?? ?? ?? ?? ?? ?? ?? ?? 88 05 ?? ?? ?? ?? 48 8D 15 ?? ?? ?? ?? 48 8D 0D ?? ?? ?? ?? E8 ?? ?? ?? ?? 48 8B D8 83 78 40 06";
const NAMES: &str = "8B 05 ?? ?? ?? ?? 48 8B 0D ?? ?? ?? ?? 48 83 3C F9 00 0F 84 ?? ?? ?? ?? 48 85 FF 78 0E 44 3B F0 7C 30";
const NATIVE: &str = "4C 8D 35 ?? ?? ?? ?? 80 38 04 74 2B 66 90 48 8B 43 24 0F B6 08 48 FF C0 48 89 43 24 8B C1 4C 8D 44 24 40 48 8B D3 48 8B 4B 1C 41 FF 14 C6 48 8B 43 24 80 38 04 75 D7 48 FF 43 24";
const ARRAY: &str = "4C 8B DC 56 57 41 54 41 56 41 57 48 83 EC 70 49 C7 43 A8 FE FF FF FF 49 89 5B 10 49 89 6B 18 4D 8B F0 4C 8B FA 48 8B F9 45 33 E4";
const MEMBER: &str = "40 55 41 54 41 55 41 56 41 57 48 83 EC 40 48 8D 6C 24 30 48 89 5D 40 48 89 75 48 48 89 7D 50 48 8B 05 ?? ?? ?? ?? 48 33 C5 48 89 45 08 48 8B 42 24 33 FF 49 8B F0 48 8B 18";

pub const CATALOG_SKIPPED: [u8; 5] = [0xB0, 0, 0x90, 0x90, 0x90];

pub struct PatchSites {
    pub weapon: usize,
    pub catalog: usize,
}

pub fn patch_sites(text: &[u8]) -> io::Result<PatchSites> {
    Ok(PatchSites {
        weapon: unique(text, WEAPON, "weapon skin branch")? + 16,
        catalog: unique(text, CATALOG, "catalog call")? + 9,
    })
}

pub struct RuntimeSites {
    pub names: usize,
    pub native: usize,
    pub array_handler: usize,
    pub member_handler: usize,
}

pub fn runtime_sites(text: &[u8], text_rva: usize) -> io::Result<RuntimeSites> {
    let patch = patch_sites(text)?;
    if text[patch.weapon] != 0x39 || text[patch.catalog..patch.catalog + 5] != CATALOG_SKIPPED {
        return Err(io::Error::other("Cleaner patch is missing."));
    }
    let names = unique(text, NAMES, "UE3 name table reference")?;
    let native = unique(text, NATIVE, "UE3 opcode table reference")?;
    Ok(RuntimeSites {
        names: relative_target(text, text_rva, names + 9)?,
        native: relative_target(text, text_rva, native + 3)?,
        array_handler: text_rva + unique(text, ARRAY, "array opcode handler")?,
        member_handler: text_rva + unique(text, MEMBER, "struct opcode handler")?,
    })
}

pub(crate) fn relative_target(text: &[u8], rva: usize, displacement: usize) -> io::Result<usize> {
    let offset = i32::from_le_bytes(text[displacement..displacement + 4].try_into().unwrap());
    (rva + displacement + 4)
        .checked_add_signed(offset as isize)
        .ok_or_else(|| io::Error::other("Invalid relative signature target."))
}

pub(crate) fn unique(text: &[u8], specification: &str, name: &str) -> io::Result<usize> {
    let pattern: Vec<_> = specification
        .split_ascii_whitespace()
        .map(|part| (part != "??").then(|| u8::from_str_radix(part, 16).expect("signature byte")))
        .collect();
    let prefix: Vec<_> = pattern.iter().copied().map_while(|byte| byte).collect();
    let mut matches = text
        .windows(pattern.len())
        .enumerate()
        .filter_map(|(offset, window)| {
            (window.starts_with(&prefix)
                && pattern
                    .iter()
                    .zip(window)
                    .skip(prefix.len())
                    .all(|(byte, actual)| byte.is_none_or(|expected| expected == *actual)))
            .then_some(offset)
        });
    let position = matches
        .next()
        .ok_or_else(|| io::Error::other(format!("Signature missing: {name}.")))?;
    if matches.next().is_some() {
        return Err(io::Error::other(format!("Signature is ambiguous: {name}.")));
    }
    Ok(position)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_ambiguous_or_missing_signature() {
        assert_eq!(unique(&[1, 0, 2, 3], "00 ?? 03", "test").unwrap(), 1);
        assert!(unique(&[1, 2, 3, 1, 9, 3], "01 ?? 03", "test").is_err());
        assert!(unique(&[1, 2], "01 ?? 03", "test").is_err());
    }
}
