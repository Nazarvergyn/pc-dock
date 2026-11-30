//! Запись JPEG-кадров в AVI/MJPEG без промежуточных файлов и перекодирования.

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

pub(crate) struct Avi {
    file: BufWriter<File>,
    count_offsets: [u64; 2],
    movi_start: u64,
    pos: u64,
    index: Vec<(u32, u32)>,
    limit: u64,
}

impl Avi {
    pub(crate) fn create(
        path: &Path,
        width: u16,
        height: u16,
        period: Duration,
        limit: u64,
    ) -> io::Result<Self> {
        let mut header = b"RIFF\0\0\0\0AVI ".to_vec();
        let headers = list(&mut header, b"hdrl");
        let interval = period.as_micros().clamp(1, u128::from(u32::MAX)) as u32;
        let (width, height) = (u32::from(width), u32::from(height));
        header.extend_from_slice(b"avih");
        put(&mut header, 56);
        put_all(&mut header, &[interval, 0, 0, 0x10]);
        let total_frames = header.len() as u64;
        put_all(&mut header, &[0, 0, 1, 0, width, height, 0, 0, 0, 0]);

        let stream = list(&mut header, b"strl");
        header.extend_from_slice(b"strh");
        put(&mut header, 56);
        header.extend_from_slice(b"vidsMJPG");
        put_all(&mut header, &[0, 0, 0, interval, 1_000_000, 0]);
        let stream_length = header.len() as u64;
        put_all(&mut header, &[0, 0, u32::MAX, 0, 0]);
        header.extend_from_slice(&(width.min(i16::MAX as u32) as u16).to_le_bytes());
        header.extend_from_slice(&(height.min(i16::MAX as u32) as u16).to_le_bytes());

        header.extend_from_slice(b"strf");
        put_all(&mut header, &[40, 40, width, height, 0x0018_0001]);
        header.extend_from_slice(b"MJPG");
        put_all(&mut header, &[width.saturating_mul(height).saturating_mul(3), 0, 0, 0, 0]);
        close_list(&mut header, stream);
        close_list(&mut header, headers);
        let movi_size = list(&mut header, b"movi");
        let movi_start = (movi_size + 4) as u64;

        let mut file = BufWriter::new(File::create(path)?);
        file.write_all(&header)?;
        Ok(Self {
            file,
            count_offsets: [total_frames, stream_length],
            movi_start,
            pos: header.len() as u64,
            index: Vec::new(),
            limit: limit.min(u64::from(u32::MAX)),
        })
    }

    /// `false` означает, что кадр вместе с индексом превысил бы лимит файла.
    pub(crate) fn frame(&mut self, jpeg: &[u8]) -> io::Result<bool> {
        let length = jpeg.len() as u64;
        let next = self.pos + 8 + length + (length & 1);
        if next + 8 + 16 * (self.index.len() as u64 + 1) > self.limit {
            return Ok(false);
        }
        let size = length as u32;
        self.file.write_all(b"00dc")?;
        self.file.write_all(&size.to_le_bytes())?;
        self.file.write_all(jpeg)?;
        if size & 1 != 0 {
            self.file.write_all(&[0])?;
        }
        self.index.push(((self.pos - self.movi_start) as u32, size));
        self.pos = next;
        Ok(true)
    }

    pub(crate) fn finish(mut self) -> io::Result<usize> {
        let frames = self.index.len();
        self.file.write_all(b"idx1")?;
        self.file.write_all(&(frames as u32 * 16).to_le_bytes())?;
        for (offset, size) in self.index {
            self.file.write_all(b"00dc")?;
            self.file.write_all(&0x10u32.to_le_bytes())?;
            self.file.write_all(&offset.to_le_bytes())?;
            self.file.write_all(&size.to_le_bytes())?;
        }
        for (offset, value) in [
            (4, (self.pos + frames as u64 * 16) as u32),
            (self.movi_start - 4, (self.pos - self.movi_start) as u32),
            (self.count_offsets[0], frames as u32),
            (self.count_offsets[1], frames as u32),
        ] {
            self.file.seek(SeekFrom::Start(offset))?;
            self.file.write_all(&value.to_le_bytes())?;
        }
        self.file.flush()?;
        Ok(frames)
    }
}

fn put(bytes: &mut Vec<u8>, value: u32) {
    bytes.extend_from_slice(&value.to_le_bytes());
}

fn put_all(bytes: &mut Vec<u8>, values: &[u32]) {
    for &value in values {
        put(bytes, value);
    }
}

fn list(bytes: &mut Vec<u8>, kind: &[u8; 4]) -> usize {
    bytes.extend_from_slice(b"LIST");
    let offset = bytes.len();
    put(bytes, 0);
    bytes.extend_from_slice(kind);
    offset
}

fn close_list(bytes: &mut [u8], offset: usize) {
    let size = (bytes.len() - offset - 4) as u32;
    bytes[offset..offset + 4].copy_from_slice(&size.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_caps_the_container_and_keeps_an_index_for_the_written_frames() {
        let (_, root) = crate::history::create_entry(&std::env::temp_dir(), 'v').unwrap();
        let path = root.join("rec.avi");
        let mut avi = Avi::create(&path, 720, 1280, Duration::from_millis(100), 400).unwrap();
        assert!(avi.frame(&[1; 65]).unwrap());
        assert!(!avi.frame(&[2; 65]).unwrap());
        assert_eq!(avi.finish().unwrap(), 1);
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize, bytes.len() - 8);
        assert!(bytes.len() <= 400);
        assert_eq!(&bytes[bytes.len() - 24..bytes.len() - 20], b"idx1");
        assert_eq!(&bytes[bytes.len() - 8..bytes.len() - 4], &4u32.to_le_bytes());
        std::fs::remove_dir_all(root).unwrap();
    }
}
