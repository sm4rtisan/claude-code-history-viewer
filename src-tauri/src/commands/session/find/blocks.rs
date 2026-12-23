//! A projection that would outgrow the cache can still fit as small zstd
//! blocks. Compress complete rows only. Calls that can still receive results
//! keep their editable text in the builder.

use super::{Row, Text};
use std::collections::HashMap;

const BLOCK_SIZE: usize = 256 * 1024;

#[derive(Default)]
pub(super) struct Blocks {
    blocks: Vec<(Box<[u8]>, usize)>,
    next: usize,
}

impl Blocks {
    pub fn bytes(&self) -> usize {
        self.blocks.capacity() * size_of::<(Box<[u8]>, usize)>()
            + self
                .blocks
                .iter()
                .map(|(data, _)| data.len())
                .sum::<usize>()
    }

    pub fn compact(&mut self, rows: &mut [Row], open: &HashMap<usize, Text>) -> usize {
        let before = self.bytes();
        let Ok(mut compressor) = zstd::bulk::Compressor::new(1) else {
            return 0;
        };
        let mut buf = Vec::with_capacity(BLOCK_SIZE);
        let mut freed = 0;
        while self.next < rows.len() {
            let start = self.next;
            buf.clear();
            while self.next < rows.len() {
                let text = rows[self.next].text.as_str().as_bytes();
                if !text.is_empty() && text.len() <= BLOCK_SIZE && !open.contains_key(&self.next) {
                    if buf.len() + text.len() > BLOCK_SIZE {
                        break;
                    }
                    buf.extend_from_slice(text);
                }
                self.next += 1;
            }
            if buf.is_empty() {
                break;
            }
            let Ok(data) = compressor.compress(&buf) else {
                break;
            };
            if data.len() >= buf.len() {
                continue;
            }
            self.blocks.push((data.into_boxed_slice(), buf.len()));
            for (i, row) in rows[start..self.next].iter_mut().enumerate() {
                let len = row.text.as_str().len();
                if len > 0 && len <= BLOCK_SIZE && !open.contains_key(&(i + start)) {
                    row.packed_len = len as u32;
                    freed += row.text.bytes();
                    row.text = Text::default();
                }
            }
        }
        freed.saturating_sub(self.bytes() - before)
    }

    pub fn reader(&self) -> Reader<'_> {
        Reader {
            blocks: self.blocks.iter(),
            data: Vec::new(),
            offset: 0,
        }
    }
}

pub(super) struct Reader<'a> {
    blocks: std::slice::Iter<'a, (Box<[u8]>, usize)>,
    data: Vec<u8>,
    offset: usize,
}

impl Reader<'_> {
    /// Advance for hidden rows too: the packed stream follows display order.
    pub fn read<'a>(&'a mut self, row: &'a Row) -> Result<&'a [u8], String> {
        if row.packed_len == 0 {
            return Ok(row.text.as_str().as_bytes());
        }
        if self.offset == self.data.len() {
            let (block, size) = self.blocks.next().ok_or("Incomplete search index")?;
            self.data = zstd::bulk::decompress(block, *size).map_err(|e| e.to_string())?;
            self.offset = 0;
        }
        let start = self.offset;
        self.offset += row.packed_len as usize;
        self.data
            .get(start..self.offset)
            .ok_or_else(|| "Incomplete search index".into())
    }
}
