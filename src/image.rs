use std::{io, ops::Range};

pub struct Image {
    pub pe: usize,
    pub optional: usize,
    pub section_table: usize,
    pub timestamp: u32,
    pub image_size: usize,
    pub headers_size: usize,
    pub section_alignment: usize,
    pub file_alignment: usize,
    pub sections: Vec<Section>,
}

pub struct Section {
    pub name: [u8; 8],
    pub rva: usize,
    pub virtual_size: usize,
    pub raw_offset: usize,
    pub raw_size: usize,
    pub flags: u32,
}

fn invalid() -> io::Error {
    io::Error::other("Invalid or unsupported PE32+ image.")
}

impl Image {
    pub fn parse(header: &[u8]) -> io::Result<Self> {
        if header.get(..2) != Some(b"MZ") {
            return Err(invalid());
        }
        let pe = get32(header, 0x3c)? as usize;
        let file = pe.checked_add(4).ok_or_else(invalid)?;
        if header.get(pe..file) != Some(b"PE\0\0") || get16(header, file)? != 0x8664 {
            return Err(invalid());
        }
        let count = get16(header, file + 2)? as usize;
        let size = get16(header, file + 16)? as usize;
        let optional = file + 20;
        if !(1..=96).contains(&count)
            || size < 240
            || get16(header, optional)? != 0x20b
            || get32(header, optional + 108)? < 16
        {
            return Err(invalid());
        }
        let section_table = optional + size;
        let mut sections = Vec::with_capacity(count);
        for row in 0..count {
            let at = section_table + row * 40;
            sections.push(Section {
                name: header
                    .get(at..at + 8)
                    .ok_or_else(invalid)?
                    .try_into()
                    .unwrap(),
                virtual_size: get32(header, at + 8)? as usize,
                rva: get32(header, at + 12)? as usize,
                raw_size: get32(header, at + 16)? as usize,
                raw_offset: get32(header, at + 20)? as usize,
                flags: get32(header, at + 36)?,
            });
        }
        Ok(Self {
            pe,
            optional,
            section_table,
            sections,
            timestamp: get32(header, file + 4)?,
            section_alignment: get32(header, optional + 32)? as usize,
            file_alignment: get32(header, optional + 36)? as usize,
            image_size: get32(header, optional + 56)? as usize,
            headers_size: get32(header, optional + 60)? as usize,
        })
    }

    pub fn text(&self) -> io::Result<&Section> {
        let mut sections = self
            .sections
            .iter()
            .filter(|section| &section.name == b".text\0\0\0" && section.flags & 0x2000_0000 != 0);
        let result = sections.next().ok_or_else(invalid)?;
        if sections.next().is_some() {
            return Err(invalid());
        }
        Ok(result)
    }

    pub fn section_for(&self, rva: usize, length: usize) -> Option<&Section> {
        self.sections.iter().find(|section| {
            rva >= section.rva
                && rva
                    .checked_add(length)
                    .is_some_and(|end| end <= section.rva + section.virtual_size)
        })
    }
}

impl Section {
    pub fn raw_range(&self) -> Range<usize> {
        self.raw_offset..self.raw_offset + self.raw_size
    }
}

pub fn get16(bytes: &[u8], at: usize) -> io::Result<u16> {
    Ok(u16::from_le_bytes(
        bytes
            .get(at..at + 2)
            .ok_or_else(invalid)?
            .try_into()
            .unwrap(),
    ))
}

pub fn get32(bytes: &[u8], at: usize) -> io::Result<u32> {
    Ok(u32::from_le_bytes(
        bytes
            .get(at..at + 4)
            .ok_or_else(invalid)?
            .try_into()
            .unwrap(),
    ))
}
