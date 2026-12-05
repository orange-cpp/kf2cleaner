use std::io::{self, Read, Seek, SeekFrom, Write};

const MAGIC: [u8; 8] = *b"KF2LZ4P1";
const BLOCK_SIZE: u64 = 512 * 1024;
const MAX_BLOCKS: u64 = 65_536;
const HEADER_SIZE: u64 = 16;
const RECORD_SIZE: u64 = 8;

struct Block {
    position: u64,
    length: usize,
    checksum: u32,
}

pub struct Packed<R> {
    input: R,
    length: u64,
    blocks: Vec<Block>,
    cursor: u64,
    cached: Option<usize>,
    block: Vec<u8>,
    encoded: Vec<u8>,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub fn has_header(input: &mut impl Read) -> io::Result<bool> {
    let mut magic = [0; MAGIC.len()];
    match input.read_exact(&mut magic) {
        Ok(()) => Ok(magic == MAGIC),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

fn count_blocks(length: u64) -> io::Result<u64> {
    let count = length.div_ceil(BLOCK_SIZE);
    if count == 0 || count > MAX_BLOCKS {
        Err(invalid("Unsupported KF2 packed file length."))
    } else {
        Ok(count)
    }
}

fn plain_size(length: u64, index: usize) -> usize {
    (length - index as u64 * BLOCK_SIZE).min(BLOCK_SIZE) as usize
}

pub fn write(
    input: &mut impl Read,
    output: &mut (impl Write + Seek),
    length: u64,
    mut compress: impl FnMut(&[u8]) -> io::Result<Vec<u8>>,
) -> io::Result<u64> {
    let count = count_blocks(length)?;
    output.seek(SeekFrom::Start(HEADER_SIZE + count * RECORD_SIZE))?;
    let mut index = Vec::with_capacity((count * RECORD_SIZE) as usize);
    let mut plain = vec![0; BLOCK_SIZE as usize];
    for block in 0..count as usize {
        let data = &mut plain[..plain_size(length, block)];
        input.read_exact(data)?;
        let compressed = compress(data)?;
        let stored = if compressed.len() < data.len() {
            &compressed[..]
        } else {
            &data[..]
        };
        index.extend_from_slice(&(stored.len() as u32).to_le_bytes());
        index.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
        output.write_all(stored)?;
    }
    let end = output.stream_position()?;
    output.seek(SeekFrom::Start(0))?;
    output.write_all(&MAGIC)?;
    output.write_all(&length.to_le_bytes())?;
    output.write_all(&index)?;
    Ok(end)
}

impl<R: Read + Seek> Packed<R> {
    pub fn open(mut input: R) -> io::Result<Self> {
        input.seek(SeekFrom::Start(0))?;
        if !has_header(&mut input)? {
            return Err(invalid("KF2 LZ4 header is missing."));
        }
        let mut bytes = [0; 8];
        input.read_exact(&mut bytes)?;
        let length = u64::from_le_bytes(bytes);
        let count = count_blocks(length)?;
        if input.seek(SeekFrom::End(0))? != length {
            return Err(invalid("KF2 LZ4 file has an invalid sparse length."));
        }
        input.seek(SeekFrom::Start(HEADER_SIZE))?;
        let mut position = HEADER_SIZE + count * RECORD_SIZE;
        let mut blocks = Vec::with_capacity(count as usize);
        for block in 0..count as usize {
            input.read_exact(&mut bytes)?;
            let stored = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
            if stored == 0
                || stored > plain_size(length, block)
                || position + stored as u64 >= length
            {
                return Err(invalid("KF2 LZ4 block index is invalid."));
            }
            blocks.push(Block {
                position,
                length: stored,
                checksum: u32::from_le_bytes(bytes[4..].try_into().unwrap()),
            });
            position += stored as u64;
        }
        Ok(Self {
            input,
            length,
            blocks,
            cursor: 0,
            cached: None,
            block: Vec::new(),
            encoded: Vec::new(),
        })
    }

    pub fn len(&self) -> u64 {
        self.length
    }

    fn load(&mut self, index: usize) -> io::Result<()> {
        if self.cached != Some(index) {
            self.cached = None;
            let block = &self.blocks[index];
            self.block.resize(plain_size(self.length, index), 0);
            self.input.seek(SeekFrom::Start(block.position))?;
            if self.block.len() == block.length {
                self.input.read_exact(&mut self.block)?;
            } else {
                self.encoded.resize(block.length, 0);
                self.input.read_exact(&mut self.encoded)?;
                let written = lz4_flex::block::decompress_into(&self.encoded, &mut self.block)
                    .map_err(|_| invalid("KF2 LZ4 block is corrupt."))?;
                if written != self.block.len() {
                    return Err(invalid("KF2 LZ4 block has an invalid decoded length."));
                }
            }
            if crc32fast::hash(&self.block) != block.checksum {
                return Err(invalid("KF2 LZ4 block checksum failed."));
            }
            self.cached = Some(index);
        }
        Ok(())
    }

    pub fn read_at(&mut self, offset: u64, output: &mut [u8]) -> io::Result<usize> {
        let limit = self.length.saturating_sub(offset).min(output.len() as u64) as usize;
        let mut copied = 0;
        while copied < limit {
            let at = offset + copied as u64;
            let index = (at / BLOCK_SIZE) as usize;
            let start = (at % BLOCK_SIZE) as usize;
            self.load(index)?;
            let count = (self.block.len() - start).min(limit - copied);
            output[copied..copied + count].copy_from_slice(&self.block[start..start + count]);
            copied += count;
        }
        Ok(copied)
    }
}

impl<R: Read + Seek> Read for Packed<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let copied = self.read_at(self.cursor, output)?;
        self.cursor += copied as u64;
        Ok(copied)
    }
}

impl<R: Read + Seek> Seek for Packed<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.cursor = match position {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::Current(delta) => self.cursor.checked_add_signed(delta),
            SeekFrom::End(delta) => self.length.checked_add_signed(delta),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid seek offset."))?;
        Ok(self.cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn random_reads_and_crc_failure() {
        let n = BLOCK_SIZE as usize;
        let mut source = vec![0; n * 2 + 17];
        let mut state = 0x1234_5678_u32;
        for byte in &mut source[n..n * 2] {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = state as u8;
        }
        source[n * 2..].fill(42);
        let mut compressed = Cursor::new(Vec::new());
        assert!(
            write(&mut &source[..], &mut compressed, source.len() as u64, |block| {
                Ok(lz4_flex::block::compress(block))
            })
            .unwrap() < source.len() as u64
        );
        compressed.get_mut().resize(source.len(), 0);
        let mut reader = Packed::open(Cursor::new(compressed.get_ref())).unwrap();
        let mut buf = vec![0; n + 96];
        assert_eq!(reader.read_at(n as u64 - 32, &mut buf).unwrap(), n + 49);
        assert_eq!(&buf[..n + 49], &source[n - 32..]);
        reader.seek(SeekFrom::End(-10)).unwrap();
        assert_eq!(reader.read(&mut buf).unwrap(), 10);
        assert_eq!(&buf[..10], &[42; 10]);
        assert_eq!(reader.read(&mut buf).unwrap(), 0);

        compressed.get_mut()[(HEADER_SIZE + RECORD_SIZE * 3 + 2) as usize] ^= 0x40;
        let mut reader = Packed::open(compressed).unwrap();
        assert!(reader.read(&mut buf).is_err());
    }
}
